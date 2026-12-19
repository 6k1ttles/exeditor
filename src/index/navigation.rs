//! Version 1 of rows.nav. All integers are little-endian. Only complete maps
//! become visible, using a sibling temporary file and an atomic replacement.

use super::{NavigationStatus, SparseIndex, INITIAL_STRIDE, MAX_ANCHORS};
use crate::cache::Paths;
use crate::storage::Source;
use anyhow::{ensure, Result};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::PathBuf;

const MAGIC: &[u8; 8] = b"EXNAV\x01\r\n";
const HEADER_BYTES: usize = 8 + 32 + 32 + 8 + 8;
const CHECKSUM_BYTES: usize = 32;
const MAX_SIZE: usize = HEADER_BYTES + MAX_ANCHORS * 8 + CHECKSUM_BYTES;

fn directory(source: &Source) -> PathBuf {
    Paths::new(source).primary
}

/// Validate all lengths before allocating the offset vector. Corrupt, missing
/// or incompatible sidecars are ordinary cache misses.
pub(super) fn load(source: &Source) -> Option<(SparseIndex, [u8; 32])> {
    Paths::new(source)
        .candidates("rows.nav")
        .find_map(|path| load_at(source, path))
}

fn load_at(source: &Source, path: PathBuf) -> Option<(SparseIndex, [u8; 32])> {
    let mut file = File::open(path).ok()?;
    let size = usize::try_from(file.metadata().ok()?.len()).ok()?;
    if !(HEADER_BYTES + CHECKSUM_BYTES..=MAX_SIZE).contains(&size) {
        return None;
    }
    let _memory = source.policy().budget.heavy(2 * size).ok()?;
    let mut bytes = vec![0; size];
    file.read_exact(&mut bytes).ok()?;
    decode(source, &bytes)
}

fn decode(source: &Source, bytes: &[u8]) -> Option<(SparseIndex, [u8; 32])> {
    let (body, checksum) = bytes.split_at(bytes.len().checked_sub(CHECKSUM_BYTES)?);
    if body.get(..8)? != MAGIC
        || body.get(8..40)? != source.navigation_signature().as_bytes()
        || blake3::hash(body).as_bytes() != checksum
    {
        return None;
    }
    let digest = body.get(40..72)?.try_into().ok()?;
    let rows = u64::from_le_bytes(body.get(72..80)?.try_into().ok()?);
    let stride = u64::from_le_bytes(body.get(80..88)?.try_into().ok()?);
    if rows > source.len || (rows == 0) != (source.len == 0) {
        return None;
    }
    let mut expected_stride = INITIAL_STRIDE;
    while rows.div_ceil(expected_stride) > MAX_ANCHORS as u64 {
        expected_stride *= 2;
    }
    if stride != expected_stride {
        return None;
    }
    let count = rows.div_ceil(stride) as usize;
    if body.len() != HEADER_BYTES + 8 * count {
        return None;
    }
    let mut anchors = Vec::with_capacity(count);
    let max_record = (source.options.max_record_bytes as u64).saturating_add(2);
    let mut previous = 0;
    for (i, &chunk) in body[HEADER_BYTES..].as_chunks::<8>().0.iter().enumerate() {
        let offset = u64::from_le_bytes(chunk);
        let distance = offset.checked_sub(previous)?;
        if offset >= source.len
            || (i == 0 && offset != 0)
            || (i > 0 && !(stride..=stride.saturating_mul(max_record)).contains(&distance))
        {
            return None;
        }
        previous = offset;
        anchors.push(offset);
    }
    let tail_rows = rows - count.saturating_sub(1) as u64 * stride;
    if !(tail_rows..=tail_rows.saturating_mul(max_record)).contains(&(source.len - previous)) {
        return None;
    }
    let mut index = SparseIndex::new(MAX_ANCHORS);
    index.anchors = anchors;
    index.rows = rows;
    index.scanned_bytes = source.len;
    index.stride = stride;
    index.finish();
    Some((index, digest))
}

impl SparseIndex {
    /// Verify a portable candidate without exposing unverified anchors. The
    /// checkpoint accounts for I/O and propagates cancellation and pause.
    pub(crate) fn verify_cached(
        source: &std::sync::Arc<Source>,
        checkpoint: impl FnMut(usize) -> Result<()>,
    ) -> Result<Option<Self>> {
        let Some((mut index, digest)) = load(source) else {
            return Ok(None);
        };
        let mut reader = source.reader();
        reader.set_sequential(true);
        reader.hash_prefix(source.len, checkpoint)?;
        source.validate()?;
        source.remember_digest(reader.content_digest());
        if reader.content_digest() != Some(digest.into()) {
            return Ok(None);
        }
        index.navigation = NavigationStatus::DigestHit;
        Ok(Some(index))
    }

