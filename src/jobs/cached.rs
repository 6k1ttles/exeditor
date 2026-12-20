//! Search acceleration for both file adapters. The cache always answers for
//! the original table. Only the reducer sees the edit snapshot and live changes.

use super::{check_control, JobControl, SearchState};
use crate::budget::MIB;
use crate::cache::{Draft, Group, Layout, Mask, Pack, Rows, SearchIndex, TableId};
use crate::delta::DeltaSnapshot;
use crate::filter::CompiledFilter;
use crate::index::{NavigationStatus, SparseIndex};
use crate::records::{RecordCursor, RecordSource, RowPosition};
use anyhow::{ensure, Context, Result};
use std::sync::{Arc, Mutex, RwLock};

/// Actual read path of the current search, independent of the write policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SearchOrigin {
    #[default]
    Source,
    Columns,
    /// Exact verification against the native payloads of rows.pack.
    Rows,
    Mask,
    HotMask,
}

pub(super) struct QueryRun<'a, S: RecordSource> {
    pub table: &'a Arc<S>,
    pub index: Option<&'a RwLock<SparseIndex>>,
    pub filter: &'a CompiledFilter,
    pub delta: &'a DeltaSnapshot,
    pub control: &'a JobControl,
    pub state: &'a Mutex<SearchState>,
}

