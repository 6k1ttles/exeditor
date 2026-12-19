//! The grid owns one active view. Switching tables parks the whole edit buffer,
//! including its undo/redo stacks, without retaining pages or search results.

use super::{preview, read_page, DeltaBuffer, ForegroundResult, Opened, PageRequest};
use super::{DELTA_BYTES, HISTORY_BYTES};
use anyhow::{bail, Result};
use exeditor::{
    cache::{DiskPolicy, TableId},
    records::{RecordCursor, RecordRef, RecordSource},
    sql::{SqlCursor, SqlDump, SqlTable},
    storage::{CsvOptions, Encoding, Reader, Source},
};
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc, RwLock,
};

pub(super) enum Table {
    Csv(Arc<Source>),
    Sql(Arc<SqlTable>),
}

pub(super) enum Cursor {
    Csv(Reader),
    Sql(Box<SqlCursor>),
}

impl RecordCursor for Cursor {
    fn set_sequential(&mut self, enabled: bool) {
        match self {
            Self::Csv(cursor) => cursor.set_sequential(enabled),
            Self::Sql(cursor) => cursor.set_sequential(enabled),
        }
    }

    fn read_at(&mut self, offset: u64) -> Result<Option<RecordRef<'_>>> {
        match self {
            Self::Csv(cursor) => cursor.read_at(offset),
            Self::Sql(cursor) => cursor.read_at(offset),
        }
    }
}

impl RecordSource for Table {
    type Cursor = Cursor;

    fn cache_origin(&self) -> Option<(&Source, TableId)> {
        match self {
            Self::Csv(source) => source.cache_origin(),
            Self::Sql(table) => table.cache_origin(),
        }
    }

    fn group_weight(&self, record: RecordRef<'_>) -> usize {
        match self {
            Self::Csv(source) => source.group_weight(record),
            Self::Sql(table) => table.group_weight(record),
        }
    }

    fn validate(&self) -> Result<()> {
        match self {
            Self::Csv(source) => source.validate(),
            Self::Sql(table) => table.validate(),
        }
    }

    fn end_offset(&self) -> u64 {
        match self {
            Self::Csv(source) => source.end_offset(),
            Self::Sql(table) => table.end_offset(),
        }
    }

    fn cursor(self: &Arc<Self>) -> Cursor {
        match self.as_ref() {
            Self::Csv(source) => Cursor::Csv(source.cursor()),
            Self::Sql(table) => Cursor::Sql(Box::new(table.cursor())),
        }
    }

    fn decode(&self, record: RecordRef<'_>) -> Result<Vec<String>> {
        match self {
            Self::Csv(source) => source.decode(record),
            Self::Sql(table) => table.decode(record),
        }
    }

    fn nulls(&self, record: RecordRef<'_>) -> Result<Vec<bool>> {
        match self {
            Self::Csv(source) => source.nulls(record),
            Self::Sql(table) => table.nulls(record),
        }
    }

    fn declared_columns(&self) -> Option<&[String]> {
        match self {
            Self::Csv(_) => None,
            Self::Sql(table) => Some(table.columns()),
        }
    }

    fn validate_fields(&self, fields: &[String]) -> Result<()> {
        match self {
            Self::Csv(source) => source.validate_fields(fields),
            Self::Sql(table) => table.validate_fields(fields),
        }
    }
}

#[derive(Default)]
pub(super) struct OpenProgress {
    pub policy: DiskPolicy,
    pub length: AtomicU64,
    pub scanned: AtomicU64,
}

pub(super) struct SqlSession {
    pub dump: SqlDump,
    pub active: usize,
    pub index_bytes: usize,
    pub parked_bytes: usize,
    pub parked_history: usize,
    pub parked_changes: usize,
    pub find_table: String,
    saved: Vec<DeltaBuffer>,
}

impl SqlSession {
    fn new(dump: SqlDump) -> Self {
        let saved = dump
            .tables()
            .iter()
            .map(|_| DeltaBuffer::new(0, 0))
            .collect();
        let index_bytes = dump.tables().iter().map(|table| table.index_bytes()).sum();
        Self {
            dump,
            active: 0,
            index_bytes,
            parked_bytes: 0,
            parked_history: 0,
            parked_changes: 0,
            find_table: String::new(),
            saved,
        }
    }

