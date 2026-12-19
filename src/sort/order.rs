//! Fixed width row ordinals with a sealed directory of block digests.
//! Opening a large order reads the directory only. Every block is checked
//! before it supplies an ordinal, including after a file is replaced.

use super::pages::{PageFile, PageWriter};
use super::{SortSpec, Tick};
use crate::budget::{Budget, Reservation, MIB};
use crate::cache::Layout;
use anyhow::{ensure, Context, Result};
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

const BLOCK: u64 = 65_536;
pub(super) const CHUNK: usize = MIB;
const DIR_LIMIT: usize = 8 * MIB;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortOrigin {
    Dictionary,
    External,
    Saved,
}

/// Immutable source order. The order never contains a filter or user edits.
pub struct Order {
    pub(super) spec: SortSpec,
    pub(super) key: blake3::Hash,
    pub(super) rows: u64,
    pub(super) skip: u64,
    pub(super) pages: Option<PageFile>,
    path: PathBuf,
    primary: PathBuf,
    hashes: Vec<u8>,
    hot: bool,
    origin: SortOrigin,
    _memory: Reservation,
}

fn width(rows: u64) -> usize {
    if rows <= u64::from(u32::MAX) + 1 {
        4
    } else {
        8
    }
}

fn prefix(key: blake3::Hash, rows: u64, count: u64) -> Vec<u8> {
    let mut bytes = Vec::from(*b"EXORDR\x01\n");
    bytes.extend_from_slice(key.as_bytes());
    bytes.extend_from_slice(&rows.to_le_bytes());
    bytes.extend_from_slice(&count.to_le_bytes());
    bytes.push(width(rows) as u8);
    bytes
}

/// One active sort is bound to the exact table generation, comparison rules
/// and header policy. The directory cannot redirect reads to another path.
pub(super) struct Target<'a> {
    pub layout: Layout<'a>,
    pub spec: SortSpec,
    pub rows: u64,
    pub skip: u64,
    pub key: blake3::Hash,
    pub name: String,
    pub pages: String,
}

impl<'a> Target<'a> {
    pub fn new(layout: Layout<'a>, spec: SortSpec, rows: u64) -> Result<Self> {
        let skip = u64::from(spec.header && rows != 0);
        let key = spec.identity(&layout.key, rows);
        ensure!(
            (rows - skip).div_ceil(BLOCK) <= (DIR_LIMIT / 32) as u64,
            "Лимит каталога порядка"
        );
        let stem = format!("sort/{}", key.to_hex());
        Ok(Self {
            layout,
            spec,
            rows,
            skip,
            key,
            name: format!("{stem}.order"),
            pages: format!("{stem}.pages"),
        })
    }

    pub fn load(&self, origin: SortOrigin, tick: Tick<'_>) -> Result<Order> {
        let paths = &self.layout.paths;
        let count = self.rows - self.skip;
        let prefix = prefix(self.key, self.rows, count);
        let bytes = count.div_ceil(BLOCK) as usize * 32;
        let body = count * width(self.rows) as u64;
        let budget = &self.layout.source.policy().budget;
        let memory = budget.reserve(bytes + CHUNK)?;
        for path in paths.candidates(&self.name) {
            tick(0)?;
            let Ok(hashes) = trailer(&path, body, &prefix, bytes, tick) else {
                continue;
            };
            let pages = PageFile::open(
                paths.primary.join(&self.pages),
                self.key,
                count,
                budget,
                tick,
            )
            .ok();
            tick(0)?;
            return Ok(Order {
                key: self.key,
                spec: self.spec.clone(),
                rows: self.rows,
                skip: self.skip,
                hot: path != paths.primary.join(&self.name),
                primary: paths.primary.join(&self.name),
                path,
                hashes,
                origin,
                pages,
                _memory: memory,
            });
        }
        anyhow::bail!("Нет проверенного файла порядка")
    }
}

impl Order {
    pub fn spec(&self) -> &SortSpec {
        &self.spec
    }

