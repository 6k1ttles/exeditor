//! HDD-only inverted lists. A posting word spans one group in bands of
//! 1,024 rows. Sixty-four consecutive groups share each bucket lookup.
//! Collisions only broaden the candidates. Every page includes its location
//! and table/scope in the checksum, so pages cannot be swapped unnoticed.

use super::archive::{finish, temporary};
use super::format::{self, word, Input, CHUNK, ROWS};
use super::{Group, Layout};
use crate::filter::{band, grams, Hint};
use anyhow::{ensure, Result};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use tempfile::NamedTempFile;

const SLOTS: usize = 64;
const BUCKETS: usize = 1 << 17;
const PAGE: usize = 16;
const PAGES: usize = BUCKETS / PAGE;
const PROBES: usize = 16;
const MAX_GROUPS: usize = 55_000;

fn name(column: Option<usize>) -> String {
    column.map_or_else(|| "record.tri".into(), |i| format!("column-{i}.tri"))
}

fn header(layout: &Layout<'_>, column: Option<usize>, rows: u64, end: u64) -> Vec<u8> {
    let mut out = Vec::from(*b"EXTRIG\x01\n");
    out.extend_from_slice(&layout.search_key());
    out.extend_from_slice(&rows.to_le_bytes());
    out.extend_from_slice(&end.to_le_bytes());
    word(&mut out, column.map_or(0, |col| col + 1));
    out
}

fn checksum(key: &[u8; 32], segment: usize, page: usize, data: &[u8]) -> blake3::Hash {
    let mut hash = blake3::Hasher::new();
    hash.update(key);
    hash.update(&(segment as u64).to_le_bytes());
    hash.update(&(page as u32).to_le_bytes());
    hash.update(data);
    hash.finalize()
}

fn page_size(slots: usize) -> usize {
    PAGE * slots * 8 + 32
}

pub(super) struct Builder {
    file: NamedTempFile,
    name: String,
    key: [u8; 32],
    directory: Vec<u8>,
    words: Vec<u64>,
    groups: usize,
    pub written: u64,
}

impl Builder {
    pub fn new(layout: &Layout<'_>, column: Option<usize>, rows: u64, end: u64) -> Result<Self> {
        let directory = header(layout, column, rows, end);
        Ok(Self {
            file: temporary(layout)?,
            name: name(column),
            key: *blake3::hash(&directory).as_bytes(),
            directory,
            words: vec![0; SLOTS * BUCKETS],
            groups: 0,
            written: 0,
        })
    }

    pub fn push(&mut self, local: usize, text: &str) {
        let slot = self.groups % SLOTS;
        let bit = band(local);
        grams(text, |key| {
            let bucket = key as usize % BUCKETS;
            self.words[bucket * SLOTS + slot] |= bit;
        });
    }

    pub fn close(&mut self, group: Group, tick: impl FnMut(usize) -> Result<()>) -> Result<()> {
        ensure!(self.groups < MAX_GROUPS, "Слишком много групп триграмм");
        self.directory.extend_from_slice(&group.first.to_le_bytes());
        word(&mut self.directory, group.count);
        self.groups += 1;
        if self.groups.is_multiple_of(SLOTS) {
            self.flush(SLOTS, tick)?;
        }
        Ok(())
    }

    fn flush(&mut self, slots: usize, mut tick: impl FnMut(usize) -> Result<()>) -> Result<()> {
        let segment = (self.groups - 1) / SLOTS;
        let mut buf = Vec::with_capacity(CHUNK);
        for (page, buckets) in self
            .words
            .as_chunks::<{ PAGE * SLOTS }>()
            .0
            .iter()
            .enumerate()
        {
            let start = buf.len();
            for postings in buckets.as_chunks::<SLOTS>().0 {
                for &word in &postings[..slots] {
                    buf.extend_from_slice(&word.to_le_bytes());
                }
            }
            let digest = checksum(&self.key, segment, page, &buf[start..]);
            buf.extend_from_slice(digest.as_bytes());
            if buf.len() + page_size(slots) > CHUNK || page + 1 == PAGES {
                tick(0)?;
                self.file.write_all(&buf)?;
                self.written += buf.len() as u64;
                tick(buf.len())?;
                buf.clear();
            }
        }
        self.words.fill(0);
        Ok(())
    }

