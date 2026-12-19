//! Persistent query masks contain decisions on immutable source cells only.
//! The ordered reducer applies the launch snapshot and then newer revisions.

use super::format::{self, word, Boundary, Input, ROWS};
use super::Layout;
use crate::budget::{Budget, Reservation, MIB};
use crate::filter::CompiledFilter;
use crate::jobs::JobControl;
use anyhow::{ensure, Result};

const MAGIC: &[u8; 8] = b"EXMASK\x01\n";
const HEADER: usize = MAGIC.len() + 32 + 8;
const LIMIT: usize = 80 * MIB;
const RANGE: u8 = 0;
const SPARSE: u8 = 1;
const DENSE: u8 = 2;

fn name(key: &[u8; 32]) -> String {
    format!("queries/{}.mask", blake3::Hash::from_bytes(*key).to_hex())
}

/// Delay all disk writes until the user scan has succeeded. In particular a
/// failed scan, a changed source or an aborted search cannot publish a mask.
pub(crate) struct Draft {
    _memory: Reservation,
    data: Vec<u8>,
    group: Boundary,
    flags: Vec<u8>,
    rows: u64,
    bytes: u64,
}

impl Draft {
    pub fn new(budget: &Budget) -> Option<Self> {
        // Optional capture must leave room for at least one source reader.
        if budget.available() < LIMIT + 129 * MIB {
            return None;
        }
        Some(Self {
            _memory: budget.reserve(LIMIT + MIB).ok()?,
            data: vec![0; HEADER],
            group: Boundary::default(),
            flags: Vec::with_capacity(ROWS),
            rows: 0,
            bytes: 0,
        })
    }

    /// The caller must pass the flag before any delta overlay, even for an
    /// edited row which would disappear from the visible result.
    pub fn push(&mut self, weight: usize, bytes: usize, matched: u8) {
        if self.group.closes_before(weight) {
            self.flush();
        }
        self.bytes += bytes as u64;
        self.flags.push(matched);
        self.group.add(weight);
    }

    pub fn push_group(&mut self, flags: &[u8], bytes: u64) {
        self.bytes = bytes;
        self.flags.extend_from_slice(flags);
        self.flush();
    }

    fn flush(&mut self) {
        let n = self.flags.len();
        if n == 0 {
            return;
        }
        self.group = Boundary::default();
        let data = &mut self.data;
        let bound = data.len() + 24 + n.div_ceil(8) + 32;
        if data.is_empty() || bound > LIMIT {
            self.flags.clear();
            data.clear();
            return;
        }
        if bound > data.capacity() {
            let capacity = bound.max(data.capacity() * 2).min(LIMIT);
            data.reserve_exact(capacity - data.len());
        }
        let count = memchr::memchr_iter(1, &self.flags).count();
        let start = memchr::memchr(1, &self.flags).unwrap_or(0);
        let end = memchr::memrchr(1, &self.flags).map_or(0, |i| i + 1);
        data.extend_from_slice(&self.bytes.to_le_bytes());
        word(data, n);
        if count == end - start {
            data.push(RANGE);
            word(data, start);
            word(data, end);
        } else if 4 + count * 2 < n.div_ceil(8) {
            data.push(SPARSE);
            word(data, count);
            for row in memchr::memchr_iter(1, &self.flags) {
                data.extend_from_slice(&(row as u16).to_le_bytes());
            }
        } else {
            data.push(DENSE);
            for chunk in self.flags.chunks(8) {
                let mut byte = 0;
                for (i, flag) in chunk.iter().enumerate() {
                    byte |= flag << i;
                }
                data.push(byte);
            }
        }
        self.rows += n as u64;
        self.flags.clear();
    }

    pub fn save(
        mut self,
        layout: &Layout<'_>,
        filter: &CompiledFilter,
        rows: u64,
        control: &JobControl,
    ) -> Result<()> {
        self.flush();
        ensure!(!self.data.is_empty() && self.rows == rows, "Неполная маска");
        let key = filter.cache_key(&layout.key);
        self.data[..8].copy_from_slice(MAGIC);
        self.data[8..40].copy_from_slice(&key);
        self.data[40..HEADER].copy_from_slice(&rows.to_le_bytes());
        format::seal(&mut self.data);
        let object = name(&key);
        format::publish(
            &layout.paths,
            &object,
            &self.data,
            |n| control.checkpoint(n),
            || layout.source.validate_generation(),
        )?;
        let _ = layout.paths.mirror(&object, || control.checkpoint(0));
        Ok(())
    }
}

pub(crate) struct Mask {
    _memory: Reservation,
    bytes: Vec<u8>,
    pub hot: bool,
}

impl Mask {
    pub fn load(
        layout: &Layout<'_>,
        filter: &CompiledFilter,
        rows: u64,
        control: &JobControl,
    ) -> Option<Self> {
        let key = filter.cache_key(&layout.key);
        let object = name(&key);
        let mut header = Vec::from(*MAGIC);
        header.extend_from_slice(&key);
        header.extend_from_slice(&rows.to_le_bytes());
        for path in layout.paths.candidates(&object) {
            let memory = layout.source.policy().budget.reserve(LIMIT + MIB).ok()?;
            if let Ok(bytes) = format::load(&path, LIMIT, &header, &mut |n| control.checkpoint(n)) {
                let hot = path != layout.paths.primary.join(&object);
                let mask = Self {
                    _memory: memory,
                    bytes,
                    hot,
                };
                if mask.validate(rows, control).is_ok() {
                    return Some(mask);
                }
            }
        }
        None
    }

