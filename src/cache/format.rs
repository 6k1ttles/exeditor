//! Little-endian primitives shared by manifests, column blocks and masks.
//! All input sizes are bounded before allocation, including decompression.

use super::Paths;
use anyhow::{ensure, Context, Result};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;

pub(super) const CHUNK: usize = 1024 * 1024;
pub(super) const ROWS: usize = 65_536;
pub(super) const TARGET: usize = 8 * CHUNK;

/// A single oversized logical record occupies its own group.
#[derive(Default)]
pub(super) struct Boundary {
    pub rows: usize,
    bytes: usize,
}

impl Boundary {
    pub fn closes_before(&self, weight: usize) -> bool {
        self.rows == ROWS || (self.rows != 0 && self.bytes.saturating_add(weight) > TARGET)
    }

    pub fn add(&mut self, weight: usize) {
        self.rows += 1;
        self.bytes = self.bytes.saturating_add(weight);
    }
}

pub(super) struct Input<'a>(pub &'a [u8]);

impl<'a> Input<'a> {
    pub fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let (part, rest) = self.0.split_at_checked(len).context("Неполный кеш")?;
        self.0 = rest;
        Ok(part)
    }

    pub fn word(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into()?))
    }

    pub fn long(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into()?))
    }

    pub fn string(&mut self) -> Result<&'a str> {
        let len = self.word()? as usize;
        Ok(std::str::from_utf8(self.take(len)?)?)
    }

    pub fn done(&self) -> Result<()> {
        ensure!(self.0.is_empty(), "Лишние байты в кеше");
        Ok(())
    }
}

pub(super) fn word(out: &mut Vec<u8>, value: usize) {
    out.extend_from_slice(&(value as u32).to_le_bytes());
}

pub(super) fn string(out: &mut Vec<u8>, value: &str) {
    word(out, value.len());
    out.extend_from_slice(value.as_bytes());
}

pub(super) fn seal(out: &mut Vec<u8>) {
    let digest = blake3::hash(out);
    out.extend_from_slice(digest.as_bytes());
}

/// Return the verified payload. Check the header and hash before parsing
/// variable-length data or publishing any rows.
pub(super) fn load(
    path: &Path,
    limit: usize,
    header: &[u8],
    checkpoint: &mut impl FnMut(usize) -> Result<()>,
) -> Result<Vec<u8>> {
    checkpoint(0)?;
    let mut file = File::open(path)?;
    let len = usize::try_from(file.metadata()?.len())?;
    ensure!((header.len() + 32..=limit).contains(&len), "Размер кеша");
    let mut data = vec![0; len - 32];
    let mut hash = blake3::Hasher::new();
    for piece in data.chunks_mut(CHUNK) {
        file.read_exact(piece)?;
        hash.update(piece);
        checkpoint(piece.len())?;
    }
    let mut checksum = [0; 32];
    file.read_exact(&mut checksum)?;
    ensure!(
        data.starts_with(header) && hash.finalize().as_bytes() == &checksum,
        "Кеш повреждён или устарел"
    );
    Ok(data)
}

/// The temporary file lives on the destination volume. An interrupted write
/// leaves the previous complete generation visible.
pub(super) fn publish(
    paths: &Paths,
    name: &str,
    data: &[u8],
    mut checkpoint: impl FnMut(usize) -> Result<()>,
    validate: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let target = paths.primary.join(name);
    let parent = target.parent().context("Нет каталога кеша")?;
    std::fs::create_dir_all(parent)?;
    // The Windows rename API needs an extended path for long cache names.
    let parent = parent.canonicalize()?;
    let target = parent.join(target.file_name().context("Нет имени объекта кеша")?);
    let mut temp = tempfile::Builder::new()
        .suffix(".partial")
        .tempfile_in(&parent)?;
    for piece in data.chunks(CHUNK) {
        checkpoint(0)?;
        temp.write_all(piece)?;
        checkpoint(piece.len())?;
    }
    temp.as_file().sync_all()?;
    checkpoint(0)?;
    validate()?;
    temp.persist(target)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{CsvOptions, Source};
    use std::fs;

    #[test]
    fn byte_boundary_and_row_boundary_close_only_after_reaching_the_limit() {
        let mut group = Boundary::default();
        assert!(!group.closes_before(TARGET + 1));
        group.add(TARGET - 1);
        assert!(!group.closes_before(1));
        assert!(group.closes_before(2));
        group.add(1);
        assert!(group.closes_before(1));
        let mut group = Boundary::default();
        for _ in 0..ROWS {
            assert!(!group.closes_before(1));
            group.add(1);
        }
        assert!(group.closes_before(0));
    }

    #[test]
    fn interrupted_publication_preserves_previous_manifest_and_removes_partial() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.csv");
        fs::write(&input, b"a\n").unwrap();
        let source = Source::open(&input, CsvOptions::default()).unwrap();
        let paths = Paths::new(&source);
        let name = "manifest";
        publish(&paths, name, b"original", |_| Ok(()), || Ok(())).unwrap();
        let cancel_after_write = |written| {
            if written != 0 {
                anyhow::bail!("cancelled after writing a partial manifest");
            }
            Ok(())
        };
        let result = publish(&paths, name, b"replacement", cancel_after_write, || Ok(()));
        assert!(result.unwrap_err().to_string().contains("after writing"));
        assert!(publish(
            &paths,
            name,
            b"replacement",
            |_| Ok(()),
            || anyhow::bail!("changed source")
        )
        .is_err());
        assert_eq!(fs::read(paths.primary.join(name)).unwrap(), b"original");
        assert_eq!(fs::read_dir(&paths.primary).unwrap().count(), 1);
    }
}
