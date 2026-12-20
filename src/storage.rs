//! Bounded, read-only mapping shared by CSV readers and SQL dump cursors.
//!
//! Only a single 8 MiB window is mapped per reader. On Windows the handle denies
//! writers and deletion. On Unix callers must keep the file immutable while it
//! is open: metadata checks detect normal changes, but cannot make `mmap` safe
//! against a concurrent truncate between a check and a page fault.

use crate::budget::{Reservation, MIB};
use crate::cache::DiskPolicy;
use crate::csv::scan::RecordScanner;
use crate::records::{RecordCursor, RecordRef};
use anyhow::{bail, Context, Result};
use memmap2::{Mmap, MmapOptions};
use std::{
    fs::{File, Metadata, OpenOptions},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::SystemTime,
};

mod version;

/// Owned record type retained for callers of `Reader::next_record`.
pub use crate::records::Record;

pub const WINDOW_BYTES: usize = 8 * 1024 * 1024;
pub const DEFAULT_MAX_RECORD_BYTES: usize = 8 * 1024 * 1024;

/// The numeric tags are part of the version 1 navigation key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Encoding {
    #[default]
    Utf8 = 0,
    Windows1251 = 1,
}

/// CSV quoting dialect. Numeric tags are part of the navigation and cache keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum CsvDialect {
    /// Strict RFC 4180 quoting with escaped quotes and multiline fields.
    #[default]
    Standard = 0,
    /// Quotes are ordinary characters; records end strictly at LF or CRLF.
    Literal = 1,
}

#[derive(Debug, Clone)]
pub struct CsvOptions {
    pub delimiter: u8,
    pub encoding: Encoding,
    /// Quoting mode used by scanning, decoding, editing and cache keying.
    pub dialect: CsvDialect,
    /// Largest logical record, excluding its line ending. Oversized input
    /// produces a recoverable error rather than an unbounded allocation.
    pub max_record_bytes: usize,
}

impl Default for CsvOptions {
    fn default() -> Self {
        Self {
            delimiter: b',',
            encoding: Encoding::Utf8,
            dialect: CsvDialect::Standard,
            max_record_bytes: DEFAULT_MAX_RECORD_BYTES,
        }
    }
}

