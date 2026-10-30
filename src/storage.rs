//! Bounded, read-only mapping of an immutable CSV source.
//!
//! Only a single 8 MiB window is mapped per reader. On Windows the handle denies
//! writers and deletion. On Unix callers must keep the file immutable while it
//! is open: metadata checks detect normal changes, but cannot make `mmap` safe
//! against a concurrent truncate between a check and a page fault.

use anyhow::{bail, Context, Result};
use memchr::{memchr, memchr3};
use memmap2::{Mmap, MmapOptions};
use std::{
    fs::{File, Metadata, OpenOptions},
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

pub const WINDOW_BYTES: usize = 8 * 1024 * 1024;
pub const DEFAULT_MAX_RECORD_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Encoding {
    #[default]
    Utf8,
    Windows1251,
}

#[derive(Debug, Clone)]
pub struct CsvOptions {
    pub delimiter: u8,
    pub encoding: Encoding,
    /// Largest logical record, excluding its line ending. Oversized input
    /// produces a recoverable error rather than an unbounded allocation.
    pub max_record_bytes: usize,
}

impl Default for CsvOptions {
    fn default() -> Self {
        Self {
            delimiter: b',',
            encoding: Encoding::Utf8,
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
    modified: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64),
}

impl Source {
    /// Open a handle and read metadata only; opening never scans the file.
    pub fn open(path: &Path, options: CsvOptions) -> Result<Arc<Self>> {
        if options.delimiter == 0
            || options.delimiter >= 128
            || matches!(options.delimiter, b'"' | b'\r' | b'\n')
        {
            bail!("Разделитель должен быть ASCII-символом, кроме кавычки, NUL и перевода строки");
        }
        if options.max_record_bytes == 0 {
            bail!("Лимит размера записи должен быть больше нуля");
        }
        let path = path.canonicalize().context("Не удалось найти CSV-файл")?;
        let mut open = OpenOptions::new();
        open.read(true);
        // Denying write/delete sharing also protects mapped pages from external
        // truncation on Windows. This may reject files already open for writing.
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            open.share_mode(1); // FILE_SHARE_READ
        }
        let file = open.open(&path).context("Не удалось открыть CSV-файл")?;
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            bail!("Можно открыть только обычный файл");
        }
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt;
            (metadata.dev(), metadata.ino())
        };
        Ok(Arc::new(Self {
            path,
            len: metadata.len(),
            options,
            file,
            modified: metadata.modified().ok(),
            #[cfg(unix)]
            identity,
        }))
    }

    pub fn reader(self: &Arc<Self>) -> Reader {
        Reader {
            source: Arc::clone(self),
            map: None,
            map_offset: 0,
            sequential: false,
        }
    }

    fn metadata_matches(&self, metadata: &Metadata) -> bool {
        let unchanged = metadata.len() == self.len && metadata.modified().ok() == self.modified;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            unchanged && (metadata.dev(), metadata.ino()) == self.identity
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
}

#[derive(Debug, Clone)]
pub struct Record {
    pub offset: u64,
    pub next_offset: u64,
    /// Exact bytes, including the first-record BOM if present, excluding the
    /// final LF or CRLF. Embedded newlines inside quoted fields remain intact.
    pub bytes: Vec<u8>,
}

pub struct Reader {
    source: Arc<Source>,
    map: Option<Mmap>,
    map_offset: u64,
    sequential: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FieldState {
    Start,
    Bare,
    Quoted,
    Closed,
}

impl Reader {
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
        self.map = None; // Never retain the old and new mapped windows together.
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
        self.map = Some(map);
        Ok(())
    }

    pub fn mapped_bytes(&self) -> usize {
        self.map.as_ref().map_or(0, |m| m.len())
    }

    /// Read one complete logical CSV record from a known record boundary.
    /// Invalid quoting and oversized records are reported without scanning the
    /// remainder of the file. Standalone CR is data; record endings are LF/CRLF.
    pub fn next_record(&mut self, offset: u64) -> Result<Option<Record>> {
        self.read_record(offset, Vec::new())
    }

    /// Allocation-reusing variant for sequential scans. The payload is placed
    /// in `buffer`; the returned pair contains (offset, next_offset). This keeps
    /// the common scan path to one reusable record allocation per reader.
    pub fn next_record_into(
        &mut self,
        offset: u64,
        buffer: &mut Vec<u8>,
    ) -> Result<Option<(u64, u64)>> {
        let mut reusable = std::mem::take(buffer);
        reusable.clear();
        match self.read_record(offset, reusable)? {
            Some(record) => {
                *buffer = record.bytes;
                Ok(Some((record.offset, record.next_offset)))
            }
            None => Ok(None),
        }
    }