    pub fn publish(
        mut self,
        layout: &Layout<'_>,
        mut tick: impl FnMut(usize) -> Result<()>,
    ) -> Result<()> {
        let tail = self.groups % SLOTS;
        if tail != 0 {
            self.flush(tail, &mut tick)?;
        }
        word(&mut self.directory, self.groups);
        format::seal(&mut self.directory);
        tick(0)?;
        self.file.write_all(&self.directory)?;
        tick(self.directory.len())?;
        finish(self.file, &self.name, layout, tick)
    }
}

pub(super) struct Reader {
    file: File,
    key: [u8; 32],
    groups: Vec<(u64, usize)>,
    segment: usize,
    postings: HashMap<usize, [u64; SLOTS]>,
    bypass: bool,
    dense: usize,
}

impl Reader {
    pub fn open(layout: &Layout<'_>, column: Option<usize>, rows: u64, end: u64) -> Result<Self> {
        let header = header(layout, column, rows, end);
        let mut file = File::open(layout.paths.primary.join(name(column)))?;
        file.seek(SeekFrom::End(-36))?;
        let mut tail = [0; 36];
        file.read_exact(&mut tail)?;
        let count = u32::from_le_bytes(tail[..4].try_into()?) as usize;
        ensure!(count <= MAX_GROUPS, "Размер индекса троек");
        let body = (count / SLOTS * page_size(SLOTS)
            + if count.is_multiple_of(SLOTS) {
                0
            } else {
                page_size(count % SLOTS)
            })
            * PAGES;
        let size = header.len() + count * 12 + 4;
        ensure!(
            file.metadata()?.len() == (body + size + 32) as u64,
            "Длина индекса троек"
        );
        file.seek(SeekFrom::Start(body as u64))?;
        let mut directory = vec![0; size];
        file.read_exact(&mut directory)?;
        ensure!(
            directory.starts_with(&header) && blake3::hash(&directory).as_bytes() == &tail[4..],
            "Каталог индекса троек"
        );
        let mut input = Input(&directory[header.len()..]);
        let mut groups = Vec::with_capacity(count);
        let mut total = 0;
        for _ in 0..count {
            let first = input.long()?;
            let n = input.word()? as usize;
            ensure!(
                first == total && (1..=ROWS).contains(&n),
                "Граница индекса троек"
            );
            groups.push((first, n));
            total += n as u64;
        }
        ensure!(
            total == rows && input.word()? as usize == count,
            "Неполный индекс троек"
        );
        Ok(Self {
            file,
            key: *blake3::hash(&header).as_bytes(),
            groups,
            segment: usize::MAX,
            postings: HashMap::new(),
            bypass: false,
            dense: 0,
        })
    }

    fn bucket(
        &mut self,
        bucket: usize,
        tick: &mut impl FnMut(usize) -> Result<()>,
    ) -> Result<[u64; SLOTS]> {
        let slots = (self.groups.len() - self.segment * SLOTS).min(SLOTS);
        let page = bucket / PAGE;
        let offset = self.segment * PAGES * page_size(SLOTS) + page * page_size(slots);
        let mut bytes = vec![0; page_size(slots)];
        tick(0)?;
        self.file.seek(SeekFrom::Start(offset as u64))?;
        self.file.read_exact(&mut bytes)?;
        tick(bytes.len())?;
        let (data, hash) = bytes.split_at(bytes.len() - 32);
        ensure!(
            checksum(&self.key, self.segment, page, data).as_bytes() == hash,
            "Страница троек"
        );
        let mut input = Input(&data[(bucket % PAGE) * slots * 8..]);
        let mut words = [0; SLOTS];
        for word in &mut words[..slots] {
            *word = input.long()?;
        }
        Ok(words)
    }

