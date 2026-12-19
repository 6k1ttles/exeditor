//! Streaming, read-only view over a text SQL dump. Tables share the file and
//! index storage, but expose independent ordinals, cursors and column layouts.
//! Syntax is interpreted only to locate data. No SQL statements are executed.

mod index;
mod lexer;
mod parser;

use crate::csv::{decode_bytes, encode_record};
use crate::index::SparseIndex;
use crate::records::{Record, RecordCursor, RecordRef, RecordSource};
use crate::storage::{CsvOptions, Encoding, Source};
use anyhow::{ensure, Context, Result};
use index::{Index, PageCache, Run, Scratch};
use lexer::Lexer;
use std::path::Path;
use std::sync::Arc;

/// Catalog in declaration order, including empty tables.
pub struct SqlDump {
    tables: Vec<Arc<SqlTable>>,
}

impl SqlDump {
    /// Open and index a dump synchronously. GUI callers use `scan` in a worker.
    pub fn open(path: &Path, encoding: Encoding) -> Result<Self> {
        let options = CsvOptions {
            encoding,
            ..CsvOptions::default()
        };
        Self::scan(Source::open(path, options)?, |_| Ok(()))
    }

    /// The callback receives the absolute input offset at buffer refills.
    /// Returning an error cancels the scan and drops any scratch file.
    pub fn scan(source: Arc<Source>, progress: impl FnMut(u64) -> Result<()>) -> Result<Self> {
        parser::scan(source, progress)
    }

    /// Each handle keeps its file and any spilled index alive independently.
    pub fn tables(&self) -> &[Arc<SqlTable>] {
        &self.tables
    }
}

/// A table-local record source. Locator N denotes tuple N, even when adjacent
/// rows reside in different statements separated by unrelated tables.
pub struct SqlTable {
    ordinal: usize,
    source: Arc<Source>,
    name: String,
    columns: Vec<String>,
    layouts: Vec<Arc<[usize]>>,
    index: Index,
    scratch: Scratch,
}

impl SqlTable {
    /// Qualified display name with identifier delimiters removed.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Declaration order, independent of individual INSERT column lists.
    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    /// Exact number of tuples. The declaration is never a data row.
    pub fn row_count(&self) -> u64 {
        self.index.rows
    }

    /// Constant-size adapter for the grid's shared navigation API.
    pub fn navigation(&self) -> SparseIndex {
        SparseIndex::ordinals(self.row_count())
    }

    /// Resident restart metadata for this table, excluding shared file buffers.
    pub fn index_bytes(&self) -> usize {
        self.index.memory_bytes()
    }

    /// Export the active table as CSV in the selected source encoding.
    pub(crate) fn export_options(&self) -> CsvOptions {
        CsvOptions {
            encoding: self.source.options.encoding,
            max_record_bytes: self.source.options.max_record_bytes,
            ..CsvOptions::default()
        }
    }

    fn projection(&self, id: u32) -> Result<Option<&[usize]>> {
        if id == 0 {
            Ok(None)
        } else {
            self.layouts
                .get((id - 1) as usize)
                .map(|layout| Some(layout.as_ref()))
                .context("Неизвестный порядок столбцов INSERT")
        }
    }
}

/// One restart-page cache, one streaming lexer and one reusable record buffer.
pub struct SqlCursor {
    table: Arc<SqlTable>,
    input: Lexer<'static>,
    cache: PageCache,
    run: Option<Run>,
    next: u64,
    frame: Vec<u8>,
}

impl RecordCursor for SqlCursor {
    fn set_sequential(&mut self, enabled: bool) {
        self.input.set_sequential(enabled);
    }

