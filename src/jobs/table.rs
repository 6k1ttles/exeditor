//! Jobs for indexed tables. Search and filtered export share original row
//! identities and the same decoded predicate after applying the edit snapshot.

use super::{
    check_control, commit_export, export_file, finish, publish, JobControl, JobProgress, SearchHit,
    SearchQuery, SearchState, IO_BATCH, PUBLISH_INTERVAL, ROW_BATCH,
};
use crate::budget::MIB;
use crate::cache::Draft;
use crate::csv::encode_record;
use crate::delta::DeltaSnapshot;
use crate::filter::CompiledFilter;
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
    matcher: Option<&CompiledFilter>,
    mut draft: Option<&mut Draft>,
    control: &JobControl,
    status: &mut JobProgress,
    mut visit: impl FnMut(&mut JobProgress, SearchHit, Option<&[String]>) -> Result<usize>,
) -> Result<()> {
    check_control(control)?;
    source.validate()?;
    let _memory = source
        .cache_origin()
        .map(|(file, _)| file.policy().budget.reserve(128 * MIB))
        .transpose()?;
    let mut reader = crate::cache::cursor(source, true, || check_control(control))?;
    reader.set_sequential(true);
    let mut offset = 0;
    let mut pending = 0usize;
    loop {
        check_control(control)?;
        let Some(record) = reader.read_at(offset)? else {
            break;
        };
        let row = status.rows;
        let mut fields = source
            .decode(record)
            .with_context(|| format!("Строка {}", row + 1))?;
        let original = match matcher {
            Some(m) => m.matches_record(source.as_ref(), record, &fields, false)?,
            None => true,
        };
        if let Some(mask) = &mut draft {
            mask.push(
                source.group_weight(record),
                record.bytes.len(),
                u8::from(original),
            );
        }
        let keep = if crate::records::apply_edits(&mut fields, row, delta)? {
            match matcher {
                Some(m) => m.matches_edited(source.as_ref(), &fields)?,
                None => true,
            }
        } else {
            original
        };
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

/// Search through a table-local cursor. Publish the same ordered bitmap
/// batches as the CSV coordinator, including rechecks made during the scan.
pub fn run_table_search<S: RecordSource>(
    source: Arc<S>,
    delta: DeltaSnapshot,
    query: impl Into<CompiledFilter>,
    max_hits: usize,
    control: Arc<JobControl>,
    state: Arc<Mutex<SearchState>>,
) -> Result<()> {
    state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .begin(max_hits);
    let matcher = query.into();
    let run = super::cached::QueryRun {
        table: &source,
        index: None,
        filter: &matcher,
        delta: &delta,
        control: &control,
        state: &state,
    };
    let outcome = (|| {
        if run.replay()? {
            return Ok(());
        }
        let mut draft = run.draft();
        let mut status = JobProgress::default();
        let mut flags = Vec::with_capacity(ROW_BATCH);
        let mut offsets = Vec::with_capacity(ROW_BATCH);
        let mut last_publish = Instant::now();
        let flush = |status: &JobProgress, flags: &mut Vec<u8>, offsets: &mut Vec<u64>| {
            let first = status.rows - flags.len() as u64;
            let result = state.lock().unwrap_or_else(|e| e.into_inner()).append(
                first,
                flags,
                status.bytes,
                |i| offsets[i],
            );
            flags.clear();
            offsets.clear();
            result
        };
        let mut result = walk(
            &source,
            &delta,
            Some(&matcher),
            draft.as_mut(),
            &control,
            &mut status,
            |status, position, matched| {
                flags.push(u8::from(matched.is_some()));
                if max_hits != 0 {
                    offsets.push(position.offset);
                }
                if flags.len() == ROW_BATCH || last_publish.elapsed() >= PUBLISH_INTERVAL {
                    flush(status, &mut flags, &mut offsets)?;
                    last_publish = Instant::now();
                }
                Ok(0)
            },
        );
        if !flags.is_empty() {
            result = result.and(flush(&status, &mut flags, &mut offsets));
        }
        result?;
        run.save(draft)
    })();
    state
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .finish(&outcome);
    outcome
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
    run_filtered_sql_export(
        table,
        delta,
        query.map(CompiledFilter::from),
        destination,
        control,
        progress,
    )
}

/// Stream all qualifying tuples, preserving the declaration header even
/// when no data row matches the compiled predicate.
pub fn run_filtered_sql_export(
    table: Arc<SqlTable>,
    delta: DeltaSnapshot,
    query: Option<CompiledFilter>,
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
                query.as_ref(),
                None,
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
