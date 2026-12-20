//! Streaming export in immutable order plus the requested delta snapshot.
//! A partially displayed search does not limit the file. The exact filter
//! is evaluated against each prospective output row.

use super::{
    check_control, commit_export, export_file, finish, has_delta, publish, JobControl, JobProgress,
    IO_BATCH, MIB, PUBLISH_INTERVAL,
};
use crate::cache::TableId;
use crate::csv::{encode_record, UTF8_BOM};
use crate::delta::DeltaSnapshot;
use crate::filter::CompiledFilter;
use crate::index::SparseIndex;
use crate::records::{RecordCursor, RecordRef, RecordSource};
use crate::sort::{Order, View};
use crate::storage::{CsvDialect, CsvOptions, Encoding};
use anyhow::{bail, Context, Result};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

/// Immutable inputs captured together when the export destination is chosen.
pub struct SortedExport<S: RecordSource> {
    pub table: Arc<S>,
    pub index: Arc<RwLock<SparseIndex>>,
    pub order: Arc<Order>,
    pub delta: DeltaSnapshot,
    pub filter: Option<CompiledFilter>,
}

struct CsvWriter<'a, W> {
    output: W,
    options: &'a CsvOptions,
    sql: bool,
    at_start: bool,
    unterminated: bool,
}

impl<W: Write> CsvWriter<'_, W> {
    fn record<S: RecordSource>(
        &mut self,
        request: &SortedExport<S>,
        row: u64,
        record: RecordRef<'_>,
        header: bool,
    ) -> Result<usize> {
        let utf8 = self.options.encoding == Encoding::Utf8;
        let starts_bom = !self.sql && utf8 && record.bytes.starts_with(UTF8_BOM);
        let protect = self.at_start && row != 0 && starts_bom;
        let edited = has_delta(&request.delta, row);
        let filter = request.filter.as_ref().filter(|_| !header);
        let fields = if self.sql || edited || filter.is_some() {
            request
                .table
                .fields_with_edits(row, record, &request.delta)?
        } else {
            Vec::new()
        };
        if let Some(plan) = filter {
            if !plan.matches_record(request.table.as_ref(), record, &fields, edited)? {
                return Ok(0);
            }
        }
        let literal = !self.sql && self.options.dialect == CsvDialect::Literal;
        let encoded;
        let bytes = if self.sql || edited {
            encoded = encode_record(&fields, self.options)?;
            &encoded[..]
        } else if row == 0 && starts_bom {
            &record.bytes[UTF8_BOM.len()..]
        } else {
            record.bytes
        };
        // An original last row without a terminator may now be in the
        // middle. Insert a separator only when a following row is emitted.
        // A later literal U+FEFF that moves to byte zero needs a file
        // marker of its own. Preserve every byte of the original record.
        if (protect && !edited)
            || (literal
                && self.at_start
                && self.options.encoding == Encoding::Utf8
                && edited
                && bytes.starts_with(UTF8_BOM))
        {
            self.output.write_all(UTF8_BOM)?;
        }
        if self.unterminated {
            self.output.write_all(b"\n")?;
        }
        self.output.write_all(bytes)?;
        let ending = if self.sql {
            1
        } else {
            record
                .next_offset
                .checked_sub(record.offset)
                .and_then(|n| n.checked_sub(record.bytes.len() as u64))
                .context("Граница CSV")?
        };
        match ending {
            0 => {}
            1 => self.output.write_all(b"\n")?,
            2 => self.output.write_all(b"\r\n")?,
            _ => bail!("Некорректное окончание CSV"),
        }
        self.at_start = false;
        self.unterminated = ending == 0;
        Ok(bytes.len() + ending as usize)
    }
}

/// Write one new file atomically. CSV row zero stays first in header mode.
/// SQL declaration headings are always written exactly once.
pub fn run_sorted_export<S: RecordSource>(
    request: SortedExport<S>,
    destination: PathBuf,
    control: Arc<JobControl>,
    progress: Arc<Mutex<JobProgress>>,
) -> Result<()> {
    let mut status = JobProgress::default();
    publish(&progress, &status);
    let result = (|| {
        check_control(&control)?;
        let table = &request.table;
        let (source, id) = table.cache_origin().context("Нет исходной таблицы")?;
        let sql = matches!(id, TableId::Sql(_));
        let view = View::project(
            request.order.clone(),
            table,
            &request.index,
            &request.delta,
            None,
            &control,
        )?;
        let _memory = source.policy().budget.reserve(128 * MIB)?;
        let mut options = source.options.clone();
        if sql {
            options.delimiter = b',';
            options.dialect = CsvDialect::Standard;
        }
        let mut temporary = export_file(&destination)?;
        {
            let mut writer = CsvWriter {
                output: BufWriter::with_capacity(IO_BATCH, temporary.as_file_mut()),
                options: &options,
                sql,
                at_start: true,
                unterminated: false,
            };
            if sql {
                let names = table.declared_columns().context("Нет заголовка SQL")?;
                writer.output.write_all(&encode_record(names, &options)?)?;
                writer.output.write_all(b"\n")?;
                writer.at_start = false;
            } else if let Some(record) = table.cursor().read_at(0)? {
                if options.encoding == Encoding::Utf8 && record.bytes.starts_with(UTF8_BOM) {
                    writer.output.write_all(UTF8_BOM)?;
                    writer.at_start = false;
                }
                if request.order.spec().header {
                    writer.record(&request, 0, record, true)?;
                    status.rows = 1;
                    status.bytes = record.next_offset;
                }
            }
            let mut pending = 0;
            let mut last = Instant::now();
            view.visit(
                table,
                &request.index,
                0..view.len(),
                |n| control.checkpoint(n),
                |row, record| {
                    check_control(&control)?;
                    let written = writer.record(&request, row, record, false)?;
                    status.rows += 1;
                    status.matches += u64::from(written != 0);
                    let read = if sql {
                        record.bytes.len() as u64
                    } else {
                        record.next_offset - record.offset
                    };
                    status.bytes += read;
                    pending += written + read as usize;
                    if pending >= IO_BATCH {
                        control.checkpoint(pending)?;
                        pending = 0;
                    }
                    if last.elapsed() >= PUBLISH_INTERVAL {
                        publish(&progress, &status);
                        last = Instant::now();
                    }
                    Ok(())
                },
            )?;
            control.checkpoint(pending)?;
            writer.output.flush()?;
        }
        source.validate_generation()?;
        commit_export(temporary, &destination, &control)
    })();
    finish(&mut status, &result);
    publish(&progress, &status);
    result
}
