//! Single-column constant, RLE and dictionary groups can be distributed
//! into stable posting lists. Only distinct normalized values are ordered.
//! Each posting list is appended and replayed once, in source RowId order.

use super::order::{Output, CHUNK};
use super::runs::Spool;
use super::{pages, Work};
use crate::cache::Pack;
use crate::records::{RecordCursor, RecordSource};
use anyhow::{ensure, Context, Result};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

const BUCKETS: usize = 96;

/// Delta-coded postings usually cost a single byte per row. Keep the
/// final chunk in memory and spill only full chunks. Page requests send
/// native frames to the same checked sequential spool instead.
#[derive(Default)]
struct Bucket {
    file: Option<Spool>,
    ids: Vec<u8>,
    last: u64,
}

impl Bucket {
    fn stream(&mut self, work: &Work<'_>) -> Result<&mut Spool> {
        if self.file.is_none() {
            self.file = Some(Spool::new(work.dir)?);
        }
        self.file.as_mut().context("Нет файла корзины")
    }

    fn push(&mut self, row: u64, payload: &[u8], work: &Work<'_>) -> Result<()> {
        if work.pages {
            return self.stream(work)?.push(&[], row, payload, work.tick);
        }
        let mut gap = row - self.last;
        self.last = row;
        while gap >= 128 {
            self.ids.push((gap as u8) | 128);
            gap >>= 7;
        }
        self.ids.push(gap as u8);
        if self.ids.len() >= CHUNK - 10 {
            let mut ids = std::mem::take(&mut self.ids);
            self.stream(work)?.push(&[], 0, &ids, work.tick)?;
            ids.clear();
            self.ids = ids;
        }
        Ok(())
    }

    fn drain(self, work: &Work<'_>, mut emit: impl FnMut(u64, &[u8]) -> Result<()>) -> Result<()> {
        let mut current = 0u64;
        let mut read = |row, bytes: &[u8]| {
            if work.pages {
                return emit(row, bytes);
            }
            let mut shift = 0;
            for &byte in bytes {
                ensure!(shift <= 63, "Длина кода RowId");
                current = current
                    .checked_add(u64::from(byte & 127) << shift)
                    .context("Переполнение RowId")?;
                if byte < 128 {
                    emit(current, &[])?;
                    shift = 0;
                } else {
                    shift += 7;
                }
            }
            ensure!(shift == 0, "Оборванный код RowId");
            Ok(())
        };
        if let Some(stream) = self.file {
            stream.finish(work.tick)?.replay(work.tick, &mut read)?;
        }
        if !self.ids.is_empty() {
            read(0, &self.ids)?;
        }
        Ok(())
    }
}

pub(super) fn distribute<S: RecordSource>(table: &Arc<S>, work: &Work<'_>) -> Result<Output> {
    let target = work.target;
    let key = target.spec.keys[0];
    let tick = work.tick;
    let mut pack = Pack::open(&target.layout, target.rows, table.end_offset(), tick)?;
    let mut directory = BTreeMap::new();
    let mut streams = Vec::new();
    let mut reader = table.cursor();
    reader.set_sequential(work.pages);
    let mut payload = Vec::new();
    let sql = table.declared_columns().is_some();
    pack.symbols(key.column, tick, |group, symbols| {
        let mut codes = HashMap::new();
        let mut offset = group.start;
        let mut pending = 0;
        for (i, symbol) in symbols.iter().enumerate() {
            let row = group.first + i as u64;
            let mut value = symbol.unwrap_or("");
            // 5A dictionaries contain displayed strings. Consult the native
            // SQL frame only for ambiguous "NULL" or for requested pages.
            if work.pages || (sql && value == "NULL") {
                let locator = if sql { row } else { offset };
                let record = reader.read_at(locator)?.context("Исчезла запись словаря")?;
                if sql && value == "NULL" && table.nulls(record)?.get(key.column) == Some(&true) {
                    value = "";
                }
                if work.pages {
                    pages::frame(record, &mut payload)?;
                }
                offset = record.next_offset;
                pending += record.bytes.len();
            }
            if pending >= CHUNK || i.is_multiple_of(8192) {
                tick(pending)?;
                pending = 0;
            }
            if row < target.skip {
                continue;
            }
            let slot = if let Some(&known) = codes.get(value) {
                known
            } else {
                ensure!(value.len() <= 16 * 1024, "Длинное значение словаря");
                let mut normalized = Vec::new();
                key.append(value, &mut normalized)?;
                let slot = match directory.get(&normalized) {
                    Some(&slot) => slot,
                    None => {
                        ensure!(streams.len() < BUCKETS, "Высокая кардинальность");
                        let slot = streams.len();
                        streams.push(Some(Bucket::default()));
                        directory.insert(normalized, slot);
                        slot
                    }
                };
                codes.insert(value, slot);
                slot
            };
            streams[slot]
                .as_mut()
                .context("Закрытая корзина")?
                .push(row, &payload, work)?;
        }
        tick(pending)?;
        work.report(group.first + group.count as u64, false);
        Ok(())
    })?;
    drop(pack);
    drop(reader);
    let mut output = Output::new(target, work.pages)?;
    let mut done = 0u64;
    for slot in directory.into_values() {
        let stream = streams[slot].take().context("Повторная корзина")?;
        stream.drain(work, |row, frame| {
            output.push(row, frame, tick)?;
            done += 1;
            if done.is_multiple_of(8192) {
                tick(0)?;
                work.report(done, true);
            }
            Ok(())
        })?;
    }
    Ok(output)
}