    fn read_record(&mut self, offset: u64, mut bytes: Vec<u8>) -> Result<Option<Record>> {
        if offset == self.source.len {
            return Ok(None);
        }
        if offset > self.source.len {
            bail!("Смещение за пределами файла");
        }
        let mut position = offset;
        let mut state = FieldState::Start;
        let mut pending_cr_after_quote = false;
        let max_bytes = self.source.options.max_record_bytes;
        let delimiter = self.source.options.delimiter;

        while position < self.source.len {
            self.ensure_window(position)?;
            let map = self.map.as_ref().expect("window was installed");
            let local = (position - self.map_offset) as usize;
            let available = &map[local..];
            // Allow a final CRLF beyond the payload cap, but never scan an
            // unbounded malformed record or reserve memory based on file size.
            let remaining = max_bytes.saturating_add(2).saturating_sub(bytes.len());
            if remaining == 0 {
                bail!("Запись со смещения {offset} превышает лимит {max_bytes} байт");
            }
            let chunk = &available[..available.len().min(remaining)];
            let mut cursor = 0;
            if position == 0
                && self.source.options.encoding == Encoding::Utf8
                && chunk.starts_with(b"\xef\xbb\xbf")
            {
                cursor = 3;
            }
            while cursor < chunk.len() {
                if pending_cr_after_quote {
                    if chunk[cursor] != b'\n' {
                        bail!("После закрывающей кавычки ожидается разделитель или конец записи (смещение {})", position + cursor as u64);
                    }
                    return self.finish_record(offset, position, chunk, cursor, bytes);
                }
                let found = if state == FieldState::Quoted {
                    memchr(b'"', &chunk[cursor..])
                } else {
                    memchr3(b'"', delimiter, b'\n', &chunk[cursor..])
                };
                let event = found.map_or(chunk.len(), |n| cursor + n);
                if event > cursor {
                    match state {
                        FieldState::Closed => {
                            if event - cursor == 1 && chunk[cursor] == b'\r' {
                                pending_cr_after_quote = true;
                            } else {
                                bail!(
                                    "Недопустимые символы после закрывающей кавычки (смещение {})",
                                    position + cursor as u64
                                );
                            }
                        }
                        FieldState::Start => state = FieldState::Bare,
                        _ => {}
                    }
                }
                if event == chunk.len() {
                    break;
                }
                let byte = chunk[event];
                if pending_cr_after_quote {
                    if byte == b'\n' {
                        return self.finish_record(offset, position, chunk, event, bytes);
                    }
                    bail!(
                        "После CR ожидается LF (смещение {})",
                        position + event as u64
                    );
                }
                match (state, byte) {
                    (FieldState::Quoted, b'"') => state = FieldState::Closed,
                    (FieldState::Closed, b'"') => state = FieldState::Quoted,
                    (FieldState::Start, b'"') => state = FieldState::Quoted,
                    (FieldState::Bare, b'"') => {
                        bail!(
                            "Кавычка внутри неэкранированного поля (смещение {})",
                            position + event as u64
                        )
                    }
                    (_, b'\n') => return self.finish_record(offset, position, chunk, event, bytes),
                    (_, value) if value == delimiter => state = FieldState::Start,
                    _ => unreachable!("SIMD scanner emitted an unexpected byte"),
                }
                cursor = event + 1;
            }
            bytes.extend_from_slice(chunk);
            position += chunk.len() as u64;
        }

        if state == FieldState::Quoted {
            bail!("Незакрытая кавычка в записи со смещения {offset}");
        }
        if pending_cr_after_quote {
            bail!("Одиночный CR после закрывающей кавычки (смещение {offset})");
        }
        if bytes.len() > max_bytes {
            bail!("Запись со смещения {offset} превышает лимит {max_bytes} байт");
        }
        Ok(Some(Record {
            offset,
            next_offset: position,
            bytes,
        }))
    }

    fn finish_record(
        &self,
        offset: u64,
        position: u64,
        chunk: &[u8],
        newline: usize,
        mut bytes: Vec<u8>,
    ) -> Result<Option<Record>> {
        bytes.extend_from_slice(&chunk[..newline]);
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
        if bytes.len() > self.source.options.max_record_bytes {
            bail!(
                "Запись со смещения {offset} превышает лимит {} байт",
                self.source.options.max_record_bytes
            );
        }
        Ok(Some(Record {
            offset,
            next_offset: position + newline as u64 + 1,
            bytes,
        }))
    }
}
