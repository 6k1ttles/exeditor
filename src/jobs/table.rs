//! Jobs for indexed tables. Search and filtered export share original row
//! identities and the same decoded predicate after applying the edit snapshot.

use super::{
    check_control, commit_export, export_file, finish, publish, publish_search, JobControl,
    JobProgress, Matcher, SearchHit, SearchQuery, SearchState, IO_BATCH, PUBLISH_INTERVAL,
    ROW_BATCH,
};
use crate::csv::encode_record;
use crate::delta::DeltaSnapshot;
use crate::records::{RecordCursor, RecordSource};
use crate::sql::SqlTable;
use anyhow::{Context, Result};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// A locator can be an ordinal. Account for the payload processed rather than
/// interpreting a cursor difference as a physical number of bytes.
fn walk<S: RecordSource>(
    source: &Arc<S>,
    delta: &DeltaSnapshot,
    query: Option<SearchQuery>,
    control: &JobControl,
    status: &mut JobProgress,
    mut visit: impl FnMut(&mut JobProgress, SearchHit, Option<&[String]>) -> Result<usize>,
) -> Result<()> {
    check_control(control)?;
    source.validate()?;
    let matcher = query.map(Matcher::new);
    let mut reader = source.cursor();
    let mut offset = 0;
    let mut pending = 0usize;
    loop {
        check_control(control)?;
        let Some(record) = reader.read_at(offset)? else {
            break;
        };
        let row = status.rows;
        let fields = source
            .fields_with_edits(row, record, delta)
            .with_context(|| format!("Строка {}", row + 1))?;
        let keep = matcher.as_ref().is_none_or(|m| m.matches(&fields));
        status.rows += 1;
        status.matches += u64::from(keep);
        status.bytes += record.bytes.len() as u64;
        let written = visit(
            status,
            SearchHit { row, offset },
            keep.then_some(fields.as_slice()),
        )?;
        pending += record.bytes.len() + written;
        offset = record.next_offset;
        if pending >= IO_BATCH {
            control.checkpoint(pending)?;
            pending = 0;
        }
    }
    control.checkpoint(pending)?;
    source.validate()
}

/// Search an indexed table. Only retained hits are bounded, the count is exact.
pub fn run_table_search<S: RecordSource>(
    source: Arc<S>,
    delta: DeltaSnapshot,
    query: SearchQuery,
    max_hits: usize,
    control: Arc<JobControl>,
    state: Arc<Mutex<SearchState>>,
) -> Result<()> {
    *state.lock().unwrap_or_else(|e| e.into_inner()) = SearchState::default();
    let mut status = JobProgress::default();
    let mut hits = Vec::with_capacity(max_hits.min(ROW_BATCH));
    let mut last_publish = Instant::now();
    let result = walk(
        &source,
        &delta,
        Some(query),
        &control,
        &mut status,
        |status, position, matched| {
            if matched.is_some() {
                if status.matches <= max_hits as u64 {
                    hits.push(position);
                } else {
                    status.truncated = true;
                }
            }
            if hits.len() >= ROW_BATCH || last_publish.elapsed() >= PUBLISH_INTERVAL {
                publish_search(&state, status, &mut hits, max_hits);
                last_publish = Instant::now();
            }
            Ok(0)
        },
    );
    finish(&mut status, &result);
    publish_search(&state, &status, &mut hits, max_hits);
    result
}

/// Export one SQL table to a new CSV. The header comes from the declaration
/// and is always written once, including for empty or fully filtered tables.
pub fn run_sql_export(
    table: Arc<SqlTable>,
    delta: DeltaSnapshot,
    query: Option<SearchQuery>,
    destination: PathBuf,
    control: Arc<JobControl>,
    progress: Arc<Mutex<JobProgress>>,
) -> Result<()> {
    let mut status = JobProgress::default();
    publish(&progress, &status);
    let result = (|| {
        check_control(&control)?;
        let mut temporary = export_file(&destination)?;
        let options = table.export_options();
        let mut last_publish = Instant::now();
        {
            let mut writer = BufWriter::with_capacity(IO_BATCH, temporary.as_file_mut());
            writer.write_all(&encode_record(table.columns(), &options)?)?;
            writer.write_all(b"\n")?;
            walk(
                &table,
                &delta,
                query,
                &control,
                &mut status,
                |status, _, fields| {
                    let mut written = 0;
                    if let Some(fields) = fields {
                        let bytes = encode_record(fields, &options)?;
                        writer.write_all(&bytes)?;
                        writer.write_all(b"\n")?;
                        written = bytes.len() + 1;
                    }
                    if last_publish.elapsed() >= PUBLISH_INTERVAL {
                        publish(&progress, status);
                        last_publish = Instant::now();
                    }
                    Ok(written)
                },
            )?;
            writer.flush()?;
        }
        commit_export(temporary, &destination, &control)
    })();
    finish(&mut status, &result);
    publish(&progress, &status);
    result
}