    /// Stop seeking when probes cover almost every band. Broadening the
    /// remaining groups is safe even when several terms share this scope.
    pub fn candidates(
        &mut self,
        i: usize,
        group: Group,
        hint: &Hint,
        mut tick: impl FnMut(usize) -> Result<()>,
    ) -> u64 {
        if self.bypass || self.groups.get(i) != Some(&(group.first, group.count)) {
            return u64::MAX;
        }
        if self.segment != i / SLOTS {
            self.segment = i / SLOTS;
            self.postings.clear();
        }
        let bits = hint.candidates(&mut |key| {
            let bucket = key as usize % BUCKETS;
            if let Some(words) = self.postings.get(&bucket) {
                return words[i % SLOTS];
            }
            if self.bypass || self.postings.len() == PROBES {
                return u64::MAX;
            }
            let Ok(words) = self.bucket(bucket, &mut tick) else {
                self.bypass = true;
                return u64::MAX;
            };
            self.postings.insert(bucket, words);
            words[i % SLOTS]
        });
        let active = band(group.count - 1).wrapping_mul(2).wrapping_sub(1);
        if (bits & active).count_ones() * 10 >= active.count_ones() * 9 {
            self.dense += 1;
            self.bypass |= self.dense >= 32;
        } else {
            self.dense = 0;
        }
        bits
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::Operator;
    use crate::storage::{CsvOptions, Source};
    use std::fs;

    #[test]
    fn postings_cross_band_and_segment_boundaries_and_widen_on_damage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.csv");
        fs::write(&path, b"seed\n").unwrap();
        let source = Source::open(&path, CsvOptions::default()).unwrap();
        source.remember_digest(Some(blake3::hash(b"seed\n")));
        let layout = Layout::new(source.as_ref()).unwrap();
        let mut groups = Vec::new();
        let mut first = 0;
        for i in 0..65 {
            let count = if (62..=64).contains(&i) {
                1023 + i - 62
            } else {
                1
            };
            groups.push(Group {
                first,
                start: first,
                end: first + count as u64,
                bytes: first + count as u64,
                count,
            });
            first += count as u64;
        }
        let mut builder = Builder::new(&layout, Some(0), first, first).unwrap();
        for (i, group) in groups.iter().enumerate() {
            builder.push(0, "normal text");
            if i >= 62 {
                builder.push(group.count - 1, "UNIQUETOKEN");
            }
            builder.close(*group, |_| Ok(())).unwrap();
        }
        builder.publish(&layout, |_| Ok(())).unwrap();
        let mut reader = Reader::open(&layout, Some(0), first, first).unwrap();
        let needle = Hint::new(Operator::Contains, "UNIQUETOKEN", true);
        for (i, group) in groups.iter().enumerate() {
            let active = band(group.count - 1).wrapping_mul(2).wrapping_sub(1);
            let expected = if i >= 62 { band(group.count - 1) } else { 0 };
            assert_eq!(
                reader.candidates(i, *group, &needle, |_| Ok(())) & active,
                expected,
                "group {i}"
            );
        }
        let mut reader = Reader::open(&layout, Some(0), first, first).unwrap();
        let common = Hint::new(Operator::Contains, "normal text", true);
        for (i, group) in groups.iter().take(32).enumerate() {
            assert_eq!(reader.candidates(i, *group, &common, |_| Ok(())) & 1, 1);
        }
        assert!(reader.bypass);
        assert_eq!(
            reader.candidates(32, groups[32], &needle, |_| Ok(())),
            u64::MAX
        );
        drop(reader);
        let mut first_key = None;
        grams("UNIQUETOKEN", |key| {
            if first_key.is_none() {
                first_key = Some(key);
            }
        });
        let page = (first_key.unwrap() as usize % BUCKETS) / PAGE;
        let object = layout.paths.primary.join(name(Some(0)));
        let mut file = File::options().read(true).write(true).open(object).unwrap();
        let at = (page * page_size(SLOTS)) as u64;
        file.seek(SeekFrom::Start(at)).unwrap();
        let mut byte = [0];
        file.read_exact(&mut byte).unwrap();
        byte[0] ^= 0x80;
        file.seek(SeekFrom::Start(at)).unwrap();
        file.write_all(&byte).unwrap();
        drop(file);
        let mut corrupt = Reader::open(&layout, Some(0), first, first).unwrap();
        assert_eq!(
            corrupt.candidates(62, groups[62], &needle, |_| Ok(())),
            u64::MAX
        );
        assert!(corrupt.bypass);
    }
}