#[derive(Debug)]
pub struct Source {
    pub path: PathBuf,
    pub len: u64,
    pub options: CsvOptions,
    file: File,
    policy: DiskPolicy,
    digest: OnceLock<blake3::Hash>,
    // Covers the resident navigation/catalog, edits, history, page and
    // foreground scratch space. Search and build buffers are separate.
    _resident: Reservation,
    modified: Option<SystemTime>,
    /// Opaque file-system change token. Volumes without one use a content digest.
    pub(crate) version: Option<blake3::Hash>,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl Source {
    /// Open a handle and read metadata only; opening never scans the file.
    pub fn open(path: &Path, options: CsvOptions) -> Result<Arc<Self>> {
        Self::open_with_policy(path, options, DiskPolicy::default())
    }

    /// Keep a single policy and memory ledger for the lifetime of the handle.
    pub fn open_with_policy(
        path: &Path,
        options: CsvOptions,
        policy: DiskPolicy,
    ) -> Result<Arc<Self>> {
        let resident = policy
            .budget
            .reserve(208 * MIB)
            .or_else(|_| policy.budget.heavy(208 * MIB))?;
        if options.delimiter == 0
            || options.delimiter >= 128
            || matches!(options.delimiter, b'"' | b'\r' | b'\n')
        {
            bail!("Разделитель должен быть ASCII-символом, кроме кавычки, NUL и перевода строки");
        }
        if options.max_record_bytes == 0 {
            bail!("Лимит размера записи должен быть больше нуля");
        }
        let path = path.canonicalize().context("Не удалось найти файл")?;
        let mut open = OpenOptions::new();
        open.read(true);
        // Denying write/delete sharing also protects mapped pages from external
        // truncation on Windows. This may reject files already open for writing.
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            open.share_mode(1); // FILE_SHARE_READ
        }
        let file = open.open(&path).context("Не удалось открыть файл")?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            bail!("Можно открыть только обычный файл");
        }
        let version = version::read(&file, &path);
        Ok(Arc::new(Self {
            path,
            len: metadata.len(),
            options,
            file,
            policy,
            digest: OnceLock::new(),
            _resident: resident,
            modified: metadata.modified().ok(),
            version,
            #[cfg(unix)]
            identity: version::identity(&metadata),
        }))
    }

    /// Disk roots and the shared engine budget used for this document.
    pub fn policy(&self) -> &DiskPolicy {
        &self.policy
    }

    /// Only a complete sequential scan can supply a portable generation.
    pub(crate) fn remember_digest(&self, digest: Option<blake3::Hash>) {
        if let Some(value) = digest {
            let _ = self.digest.set(value);
        }
    }

    pub(crate) fn cache_generation(&self) -> Option<blake3::Hash> {
        let mut hash = blake3::Hasher::new();
        hash.update(b"exeditor/table-v1");
        hash.update(self.navigation_signature().as_bytes());
        if self.version.is_none() {
            hash.update(self.digest.get()?.as_bytes());
        }
        Some(hash.finalize())
    }

    pub fn reader(self: &Arc<Self>) -> Reader {
        Reader {
            source: Arc::clone(self),
            map: None,
            map_offset: 0,
            sequential: false,
            digest: None,
            split_record: Vec::new(),
        }
    }

    fn metadata_matches(&self, metadata: &Metadata) -> bool {
        let unchanged = metadata.len() == self.len && metadata.modified().ok() == self.modified;
        #[cfg(unix)]
        {
            unchanged && version::identity(metadata) == self.identity
        }
        #[cfg(not(unix))]
        {
            unchanged
        }
    }

    /// Check both the open handle and its pathname for normal modifications.
    /// This is a detection aid, not synchronization with uncooperative writers.
    pub fn validate(&self) -> Result<()> {
        let handle_metadata = self.file.metadata().context("Файл больше недоступен")?;
        let path_metadata = self
            .path
            .metadata()
            .context("Исходный файл перемещён или удалён")?;
        if !self.metadata_matches(&handle_metadata) || !self.metadata_matches(&path_metadata) {
            bail!("Исходный файл изменён другим процессом. Закройте и откройте его заново");
        }
        Ok(())
    }

    /// Recheck the file generation before trusting or publishing persistent offsets.
    pub(crate) fn validate_generation(&self) -> Result<()> {
        self.validate()?;
        if self.version.is_some() && self.version != version::read(&self.file, &self.path) {
            bail!("Версия файла изменилась во время обработки");
        }
        Ok(())
    }

    /// Excludes the header switch, which affects presentation only.
    /// Non-standard dialects append a NUL-prefixed tag (impossible in file paths)
    /// so Standard caches retain their exact version 1 keys and never mix with Literal.
    pub(crate) fn navigation_key(&self) -> blake3::Hash {
        let mut key = blake3::Hasher::new();
        key.update(&[self.options.delimiter, self.options.encoding as u8]);
        key.update(&(self.options.max_record_bytes as u64).to_le_bytes());
        if self.options.dialect != CsvDialect::Standard {
            key.update(&[0, self.options.dialect as u8]);
        }
        key.update(self.path.as_os_str().as_encoded_bytes());
        key.finalize()
    }

    pub(crate) fn navigation_signature(&self) -> blake3::Hash {
        let mut hash = blake3::Hasher::new();
        hash.update(self.navigation_key().as_bytes());
        hash.update(&self.len.to_le_bytes());
        if let Some(time) = self.modified {
            let duration = time.duration_since(SystemTime::UNIX_EPOCH);
            hash.update(&[u8::from(duration.is_ok())]);
            hash.update(
                &duration
                    .unwrap_or_else(|e| e.duration())
                    .as_nanos()
                    .to_le_bytes(),
            );
        }
        if let Some(version) = self.version {
            hash.update(version.as_bytes());
        }
        hash.finalize()
    }
}

/// A single bounded mapping, with scratch space only for records spanning windows.
pub struct Reader {
    source: Arc<Source>,
    map: Option<Mmap>,
    map_offset: u64,
    sequential: bool,
    digest: Option<Box<blake3::Hasher>>,
    split_record: Vec<u8>,
}

impl Reader {
    /// SQL catalog scans read the entire file in order, just like CSV indexing.
    pub(crate) fn track_generation(&mut self) {
        if self.source.version.is_none() {
            self.digest = Some(Box::default());
        }
    }

    /// Start hashing at byte zero, including any prefix already visited by the GUI.
    /// Subsequent mappings extend the digest during the normal sequential scan.
    pub(crate) fn hash_prefix(
        &mut self,
        end: u64,
        mut checkpoint: impl FnMut(usize) -> Result<()>,
    ) -> Result<()> {
        self.digest = Some(Box::default());
        self.map = None;
        let mut position = 0;
        let limit = if end == self.source.len {
            end
        } else {
            end / WINDOW_BYTES as u64 * WINDOW_BYTES as u64
        };
        while position < limit {
            checkpoint(0)?;
            self.ensure_window(position)?;
            let bytes = self.mapped_bytes();
            checkpoint(bytes)?;
            position += bytes as u64;
        }
        Ok(())
    }

    pub(crate) fn content_digest(&self) -> Option<blake3::Hash> {
        self.digest
            .as_ref()
            .filter(|h| h.count() == self.source.len)
            .map(|h| h.finalize())
    }

