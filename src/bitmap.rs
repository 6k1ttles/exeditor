//! Table-local match bits in original row order. A block stores a cumulative
//! population count, so paging never has to scan earlier pages or store offsets.

use anyhow::{ensure, Context, Result};

const WORDS: usize = 512;
const ROWS: usize = WORDS * u64::BITS as usize;
const MIB: usize = 1024 * 1024;
/// 63 MiB of words, with a further MiB reserved for the block directory.
pub const BITMAP_BUDGET: usize = 64 * MIB;
const BLOCKS: usize = (BITMAP_BUDGET - MIB) / size_of::<[u64; WORDS]>();
/// The limit applies to scanned rows, independent of selectivity.
pub const MAX_ROWS: u64 = (BLOCKS * ROWS) as u64;

struct Block {
    words: Box<[u64; WORDS]>,
    through: u64,
}

/// A contiguous prefix, including zero bits for every rejected record.
/// The last block is zero-padded. All positions and ranks are zero-based.
#[derive(Default)]
pub struct MatchBitmap {
    blocks: Vec<Block>,
    rows: u64,
}

impl MatchBitmap {
    /// Number of rows whose membership is known.
    pub fn rows(&self) -> u64 {
        self.rows
    }

    /// Number of set bits in the published prefix.
    pub fn count(&self) -> u64 {
        self.blocks.last().map_or(0, |block| block.through)
    }

    /// Allocated payload and directory capacity, excluding allocator metadata.
    pub fn memory_bytes(&self) -> usize {
        self.blocks.len() * size_of::<[u64; WORDS]>() + self.blocks.capacity() * size_of::<Block>()
    }

    /// Append one ordered batch of flags. Reject an oversized batch before
    /// publishing any part of it. Nonzero flags denote matches.
    pub fn extend(&mut self, mut flags: &[u8]) -> Result<()> {
        ensure!(
            flags.len() as u64 <= MAX_ROWS - self.rows,
            "Лимит карты совпадений — {MAX_ROWS} строк (64 МиБ)"
        );
        let needed = (self.rows as usize + flags.len()).div_ceil(ROWS);
        if needed > self.blocks.capacity() {
            let capacity = needed.max(self.blocks.capacity() * 2).min(BLOCKS);
            self.blocks
                .try_reserve_exact(capacity - self.blocks.len())
                .context("Не удалось выделить память для карты совпадений")?;
        }
        while !flags.is_empty() {
            let local = self.rows as usize % ROWS;
            if local == 0 {
                self.blocks.push(Block {
                    words: Box::new([0; WORDS]),
                    through: self.count(),
                });
            }
            let block = self.blocks.last_mut().expect("nonempty bitmap");
            let shift = local % 64;
            let take = flags.len().min(64 - shift);
            let mut word = 0u64;
            for (bit, &flag) in flags[..take].iter().enumerate() {
                word |= u64::from(flag != 0) << bit;
            }
            block.words[local / 64] |= word << shift;
            block.through += u64::from(word.count_ones());
            self.rows += take as u64;
            flags = &flags[take..];
        }
        Ok(())
    }

    /// Return `None` for a row outside the scanned prefix.
    pub fn get(&self, row: u64) -> Option<bool> {
        if row >= self.rows {
            return None;
        }
        let block = &self.blocks[row as usize / ROWS];
        let word = block.words[row as usize % ROWS / 64];
        Some(word & (1 << (row % 64)) != 0)
    }

    /// Replace one decision after an edit. Return whether membership changed.
    /// Only the directory counts after the changed bit need adjustment.
    pub fn set(&mut self, row: u64, matched: bool) -> Result<bool> {
        let old = self.get(row).context("Строка ещё не обработана")?;
        if old == matched {
            return Ok(false);
        }
        let index = row as usize / ROWS;
        self.blocks[index].words[row as usize % ROWS / 64] ^= 1 << (row % 64);
        for block in &mut self.blocks[index..] {
            if matched {
                block.through += 1;
            } else {
                block.through -= 1;
            }
        }
        Ok(true)
    }

