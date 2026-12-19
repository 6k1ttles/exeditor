//! Foreground reads for grid pages and isolated membership changes.

use super::{preview, Page, PageRequest, PageRow, SharedIndex, Table, COLUMNS, PAGE_ROWS};
use anyhow::{bail, ensure, Context, Result};
use exeditor::records::{RecordCursor, RecordSource};
use std::sync::atomic::{AtomicBool, Ordering};

/// Resolve an original ordinal without decoding intervening cells. Continue
/// from the previous visible row when it is closer than the sparse anchor.
/// SQL navigation already supplies the exact tuple position.
pub(super) fn locate(
    reader: &mut impl RecordCursor,
    index: &SharedIndex,
    previous: (u64, u64),
    target: u64,
    cancelled: &AtomicBool,
) -> Result<u64> {
    if previous.0 == target {
        return Ok(previous.1);
    }
    let (mut row, mut offset) = {
        let map = index.read().unwrap_or_else(|p| p.into_inner());
        ensure!(target < map.rows(), "Строка вне построенной карты");
        map.anchor(target)
    };
    if previous.0 > row && previous.0 < target {
        (row, offset) = previous;
    }
    while row < target {
        ensure!(!cancelled.load(Ordering::Relaxed), "Загрузка отменена");
        offset = reader
            .read_at(offset)?
            .context("Строка отсутствует в источнике")?
            .next_offset;
        row += 1;
    }
    Ok(offset)
}

/// Sorted navigation keeps original RowIds and locators for the editor.
/// The view chooses HDD pages or a batch grouped by physical position.
pub(super) fn read_sorted(
    request: PageRequest<Table, u64>,
    view: &exeditor::sort::View,
    filtered: bool,
    cancelled: &AtomicBool,
) -> Result<Page> {
    let mut rows = Vec::with_capacity(PAGE_ROWS);
    let start = request.start.min(view.len());
    let end = (start + PAGE_ROWS as u64).min(view.len());
    view.visit(
        &request.source,
        &request.index,
        start..end,
        |_| {
            ensure!(!cancelled.load(Ordering::Relaxed), "Загрузка отменена");
            Ok(())
        },
        |row, record| {
            let fields = request.source.decode(record)?;
            let (cells, truncated) = fields
                .iter()
                .skip(request.column)
                .take(COLUMNS)
                .map(|s| preview(s))
                .unzip();
            rows.push(PageRow {
                number: row,
                offset: record.offset,
                cells,
                truncated,
                column_count: fields.len(),
            });
            Ok(())
        },
    )?;
    Ok(Page {
        start: request.start,
        column: request.column,
        filtered,
        rows,
        eof: end == view.len(),
    })
}

/// Load a page with known positions, including the first unfiltered preview.
pub(super) fn read_page<S: RecordSource>(
    request: PageRequest<S>,
    cancelled: &AtomicBool,
) -> Result<Page> {
    read_rows(request, cancelled, |hit| (hit.row, Some(hit.offset)))
}

/// Resolve only visible bitmap ordinals. The grid retains no per-hit offsets.
pub(super) fn read_bitmap_page(
    request: PageRequest<Table, u64>,
    cancelled: &AtomicBool,
) -> Result<Page> {
    read_rows(request, cancelled, |&row| (row, None))
}

fn read_rows<S: RecordSource, H>(
    request: PageRequest<S, H>,
    cancelled: &AtomicBool,
    target: impl Fn(&H) -> (u64, Option<u64>),
) -> Result<Page> {
    request.source.validate()?;
    let mut reader = exeditor::cache::cursor(&request.source, request.column != 0, || {
        if cancelled.load(Ordering::Relaxed) {
            bail!("Загрузка отменена");
        }
        Ok(())
    })?;
    let mut rows = Vec::with_capacity(PAGE_ROWS);
    let filtered = request.hits.is_some();
    let mut eof = false;
    let first = request.start.saturating_add(u64::from(request.header));
    let (mut row, mut offset) = if filtered {
        (0, 0)
    } else {
        request
            .index
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .anchor(first)
    };
    if request.hits.is_none() {
        while row < first {
            if cancelled.load(Ordering::Relaxed) {
                bail!("Загрузка отменена");
            }
            let Some(record) = reader.read_at(offset)? else {
                eof = true;
                break;
            };
            request
                .index
                .write()
                .unwrap_or_else(|p| p.into_inner())
                .observe(row, offset, record.next_offset);
            offset = record.next_offset;
            row += 1;
        }
    }
    for i in 0..PAGE_ROWS {
        if cancelled.load(Ordering::Relaxed) {
            bail!("Загрузка отменена");
        }
        if eof {
            break;
        }
        if let Some(hits) = &request.hits {
            let Some(hit) = hits.get(i) else {
                break;
            };
            let (ordinal, known) = target(hit);
            offset = match known {
                Some(position) => position,
                None => locate(
                    &mut reader,
                    &request.index,
                    (row, offset),
                    ordinal,
                    cancelled,
                )?,
            };
            row = ordinal;
        }
        let Some(record) = reader.read_at(offset)? else {
            if filtered {
                bail!("Строка выборки отсутствует в источнике");
            }
            eof = true;
            request
                .index
                .write()
                .unwrap_or_else(|p| p.into_inner())
                .finish();
            break;
        };
        let fields = request.source.decode(record)?;
        let column_count = fields.len();
        let (cells, truncated): (Vec<_>, Vec<_>) = fields
            .iter()
            .skip(request.column)
            .take(COLUMNS)
            .map(|s| preview(s))
            .unzip();
        rows.push(PageRow {
            number: row,
            offset,
            cells,
            truncated,
            column_count,
        });
        if !filtered {
            request
                .index
                .write()
                .unwrap_or_else(|p| p.into_inner())
                .observe(row, offset, record.next_offset);
        }
        offset = record.next_offset;
        row += 1;
        if offset == request.source.end_offset() {
            eof = true;
            if !filtered {
                request
                    .index
                    .write()
                    .unwrap_or_else(|p| p.into_inner())
                    .finish();
            }
        }
    }
    Ok(Page {
        start: request.start,
        column: request.column,
        filtered,
        rows,
        eof,
    })
}