    /// Bounded window readahead helps sequential jobs avoid one physical read
    /// per page. Foreground random lookups keep readahead disabled. Throughput
    /// is separately limited by JobControl, rather than by serial page faults.
    pub fn set_sequential(&mut self, sequential: bool) {
        self.sequential = sequential;
        #[cfg(unix)]
        if let Some(map) = &self.map {
            let _ = map.advise(if sequential {
                memmap2::Advice::Sequential
            } else {
                memmap2::Advice::Random
            });
        }
    }

    fn ensure_window(&mut self, offset: u64) -> Result<()> {
        if self.map.as_ref().is_some_and(|map| {
            offset >= self.map_offset && offset - self.map_offset < map.len() as u64
        }) {
            return Ok(());
        }
        self.source.validate()?;
        if offset >= self.source.len {
            bail!("Смещение за пределами файла");
        }
        // 8 MiB is aligned to the allocation granularity on supported desktop
        // platforms (including Windows' 64 KiB mapping alignment).
        self.map_offset = offset / WINDOW_BYTES as u64 * WINDOW_BYTES as u64;
        let len = (self.source.len - self.map_offset).min(WINDOW_BYTES as u64) as usize;
        // Never retain the old and new mapped windows together.
        self.map = None;
        // SAFETY: the handle is read-only and the range is checked against the
        // current metadata. Windows denies external writers. On Unix the public
        // Source contract requires that the input remains immutable while open.
        let map = unsafe {
            MmapOptions::new()
                .offset(self.map_offset)
                .len(len)
                .map(&self.source.file)
        }
        .context("Не удалось отобразить окно файла в память")?;
        // Each mapping is limited to 8 MiB. Sequential jobs can prefetch within
        // the window; foreground seeks avoid unnecessary readahead.
        #[cfg(unix)]
        let _ = map.advise(if self.sequential {
            memmap2::Advice::Sequential
        } else {
            memmap2::Advice::Random
        });
        if let Some(hash) = &mut self.digest {
            if hash.count() != self.map_offset {
                bail!("Нарушена последовательность проверки CSV");
            }
            hash.update(&map);
        }
        self.map = Some(map);
        Ok(())
    }

    pub fn mapped_bytes(&self) -> usize {
        self.map.as_ref().map_or(0, |m| m.len())
    }

    /// Borrow the remaining part of one mapping. Only the ordered reader
    /// advances the file and hashes windows during parallel processing.
    pub(crate) fn window_from(&mut self, offset: u64) -> Result<&[u8]> {
        self.ensure_window(offset)?;
        let local = (offset - self.map_offset) as usize;
        Ok(&self.map.as_ref().expect("window was installed")[local..])
    }

    /// Read an owned logical CSV record from a known record boundary.
    pub fn next_record(&mut self, offset: u64) -> Result<Option<Record>> {
        Ok(self.read_at(offset)?.map(|record| Record {
            offset,
            next_offset: record.next_offset,
            bytes: record.bytes.to_vec(),
        }))
    }

    /// Reuse a caller-owned buffer. The returned offsets include the terminator.
    pub fn next_record_into(
        &mut self,
        offset: u64,
        buffer: &mut Vec<u8>,
    ) -> Result<Option<(u64, u64)>> {
        buffer.clear();
        let Some(record) = self.read_at(offset)? else {
            return Ok(None);
        };
        buffer.extend_from_slice(record.bytes);
        Ok(Some((offset, record.next_offset)))
    }
}

impl RecordCursor for Reader {
    fn set_sequential(&mut self, enabled: bool) {
        Reader::set_sequential(self, enabled);
    }

    /// Borrow the mapped bytes for a single-window record. Only a crossing
    /// record needs to be copied before the reader releases the old mapping.
    fn read_at(&mut self, offset: u64) -> Result<Option<RecordRef<'_>>> {
        if offset == self.source.len {
            return Ok(None);
        }
        let mut scanner = RecordScanner::default();
        self.split_record.clear();
        let mut position = offset;
        let (next_offset, mapped_range) = loop {
            self.ensure_window(position)?;
            let map = self.map.as_ref().expect("window was installed");
            let local = (position - self.map_offset) as usize;
            let part = &map[local..];
            let eof = position + part.len() as u64 == self.source.len;
            if let Some(end) = scanner.advance(part, offset, &self.source.options, eof)? {
                let next_offset = position + end.consumed as u64;
                if self.split_record.is_empty() {
                    break (next_offset, Some(local..local + end.payload_len));
                }
                // A CR at the end of the previous mapping can belong to CRLF.
                let extra = end.payload_len.saturating_sub(self.split_record.len());
                self.split_record.extend_from_slice(&part[..extra]);
                self.split_record.truncate(end.payload_len);
                break (next_offset, None);
            }
            self.split_record.extend_from_slice(part);
            position += part.len() as u64;
        };
        let bytes = match mapped_range {
            Some(range) => &self.map.as_ref().expect("window was installed")[range],
            None => self.split_record.as_slice(),
        };
        Ok(Some(Record {
            offset,
            next_offset,
            bytes,
        }))
    }
}