    /// Count accepted rows strictly before a physical position. The
    /// cumulative directory limits the scan to a single bitmap block.
    pub fn rank(&self, end: u64) -> u64 {
        if end >= self.rows {
            return self.count();
        }
        let index = end as usize / ROWS;
        let mut count = if index == 0 {
            0
        } else {
            self.blocks[index - 1].through
        };
        let local = end as usize % ROWS;
        let words = &self.blocks[index].words;
        for word in &words[..local / 64] {
            count += u64::from(word.count_ones());
        }
        let tail = words[local / 64] & ((1u64 << (local % 64)) - 1);
        count + u64::from(tail.count_ones())
    }

    /// Map a position in the filtered view to its original ordinal. Binary
    /// search skips empty blocks too, even for an extremely sparse result.
    pub fn select(&self, rank: u64) -> Option<u64> {
        let index = self.blocks.partition_point(|block| block.through <= rank);
        let block = self.blocks.get(index)?;
        let mut skip = rank;
        if index != 0 {
            skip -= self.blocks[index - 1].through;
        }
        for (i, &word) in block.words.iter().enumerate() {
            let count = u64::from(word.count_ones());
            if skip < count {
                let mut bits = word;
                for _ in 0..skip {
                    bits &= bits - 1;
                }
                return Some((index * ROWS + i * 64) as u64 + u64::from(bits.trailing_zeros()));
            }
            skip -= count;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn membership_counts_and_ranks_follow_a_boolean_vector_across_empty_blocks() {
        let boundaries = [0, 63, 64, 65, 4095, 4096, 32767, 32768, 3 * ROWS + 5];
        let length = 3 * ROWS + 7;
        for density in [0, 1, 2] {
            let mut reference: Vec<bool> = (0..length)
                .map(|row| match density {
                    0 => false,
                    1 => boundaries.contains(&row),
                    _ => true,
                })
                .collect();
            let mut bitmap = MatchBitmap::default();
            assert_eq!(bitmap.get(0), None);
            assert_eq!(bitmap.select(0), None);
            for flags in reference.chunks(257) {
                let bytes: Vec<_> = flags.iter().map(|&matched| u8::from(matched) * 2).collect();
                bitmap.extend(&bytes).unwrap();
            }
            bitmap.extend(&[]).unwrap();
            let check = |bitmap: &MatchBitmap, expected: &[bool]| {
                assert_eq!(bitmap.rows(), expected.len() as u64);
                let mut rank = 0;
                for (row, &matched) in expected.iter().enumerate() {
                    assert_eq!(bitmap.get(row as u64), Some(matched));
                    if matched {
                        assert_eq!(bitmap.select(rank), Some(row as u64));
                        rank += 1;
                    }
                }
                assert_eq!(bitmap.count(), rank);
                assert_eq!(bitmap.select(rank), None);
                assert_eq!(bitmap.get(expected.len() as u64), None);
            };
            check(&bitmap, &reference);
            for row in boundaries {
                reference[row] = !reference[row];
                assert!(bitmap.set(row as u64, reference[row]).unwrap());
                assert!(!bitmap.set(row as u64, reference[row]).unwrap());
            }
            assert!(bitmap.set(length as u64, true).is_err());
            check(&bitmap, &reference);
        }
    }

    #[test]
    fn bitmap_rejects_an_oversized_batch_atomically_at_the_real_budget_limit() {
        // Build a valid all-clear prefix directly. Exercise the real 64 MiB limit
        // without allocating a byte per row or scanning a 500-million-row input.
        let mut bitmap = MatchBitmap {
            blocks: (0..BLOCKS)
                .map(|_| Block {
                    words: Box::new([0; WORDS]),
                    through: 0,
                })
                .collect(),
            rows: MAX_ROWS - 1,
        };
        let allocated = bitmap.memory_bytes();
        assert!(allocated <= BITMAP_BUDGET);
        assert!(bitmap
            .extend(&[1, 1])
            .unwrap_err()
            .to_string()
            .contains("64 МиБ"));
        assert_eq!((bitmap.rows(), bitmap.count()), (MAX_ROWS - 1, 0));
        assert_eq!(bitmap.get(MAX_ROWS - 2), Some(false));
        assert_eq!(bitmap.get(MAX_ROWS - 1), None);
        assert_eq!(bitmap.memory_bytes(), allocated);
        bitmap.extend(&[1]).unwrap();
        assert_eq!(bitmap.select(0), Some(MAX_ROWS - 1));
        assert!(bitmap.extend(&[0]).is_err());
        assert_eq!((bitmap.rows(), bitmap.count()), (MAX_ROWS, 1));
    }
}