    /// Sequential reads stay within the current VALUES run. A random seek
    /// starts at a known tuple and skips at most 255 preceding tuples.
    fn read_at(&mut self, offset: u64) -> Result<Option<RecordRef<'_>>> {
        if offset == self.table.row_count() {
            return Ok(None);
        }
        if self
            .run
            .as_ref()
            .is_none_or(|run| offset < self.next || offset >= run.end)
        {
            let run = self
                .table
                .index
                .find(offset, &self.table.scratch, &mut self.cache)?;
            self.input.seek(run.offset);
            self.next = run.first;
            self.run = Some(run);
        }
        let run = self.run.as_ref().expect("run resolved above");
        let limit = self.table.source.options.max_record_bytes;
        self.frame.clear();
        self.frame.extend_from_slice(&run.layout.to_le_bytes());
        while self.next <= offset {
            if self.next > run.first {
                self.input.next(false)?;
                ensure!(
                    self.input.symbol(b','),
                    "Нарушена последовательность VALUES"
                );
            }
            self.input.next(false)?;
            let capture = (self.next == offset).then_some(&mut self.frame);
            parser::tuple(&mut self.input, limit, capture).with_context(|| {
                format!("Таблица {}, строка {}", self.table.name, self.next + 1)
            })?;
            self.next += 1;
        }
        Ok(Some(Record {
            offset,
            next_offset: self.next,
            bytes: self.frame.as_slice(),
        }))
    }
}

/// Consume an integer from the private cursor frame without trusting its length.
fn read_u32(bytes: &mut &[u8]) -> Result<u32> {
    let (word, rest) = bytes
        .split_first_chunk::<4>()
        .context("Неполная запись SQL")?;
    *bytes = rest;
    Ok(u32::from_le_bytes(*word))
}

impl RecordSource for SqlTable {
    type Cursor = SqlCursor;

    fn cache_origin(&self) -> Option<(&Source, crate::cache::TableId)> {
        Some((&self.source, crate::cache::TableId::Sql(self.ordinal)))
    }

    fn group_weight(&self, record: RecordRef<'_>) -> usize {
        // Omitted columns still materialize a displayed NULL for every row.
        record.bytes.len().max(self.columns.len() * 4)
    }

    fn validate(&self) -> Result<()> {
        self.source.validate()
    }

    fn end_offset(&self) -> u64 {
        self.row_count()
    }

    fn cursor(self: &Arc<Self>) -> SqlCursor {
        SqlCursor {
            table: self.clone(),
            input: Lexer::new(&self.source, None),
            cache: PageCache::default(),
            run: None,
            next: 0,
            frame: Vec::new(),
        }
    }

    /// A frame starts with the INSERT layout ID. Field lengths distinguish
    /// empty strings from SQL NULL. The text grid renders NULL and omitted
    /// columns as "NULL" without evaluating defaults or expressions.
    fn decode(&self, record: RecordRef<'_>) -> Result<Vec<String>> {
        let mut bytes = record.bytes;
        let projection = self.projection(read_u32(&mut bytes)?)?;
        let width = projection.map_or(self.columns.len(), <[usize]>::len);
        let mut fields = if width < self.columns.len() {
            vec![String::from("NULL"); self.columns.len()]
        } else {
            vec![String::new(); width]
        };
        for i in 0..width {
            let column = projection.map_or(i, |order| order[i]);
            let len = read_u32(&mut bytes)?;
            fields[column] = if len == parser::NULL_LEN {
                String::from("NULL")
            } else {
                let (raw, rest) = bytes
                    .split_at_checked(len as usize)
                    .context("Неполное поле SQL")?;
                bytes = rest;
                decode_bytes(raw, self.source.options.encoding)?
            };
        }
        ensure!(bytes.is_empty(), "Лишние поля записи SQL");
        Ok(fields)
    }

    fn declared_columns(&self) -> Option<&[String]> {
        Some(self.columns())
    }

    fn nulls(&self, record: RecordRef<'_>) -> Result<Vec<bool>> {
        let mut bytes = record.bytes;
        let projection = self.projection(read_u32(&mut bytes)?)?;
        let width = projection.map_or(self.columns.len(), <[usize]>::len);
        let mut missing = vec![true; self.columns.len()];
        for i in 0..width {
            let column = projection.map_or(i, |order| order[i]);
            let len = read_u32(&mut bytes)?;
            if len != parser::NULL_LEN {
                bytes = bytes.get(len as usize..).context("Неполное поле SQL")?;
                missing[column] = false;
            }
        }
        ensure!(bytes.is_empty(), "Лишние поля записи SQL");
        Ok(missing)
    }

    fn validate_fields(&self, fields: &[String]) -> Result<()> {
        ensure!(
            fields.len() == self.columns.len(),
            "Изменилось число столбцов SQL"
        );
        encode_record(fields, &self.export_options()).map(drop)
    }
}