    /// The caller takes a snapshot first, so disk writes never hold the GUI lock.
    pub(crate) fn persist(&self, source: &Source, digest: Option<blake3::Hash>) -> Result<()> {
        ensure!(
            self.complete && self.scanned_bytes == source.len,
            "Неполная карта строк"
        );
        ensure!(
            source.version.is_some() || digest.is_some(),
            "Отсутствует хеш CSV"
        );
        let mut bytes = Vec::with_capacity(HEADER_BYTES + self.anchors.len() * 8 + CHECKSUM_BYTES);
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(source.navigation_signature().as_bytes());
        bytes.extend_from_slice(&digest.map_or([0; 32], |d| *d.as_bytes()));
        bytes.extend_from_slice(&self.rows.to_le_bytes());
        bytes.extend_from_slice(&self.stride.to_le_bytes());
        for offset in &self.anchors {
            bytes.extend_from_slice(&offset.to_le_bytes());
        }
        let checksum = blake3::hash(&bytes);
        bytes.extend_from_slice(checksum.as_bytes());

        let dir = directory(source);
        fs::create_dir_all(&dir)?;
        let dir = dir.canonicalize()?;
        let mut temporary = tempfile::Builder::new()
            .suffix(".partial")
            .tempfile_in(&dir)?;
        temporary.write_all(&bytes)?;
        temporary.as_file().sync_all()?;
        source.validate_generation()?;
        temporary.persist(dir.join("rows.nav"))?;
        Ok(())
    }

    pub(crate) fn record_persistence(&mut self, saved: bool) {
        self.navigation = if saved {
            NavigationStatus::Saved
        } else {
            NavigationStatus::Unavailable
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::{run_index, IoMode, JobControl};
    use crate::storage::{CsvOptions, WINDOW_BYTES};
    use std::path::Path;
    use std::sync::{Arc, RwLock};

    fn portable_source(path: &Path) -> Arc<Source> {
        let mut source = Source::open(path, CsvOptions::default()).unwrap();
        Arc::get_mut(&mut source).unwrap().version = None;
        source
    }

    #[test]
    fn portable_digest_covers_resumed_prefix_and_rejects_a_same_size_edit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input.csv");
        let mut data = vec![b'a'; WINDOW_BYTES / 2];
        data.push(b'\n');
        data.extend_from_within(..);
        data.extend_from_slice(b"tail\n");
        fs::write(&path, &data).unwrap();
        let mtime = path.metadata().unwrap().modified().unwrap();
        let source = portable_source(&path);
        let mut index = SparseIndex::open(&source);
        let len = (WINDOW_BYTES / 2 + 1) as u64;
        index.observe(0, 0, len);
        index.observe(1, len, 2 * len);
        run_index(
            source.clone(),
            Arc::new(RwLock::new(index)),
            Arc::new(JobControl::new(IoMode::Fast)),
            Arc::default(),
        )
        .unwrap();
        assert_eq!(load(&source).unwrap().1, *blake3::hash(&data).as_bytes());
        assert!(SparseIndex::open(&source).needs_index_job());
        let cancelled = SparseIndex::verify_cached(&source, |_| anyhow::bail!("cancelled"));
        assert!(cancelled.is_err());
        let verified = SparseIndex::verify_cached(&source, |_| Ok(()))
            .unwrap()
            .unwrap();
        assert_eq!(verified.navigation(), NavigationStatus::DigestHit);
        assert_eq!(verified.rows(), 3);
        drop(source);

        data[1] = b'\n';
        fs::write(&path, data).unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        let changed = portable_source(&path);
        assert!(load(&changed).is_some());
        assert!(SparseIndex::verify_cached(&changed, |_| Ok(()))
            .unwrap()
            .is_none());
    }

    #[test]
    fn structural_checks_reject_invalid_offsets_even_with_a_valid_checksum() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input.csv");
        fs::write(&path, "a\n".repeat(513)).unwrap();
        let source = portable_source(&path);
        let mut index = SparseIndex::open(&source);
        for row in 0..513 {
            index.observe(row, row * 2, row * 2 + 2);
        }
        index.finish();
        index
            .persist(&source, Some(blake3::hash(&fs::read(path).unwrap())))
            .unwrap();
        let original = fs::read(directory(&source).join("rows.nav")).unwrap();
        assert!(decode(&source, &original).is_some());
        for (start, invalid) in [
            (72, 0_u64),
            (72, 512),
            (72, u64::MAX),
            (80, 0),
            (80, 257),
            (HEADER_BYTES, 1),
            (HEADER_BYTES + 8, 255),
            (HEADER_BYTES + 16, 512),
            (HEADER_BYTES + 16, source.len),
        ] {
            let mut bytes = original.clone();
            bytes[start..start + 8].copy_from_slice(&invalid.to_le_bytes());
            let end = bytes.len() - CHECKSUM_BYTES;
            let checksum = blake3::hash(&bytes[..end]);
            bytes[end..].copy_from_slice(checksum.as_bytes());
            assert!(decode(&source, &bytes).is_none());
        }
    }
}