impl<S: RecordSource> QueryRun<'_, S> {
    fn persistent(&self) -> bool {
        match self.table.cache_origin() {
            Some((_, TableId::Csv)) => self.index.is_some_and(|index| {
                index.read().unwrap_or_else(|e| e.into_inner()).navigation()
                    != NavigationStatus::MemoryOnly
            }),
            Some((_, TableId::Sql(_))) => true,
            None => false,
        }
    }

    pub fn draft(&self) -> Option<Draft> {
        if !self.persistent() {
            return None;
        }
        let (source, _) = self.table.cache_origin()?;
        Draft::new(&source.policy().budget)
    }

    pub fn save(&self, draft: Option<Draft>) -> Result<()> {
        if let (Some(draft), Some(layout)) = (draft, Layout::new(self.table.as_ref())) {
            let rows = self
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .bitmap
                .rows();
            let _ = draft.save(&layout, self.filter, rows, self.control);
            check_control(self.control)?;
            layout.source.validate_generation()?;
        }
        Ok(())
    }

    /// Missing, over-budget or invalid caches fall through to a normal scan.
    /// No cached ordinals may become visible before navigation is complete.
    pub fn replay(&self) -> Result<bool> {
        check_control(self.control)?;
        let Some((source, _)) = self.table.cache_origin() else {
            return Ok(false);
        };
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.admit(&source.policy().budget)?;
        }
        if !self.persistent() {
            return Ok(false);
        }
        let Some(layout) = Layout::new(self.table.as_ref()) else {
            return Ok(false);
        };
        let rows = if let Some(index) = self.index {
            let index = index.read().unwrap_or_else(|e| e.into_inner());
            if !index.complete() || index.needs_index_job() {
                return Ok(false);
            }
            index.rows()
        } else {
            self.table.end_offset()
        };
        source.validate_generation()?;
        let scratch = if self.filter.needs_record() { 128 } else { 64 };
        let Ok(_cursor_memory) = source.policy().budget.reserve(scratch * MIB) else {
            return Ok(false);
        };
        let mut reader = self.table.cursor();
        let mut first = 0;
        if let Some(mask) = Mask::load(&layout, self.filter, rows, self.control) {
            let origin = if mask.hot {
                SearchOrigin::HotMask
            } else {
                SearchOrigin::Mask
            };
            self.state.lock().unwrap_or_else(|e| e.into_inner()).origin = origin;
            mask.replay(|flags, bytes| {
                self.append(&mut reader, first, flags, bytes)?;
                first += flags.len() as u64;
                Ok(())
            })?;
            mask.promote(&layout, self.filter, self.control);
        } else {
            let end = self.table.end_offset();
            let tick = |n| self.control.checkpoint(n);
            let columns = if self.filter.needs_record() {
                None
            } else {
                Pack::open(&layout, rows, end, tick).ok()
            };
            let packed = if columns.is_none() {
                Rows::open(&layout, self.table.as_ref(), Some(rows), tick).ok()
            } else {
                None
            };
            let mut index = SearchIndex::open(&layout, self.filter, rows, end, self.control)?;
            let origin = if columns.is_some() {
                SearchOrigin::Columns
            } else if packed.is_some() {
                SearchOrigin::Rows
            } else if index.can_skip_source_groups(self.filter, self.control)? {
                SearchOrigin::Source
            } else {
                check_control(self.control)?;
                return Ok(false);
            };
            let trigrams_used = index.inverted_count();
            {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.origin = origin;
                state.trigrams_used = trigrams_used;
            }
            let mut draft = self.draft();
            let mut emit = |group: Group, cached: Option<Vec<u8>>| {
                let mut flags = match cached {
                    Some(flags) => flags,
                    None => self.original_group(&mut reader, group)?,
                };
                if let Some(mask) = &mut draft {
                    mask.push_group(&flags, group.bytes);
                }
                self.append(&mut reader, group.first, &mut flags, group.bytes)?;
                first = group.first + group.count as u64;
                Ok(())
            };
            if let Some(mut pack) = columns {
                let stats = pack.scan(self.filter, self.control, &mut index, emit)?;
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.total_groups = stats.total_groups;
                state.pruned_groups = stats.pruned_groups;
                state.trigrams_used = stats.trigrams_used;
            } else {
                let mut packed = packed;
                let mut total_groups = 0u32;
                let mut pruned_groups = 0u32;
                let mut i = 0;
                loop {
                    let group = match &packed {
                        Some(pack) => pack.group(i),
                        None => index.group(i),
                    };
                    let Some(group) = group else { break };
                    let candidates = index.candidates(self.filter, group, self.control)?;
                    total_groups = total_groups.saturating_add(1);
                    let cached = if candidates == 0 {
                        pruned_groups = pruned_groups.saturating_add(1);
                        Some(vec![0; group.count])
                    } else if let Some(block) =
                        packed.as_mut().and_then(|pack| pack.read(i, tick).ok())
                    {
                        let mut flags = vec![0; group.count];
                        for (local, flag) in flags.iter_mut().enumerate() {
                            if local.is_multiple_of(1024) {
                                tick(0)?;
                            }
                            if candidates & crate::filter::band(local) != 0 {
                                *flag = u8::from(
                                    self.filter
                                        .matches_packed(self.table.as_ref(), block.record(local))?,
                                );
                            }
                        }
                        Some(flags)
                    } else {
                        check_control(self.control)?;
                        None
                    };
                    emit(group, cached)?;
                    i += 1;
                }
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                state.total_groups = total_groups;
                state.pruned_groups = pruned_groups;
            }
            self.save(draft)?;
        }
        ensure!(first == rows, "Неполный результат кеша");
        check_control(self.control)?;
        source.validate_generation()?;
        Ok(true)
    }

    fn original_group(&self, reader: &mut S::Cursor, group: Group) -> Result<Vec<u8>> {
        let mut flags = Vec::with_capacity(group.count);
        let mut offset = group.start;
        let mut bytes = 0;
        for _ in 0..group.count {
            check_control(self.control)?;
            let record = reader
                .read_at(offset)?
                .context("Неполная группа источника")?;
            let fields = self.table.decode(record)?;
            flags.push(u8::from(self.filter.matches_record(
                self.table.as_ref(),
                record,
                &fields,
                false,
            )?));
            offset = record.next_offset;
            bytes += record.bytes.len();
            if bytes >= super::IO_BATCH {
                self.control.checkpoint(bytes)?;
                bytes = 0;
            }
        }
        self.control.checkpoint(bytes)?;
        ensure!(offset == group.end, "Изменились границы группы");
        Ok(flags)
    }

    /// Read only touched rows and any explicitly requested legacy offsets.
    /// Recompute each touched row once, even after several edits in that row.
    fn append(
        &self,
        reader: &mut S::Cursor,
        first: u64,
        flags: &mut [u8],
        progress: u64,
    ) -> Result<()> {
        check_control(self.control)?;
        let end = first + flags.len() as u64;
        let mut next = RowPosition::default();
        let mut last = None;
        for (&(row, _), _) in self.delta.range((first, 0)..(end, 0)) {
            if last == Some(row) {
                continue;
            }
            last = Some(row);
            check_control(self.control)?;
            let offset = self.locate(reader, &mut next, row)?;
            let record = reader.read_at(offset)?.context("Нет изменённой строки")?;
            next = RowPosition {
                row: row + 1,
                offset: record.next_offset,
            };
            let fields = self.table.fields_with_edits(row, record, self.delta)?;
            flags[(row - first) as usize] =
                u8::from(self.filter.matches_edited(self.table.as_ref(), &fields)?);
        }
        let remaining = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remaining();
        let mut offsets = Vec::new();
        if self.index.is_some() && remaining != 0 {
            offsets.resize(flags.len(), 0);
            let mut next = RowPosition::default();
            for i in memchr::memchr_iter(1, flags).take(remaining) {
                offsets[i] = self.locate(reader, &mut next, first + i as u64)?;
            }
        }
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .append(first, flags, progress, |i| {
                if self.index.is_some() {
                    offsets[i]
                } else {
                    first + i as u64
                }
            })
    }

    fn locate(&self, reader: &mut S::Cursor, next: &mut RowPosition, row: u64) -> Result<u64> {
        let Some(index) = self.index else {
            return Ok(row);
        };
        let (base, offset) = index.read().unwrap_or_else(|e| e.into_inner()).anchor(row);
        if base > next.row {
            *next = RowPosition { row: base, offset };
        }
        while next.row < row {
            check_control(self.control)?;
            next.offset = reader
                .read_at(next.offset)?
                .context("Нет строки источника")?
                .next_offset;
            next.row += 1;
        }
        Ok(next.offset)
    }
}