    pub fn len(&self) -> u64 {
        self.rows - self.skip
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn origin(&self) -> SortOrigin {
        self.origin
    }

    pub fn on_ssd(&self) -> bool {
        self.hot
    }

    pub fn has_pages(&self) -> bool {
        self.pages.is_some()
    }

    pub(super) fn reader(&self, budget: &Budget) -> Result<Reader<'_>> {
        let (file, hot) = match File::open(&self.path) {
            Ok(file) => (file, self.hot),
            Err(_) if self.hot => (File::open(&self.primary)?, false),
            Err(error) => return Err(error.into()),
        };
        Ok(Reader {
            order: self,
            file,
            hot,
            bytes: Vec::new(),
            loaded: None,
            _memory: budget.reserve(BLOCK as usize * width(self.rows))?,
        })
    }
}

pub(super) struct Reader<'a> {
    order: &'a Order,
    file: File,
    hot: bool,
    bytes: Vec<u8>,
    loaded: Option<u64>,
    _memory: Reservation,
}

impl Reader<'_> {
    pub fn get(&mut self, rank: u64, tick: Tick<'_>) -> Result<u64> {
        ensure!(rank < self.order.len(), "Позиция вне порядка");
        let size = width(self.order.rows);
        let block = rank / BLOCK;
        if self.loaded != Some(block) {
            if let Err(error) = self.load(block, tick) {
                tick(0)?;
                if !self.hot {
                    return Err(error);
                }
                // Retry a disconnected or corrupt SSD against the identical
                // directory digest. Never trust a block merely by filename.
                self.hot = false;
                self.loaded = None;
                self.file = File::open(&self.order.primary)?;
                self.load(block, tick)?;
            }
        }
        let start = (rank % BLOCK) as usize * size;
        let mut bytes = [0; 8];
        bytes[..size].copy_from_slice(&self.bytes[start..start + size]);
        let row = u64::from_le_bytes(bytes);
        ensure!(
            (self.order.skip..self.order.rows).contains(&row),
            "Недопустимый RowId"
        );
        Ok(row)
    }

    fn load(&mut self, block: u64, tick: Tick<'_>) -> Result<()> {
        tick(0)?;
        let first = block * BLOCK;
        let size = width(self.order.rows);
        if self.loaded != block.checked_sub(1) || block == 0 {
            self.file.seek(SeekFrom::Start(first * size as u64))?;
        }
        self.loaded = None;
        self.bytes
            .resize((self.order.len() - first).min(BLOCK) as usize * size, 0);
        self.file.read_exact(&mut self.bytes)?;
        tick(self.bytes.len())?;
        let at = block as usize * 32;
        ensure!(
            blake3::hash(&self.bytes).as_bytes() == &self.order.hashes[at..at + 32],
            "Повреждён блок порядка строк"
        );
        self.loaded = Some(block);
        Ok(())
    }
}

/// A temporary object is always created inside the canonical destination
/// directory, including extended-length Windows paths.
pub(super) struct AtomicFile {
    tmp: BufWriter<NamedTempFile>,
    path: PathBuf,
}

impl AtomicFile {
    pub fn create(target: &Target<'_>, name: &str) -> Result<Self> {
        let path = target.layout.paths.primary.join(name);
        let parent = path.parent().context("Нет каталога сортировки")?;
        std::fs::create_dir_all(parent)?;
        let parent = parent.canonicalize()?;
        let path = parent.join(path.file_name().context("Нет имени объекта")?);
        let file = tempfile::Builder::new()
            .suffix(".partial")
            .tempfile_in(parent)?;
        Ok(Self {
            tmp: BufWriter::with_capacity(CHUNK, file),
            path,
        })
    }

    pub fn write(&mut self, bytes: &[u8], tick: Tick<'_>) -> Result<()> {
        for chunk in bytes.chunks(CHUNK) {
            self.tmp.write_all(chunk)?;
            tick(chunk.len())?;
        }
        Ok(())
    }

    pub fn publish(
        mut self,
        target: &Target<'_>,
        header: &[u8],
        dir: &[u8],
        tick: Tick<'_>,
    ) -> Result<()> {
        let mut hash = blake3::Hasher::new();
        hash.update(header);
        self.write(header, tick)?;
        for chunk in dir.chunks(CHUNK) {
            hash.update(chunk);
            self.write(chunk, tick)?;
        }
        self.write(hash.finalize().as_bytes(), tick)?;
        let tmp = self.tmp.into_inner().map_err(|e| e.into_error())?;
        tmp.as_file().sync_all()?;
        target.layout.source.validate_generation()?;
        tick(0)?;
        tmp.persist(self.path)?;
        Ok(())
    }
}