    pub fn table(&self) -> &Arc<SqlTable> {
        &self.dump.tables()[self.active]
    }

    pub fn dirty(&self, id: usize) -> bool {
        !self.saved[id].is_empty()
    }

    /// The empty slot always belongs to the active table. The other tables'
    /// retained allocations count against the same document budget.
    pub fn switch(&mut self, id: usize, active: &mut DeltaBuffer) -> Result<()> {
        if id == self.active {
            return Ok(());
        }
        let next = &mut self.saved[id];
        let parked_bytes = self.parked_bytes - next.memory_bytes() + active.memory_bytes();
        let parked_history = self.parked_history - next.history_bytes() + active.history_bytes();
        let parked_changes = self.parked_changes - next.len() + active.len();
        next.set_limits(DELTA_BYTES - parked_bytes, HISTORY_BYTES - parked_history)?;
        std::mem::swap(&mut self.saved[self.active], active);
        std::mem::swap(&mut self.saved[id], active);
        self.parked_bytes = parked_bytes;
        self.parked_history = parked_history;
        self.parked_changes = parked_changes;
        self.active = id;
        self.find_table.clear();
        Ok(())
    }
}

pub(super) fn headings(table: &SqlTable) -> Vec<String> {
    table
        .columns()
        .iter()
        .map(|value| preview(value).0)
        .collect()
}

/// Build and validate the catalog off the UI thread. A failed or cancelled
/// open never replaces the previous document or its parked edits.
pub(super) fn open_sql(
    path: PathBuf,
    encoding: Encoding,
    cancelled: &AtomicBool,
    progress: &OpenProgress,
) -> Result<ForegroundResult> {
    let source = Source::open_with_policy(
        &path,
        CsvOptions {
            encoding,
            ..CsvOptions::default()
        },
        progress.policy.clone(),
    )?;
    progress.length.store(source.len, Ordering::Relaxed);
    let dump = SqlDump::scan(source.clone(), |offset| {
        if cancelled.load(Ordering::Relaxed) {
            bail!("Загрузка отменена");
        }
        progress.scanned.store(offset, Ordering::Relaxed);
        Ok(())
    })?;
    let session = SqlSession::new(dump);
    let table = session.table();
    let index = Arc::new(RwLock::new(table.navigation()));
    let page = read_page(
        PageRequest {
            source: table.clone(),
            index: index.clone(),
            start: 0,
            column: 0,
            header: false,
            hits: None,
        },
        cancelled,
    )?;
    Ok(ForegroundResult::Opened(Opened {
        source,
        header: false,
        index,
        headings: headings(table),
        page,
        sql: Some(Box::new(session)),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parked_table_edits_count_against_the_active_tables_budget() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("budget.sql");
        std::fs::write(
            &path,
            "INSERT INTO a VALUES ('a'); INSERT INTO b VALUES ('b');",
        )
        .unwrap();
        let mut session = SqlSession::new(SqlDump::open(&path, Encoding::Utf8).unwrap());
        let mut edits = DeltaBuffer::new(DELTA_BYTES, HISTORY_BYTES);
        edits
            .set(0, 0, "a", "x".repeat(DELTA_BYTES - 1024))
            .unwrap();
        let used = edits.memory_bytes();
        session.switch(1, &mut edits).unwrap();
        assert_eq!(session.parked_bytes, used);
        assert_eq!(session.parked_changes, 1);
        assert!(edits.set(0, 0, "b", "x".repeat(1024)).is_err());
        edits.set(0, 0, "b", "small".into()).unwrap();
        let budget = edits.memory_bytes();
        let history = edits.history_bytes();
        session.switch(0, &mut edits).unwrap();
        assert_eq!(session.parked_bytes, budget);
        assert_eq!(session.parked_history, history);
        assert_eq!(edits.memory_bytes(), used);
        session.switch(1, &mut edits).unwrap();
        assert_eq!(edits.get(0, 0), Some("small"));
        assert!(edits.undo());
        assert!(edits.redo());
    }
}