    pub fn promote(&self, layout: &Layout<'_>, filter: &CompiledFilter, control: &JobControl) {
        if !self.hot && layout.paths.hot.is_some() {
            let key = filter.cache_key(&layout.key);
            let _ = layout.paths.mirror(&name(&key), || control.checkpoint(0));
        }
    }

    fn validate(&self, rows: u64, control: &JobControl) -> Result<()> {
        let mut total = 0;
        let mut previous = 0;
        let mut input = Input(&self.bytes[HEADER..]);
        while !input.0.is_empty() {
            control.checkpoint(0)?;
            let progress = input.long()?;
            ensure!(progress >= previous, "Порядок групп маски");
            previous = progress;
            total += decode(&mut input, None)? as u64;
            ensure!(total <= rows, "Длина маски");
        }
        ensure!(total == rows, "Неполная маска");
        Ok(())
    }

    pub fn replay(&self, mut visit: impl FnMut(&mut [u8], u64) -> Result<()>) -> Result<()> {
        let mut input = Input(&self.bytes[HEADER..]);
        let mut flags = vec![0; ROWS];
        while !input.0.is_empty() {
            let bytes = input.long()?;
            let n = decode(&mut input, Some(&mut flags))?;
            visit(&mut flags[..n], bytes)?;
        }
        Ok(())
    }
}

fn decode(input: &mut Input<'_>, mut output: Option<&mut [u8]>) -> Result<usize> {
    let n = input.word()? as usize;
    ensure!((1..=ROWS).contains(&n), "Длина группы маски");
    if let Some(flags) = &mut output {
        flags[..n].fill(0);
    }
    match input.take(1)?[0] {
        RANGE => {
            let start = input.word()? as usize;
            let end = input.word()? as usize;
            ensure!(start <= end && end <= n, "Диапазон маски");
            if let Some(flags) = output {
                flags[start..end].fill(1);
            }
        }
        SPARSE => {
            let count = input.word()? as usize;
            ensure!(count <= n, "Число позиций маски");
            let mut minimum = 0;
            for pair in input.take(count * 2)?.as_chunks::<2>().0 {
                let i = u16::from_le_bytes(*pair) as usize;
                ensure!(i >= minimum && i < n, "Позиция в маске");
                minimum = i + 1;
                if let Some(flags) = &mut output {
                    flags[i] = 1;
                }
            }
        }
        DENSE => {
            let bytes = input.take(n.div_ceil(8))?;
            if !n.is_multiple_of(8) {
                ensure!(bytes[n / 8] >> (n % 8) == 0, "Хвост маски");
            }
            if let Some(flags) = output {
                for (i, bit) in flags[..n].iter_mut().enumerate() {
                    *bit = (bytes[i / 8] >> (i % 8)) & 1;
                }
            }
        }
        _ => anyhow::bail!("Тип маски"),
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draft_round_trips_range_sparse_dense_and_partial_byte_tail() {
        let budget = Budget::default();
        let mut draft = Draft::new(&budget).unwrap();
        let mut sparse = vec![0; ROWS];
        for row in [0, 7, 8, 65535] {
            sparse[row] = 1;
        }
        let cases = [
            (RANGE, vec![0; 9]),
            (RANGE, vec![1; ROWS]),
            (RANGE, vec![0, 1, 1, 0]),
            (SPARSE, sparse),
            (DENSE, (0..17).map(|i| (i % 2) as u8).collect()),
        ];
        for (i, (_, flags)) in cases.iter().enumerate() {
            draft.push_group(flags, i as u64 + 10);
        }
        let mut input = Input(&draft.data[HEADER..]);
        let mut flags = vec![0xff; ROWS];
        for (i, (kind, expected)) in cases.iter().enumerate() {
            assert_eq!(input.long().unwrap(), i as u64 + 10);
            assert_eq!(input.0[4], *kind);
            let count = decode(&mut input, Some(&mut flags)).unwrap();
            assert_eq!(&flags[..count], expected);
        }
        input.done().unwrap();
        drop(draft);
        assert_eq!(budget.used(), 0);
    }

    #[test]
    fn decode_rejects_bad_group_lengths_positions_and_padding() {
        for bad in [
            &[0, 0, 0, 0, RANGE][..],
            &[1, 0, 1, 0, RANGE],
            &[8, 0, 0, 0, RANGE, 3, 0, 0, 0, 9, 0, 0, 0],
            &[8, 0, 0, 0, SPARSE, 2, 0, 0, 0, 1, 0, 1, 0],
            &[8, 0, 0, 0, SPARSE, 1, 0, 0, 0, 8, 0],
            &[9, 0, 0, 0, DENSE, 1],
            &[9, 0, 0, 0, DENSE, 1, 2],
        ] {
            assert!(decode(&mut Input(bad), None).is_err(), "{bad:?}");
        }
    }
}