pub(super) fn trailer(
    path: &Path,
    body: u64,
    expected: &[u8],
    size: usize,
    tick: Tick<'_>,
) -> Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let total = body
        .checked_add((expected.len() + size + 32) as u64)
        .context("Длина кеша")?;
    ensure!(file.metadata()?.len() == total, "Неполный файл порядка");
    file.seek(SeekFrom::Start(body))?;
    let mut header = vec![0; expected.len()];
    file.read_exact(&mut header)?;
    ensure!(header == expected, "Другая версия сортировки");
    let mut hash = blake3::Hasher::new();
    hash.update(&header);
    let mut dir = vec![0; size];
    for part in dir.chunks_mut(CHUNK) {
        file.read_exact(part)?;
        hash.update(part);
        tick(part.len())?;
    }
    let mut checksum = [0; 32];
    file.read_exact(&mut checksum)?;
    ensure!(
        hash.finalize().as_bytes() == &checksum,
        "Повреждён каталог сортировки"
    );
    Ok(dir)
}

pub(super) struct Output {
    file: AtomicFile,
    pages: Option<PageWriter>,
    block: Vec<u8>,
    hashes: Vec<u8>,
    size: usize,
    count: u64,
}

impl Output {
    pub fn new(target: &Target<'_>, pages: bool) -> Result<Self> {
        let size = width(target.rows);
        Ok(Self {
            file: AtomicFile::create(target, &target.name)?,
            pages: pages.then(|| PageWriter::new(target)).transpose()?,
            block: Vec::with_capacity(BLOCK as usize * size),
            hashes: Vec::new(),
            size,
            count: 0,
        })
    }

    pub fn push(&mut self, row: u64, payload: &[u8], tick: Tick<'_>) -> Result<()> {
        if let Some(pages) = &mut self.pages {
            pages.push(self.count, row, payload, tick)?;
        }
        self.block
            .extend_from_slice(&row.to_le_bytes()[..self.size]);
        self.count += 1;
        if self.count.is_multiple_of(BLOCK) {
            self.flush(tick)?;
        }
        Ok(())
    }

    fn flush(&mut self, tick: Tick<'_>) -> Result<()> {
        if !self.block.is_empty() {
            self.hashes
                .extend_from_slice(blake3::hash(&self.block).as_bytes());
            self.file.write(&self.block, tick)?;
            self.block.clear();
        }
        Ok(())
    }

    pub fn publish(mut self, target: &Target<'_>, tick: Tick<'_>) -> Result<()> {
        ensure!(
            self.count == target.rows - target.skip,
            "Неполная сортировка"
        );
        self.flush(tick)?;
        if let Some(pages) = self.pages {
            pages.publish(target, tick)?;
        }
        let header = prefix(target.key, target.rows, self.count);
        self.file.publish(target, &header, &self.hashes, tick)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sort::SortKey;
    use crate::storage::{CsvOptions, Source};
    use std::fs;

    #[test]
    fn cancelled_atomic_publication_keeps_the_existing_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.csv");
        fs::write(&path, b"a\n").unwrap();
        let source = Source::open(&path, CsvOptions::default()).unwrap();
        source.remember_digest(Some(blake3::hash(b"a\n")));
        let layout = Layout::new(source.as_ref()).unwrap();
        let spec = SortSpec {
            keys: vec![SortKey::default()],
            header: false,
        };
        let target = Target::new(layout, spec, 1).unwrap();
        let mut output = Output::new(&target, false).unwrap();
        output.push(0, &[], &|_| Ok(())).unwrap();
        output.publish(&target, &|_| Ok(())).unwrap();
        let path = target.layout.paths.primary.join(&target.name);
        let intact = fs::read(&path).unwrap();
        let mut replacement = Output::new(&target, false).unwrap();
        replacement.push(0, &[], &|_| Ok(())).unwrap();
        let cancelled = replacement.publish(&target, &|written| {
            if written == 0 {
                anyhow::bail!("cancelled after sync before rename");
            }
            Ok(())
        });
        assert!(cancelled.unwrap_err().to_string().contains("after sync"));
        assert_eq!(fs::read(&path).unwrap(), intact);
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }
}
