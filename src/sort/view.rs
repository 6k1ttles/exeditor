//! Rank/select over an immutable permutation. A projection maps base ranks
//! to accepted rows. Only changed ranks are removed and reinserted. Neither
//! navigation nor editing scans the entire order again.

use super::order::Reader;
use super::read::Resolver;
use super::{Order, Tick};
use crate::bitmap::{MatchBitmap, BITMAP_BUDGET};
use crate::budget::{Budget, Reservation, MIB};
use crate::delta::DeltaSnapshot;
use crate::index::SparseIndex;
use crate::jobs::{JobControl, SearchState};
use crate::records::RecordSource;
use anyhow::{ensure, Context, Result};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock};

struct Selection {
    bits: MatchBitmap,
    _memory: Reservation,
}

impl Selection {
    fn build(
        order: &Order,
        state: &Mutex<SearchState>,
        budget: &Budget,
        tick: Tick<'_>,
    ) -> Result<Self> {
        let memory = budget.reserve(BITMAP_BUDGET + MIB)?;
        let mut reader = order.reader(budget)?;
        let mut bits = MatchBitmap::default();
        let mut ids = Vec::with_capacity(16_384);
        let mut flags = Vec::with_capacity(16_384);
        while bits.rows() < order.len() {
            tick(0)?;
            ids.clear();
            flags.clear();
            let start = bits.rows();
            for rank in start..(start + 16_384).min(order.len()) {
                ids.push(reader.get(rank, tick)?);
            }
            {
                // No I/O under the search lock. The GUI checks the captured
                // revision before accepting the resulting projection.
                let state = state.lock().unwrap_or_else(|e| e.into_inner());
                ensure!(
                    state.progress.done
                        && state.progress.error.is_none()
                        && state.bitmap.rows() == order.rows,
                    "Неполный фильтр"
                );
                flags.extend(
                    ids.iter()
                        .map(|&id| u8::from(state.bitmap.get(id) == Some(true))),
                );
            }
            bits.extend(&flags)?;
        }
        Ok(Self {
            bits,
            _memory: memory,
        })
    }
}

/// A changed row is ordered in the gap before the first strictly greater
/// base key (including RowId). The stored old rank also locates its HDD frame.
struct Change {
    old: u64,
    gap: u64,
    key: Vec<u8>,
    visible: bool,
    _memory: Reservation,
}

#[derive(Clone, Copy)]
pub(super) struct Position {
    pub row: u64,
    pub base: u64,
}

/// Immutable, cheap-to-share view of the applied filter and edit revision.
pub struct View {
    pub(super) order: Arc<Order>,
    filter: Option<Arc<Selection>>,
    changes: BTreeMap<u64, Arc<Change>>,
    omitted: Vec<u64>,
    added: Vec<(u64, Position)>,
    _memory: Reservation,
}

impl View {
    pub fn order(&self) -> &Arc<Order> {
        &self.order
    }

    pub fn len(&self) -> u64 {
        self.rank(self.order.len()) - self.omitted.len() as u64 + self.added.len() as u64
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn rank(&self, before: u64) -> u64 {
        self.filter.as_ref().map_or(before, |s| s.bits.rank(before))
    }

    fn accepted(&self, base: u64) -> bool {
        self.filter
            .as_ref()
            .is_none_or(|s| s.bits.get(base) == Some(true))
    }

    /// Build a projection once per filter, then overlay the edited key rows.
    /// Search decisions are indexed by original RowId, including edited cells.
    pub fn project<S: RecordSource>(
        order: Arc<Order>,
        table: &Arc<S>,
        index: &RwLock<SparseIndex>,
        delta: &DeltaSnapshot,
        filter: Option<&Mutex<SearchState>>,
        control: &JobControl,
    ) -> Result<Arc<Self>> {
        let tick = |bytes| control.checkpoint(bytes);
        tick(0)?;
        order.validate(table.as_ref(), index)?;
        let budget = &table.cache_origin().context("Источник")?.0.policy().budget;
        let selection = filter
            .map(|state| Selection::build(&order, state, budget, &tick).map(Arc::new))
            .transpose()?;
        let mut view = Self {
            order,
            filter: selection,
            changes: BTreeMap::new(),
            omitted: Vec::new(),
            added: Vec::new(),
            _memory: budget.reserve(MIB)?,
        };
        if delta.is_empty() {
            return view.finish(budget, &tick);
        }
        let mut previous = None;
        let _scratch = budget.reserve(144 * MIB)?;
        let mut lookup = Lookup::new(&view.order, table, index, budget, &tick)?;
        for &(row, col) in delta.keys() {
            if previous == Some(row)
                || row < view.order.skip
                || !view.order.spec.keys.iter().any(|key| key.column == col)
            {
                continue;
            }
            previous = Some(row);
            let change = lookup.change(row, delta, None, None, view.filter.as_deref())?;
            if let Some(change) = change {
                view.changes.insert(row, Arc::new(change));
            }
        }
        drop(lookup);
        view.finish(budget, &tick)
    }

    /// Reconcile one key or filter membership change after edit, Undo or Redo.
    /// Supply the current decision of the applied filter for this RowId.
    pub fn revise<S: RecordSource>(
        self: &Arc<Self>,
        table: &Arc<S>,
        index: &RwLock<SparseIndex>,
        row: u64,
        delta: &DeltaSnapshot,
        matched: Option<bool>,
        control: &JobControl,
    ) -> Result<Arc<Self>> {
        let tick = |bytes| control.checkpoint(bytes);
        tick(0)?;
        self.order.validate(table.as_ref(), index)?;
        ensure!(
            self.filter.is_some() == matched.is_some(),
            "Изменился фильтр"
        );
        let key_touched = self
            .order
            .spec
            .keys
            .iter()
            .any(|key| delta.contains_key(&(row, key.column)));
        if row < self.order.skip
            || (matched.is_none() && !key_touched && !self.changes.contains_key(&row))
        {
            return Ok(self.clone());
        }
        let budget = &table.cache_origin().context("Источник")?.0.policy().budget;
        let _scratch = budget.reserve(144 * MIB)?;
        let mut lookup = Lookup::new(&self.order, table, index, budget, &tick)?;
        let change = lookup.change(
            row,
            delta,
            self.changes.get(&row).map(|p| p.old),
            matched,
            self.filter.as_deref(),
        )?;
        let mut view = Self {
            order: self.order.clone(),
            filter: self.filter.clone(),
            changes: self.changes.clone(),
            omitted: Vec::new(),
            added: Vec::new(),
            _memory: budget.reserve(MIB)?,
        };
        if let Some(change) = change {
            view.changes.insert(row, Arc::new(change));
        } else {
            view.changes.remove(&row);
        }
        view.finish(budget, &tick)
    }

    fn finish(mut self, budget: &Budget, tick: Tick<'_>) -> Result<Arc<Self>> {
        tick(0)?;
        self._memory = budget.reserve(MIB + self.changes.len() * 192)?;
        let mut inserts = Vec::with_capacity(self.changes.len());
        for (&row, change) in &self.changes {
            if self.accepted(change.old) {
                self.omitted.push(self.rank(change.old));
            }
            if change.visible {
                inserts.push((change.gap, change.key.as_slice(), row, change.old));
            }
        }
        self.omitted.sort_unstable();
        inserts.sort_unstable();
        for (gap, _, row, base) in inserts {
            let at = self.rank(gap);
            let removed = self.omitted.partition_point(|&ordinal| ordinal < at);
            let rank = at - removed as u64 + self.added.len() as u64;
            self.added.push((rank, Position { row, base }));
        }
        // Convert holes to positions in the compacted sequence. Several
        // consecutive removals can share the same position.
        for (i, ordinal) in self.omitted.iter_mut().enumerate() {
            *ordinal -= i as u64;
        }
        tick(0)?;
        Ok(Arc::new(self))
    }

    pub(super) fn position(
        &self,
        reader: &mut Reader<'_>,
        rank: u64,
        tick: Tick<'_>,
    ) -> Result<Position> {
        ensure!(rank < self.len(), "Позиция вне представления");
        let before = self.added.partition_point(|&(at, _)| at < rank);
        if let Some(&(at, position)) = self.added.get(before) {
            if at == rank {
                return Ok(position);
            }
        }
        let compact = rank - before as u64;
        let ordinal = compact + self.omitted.partition_point(|&hole| hole <= compact) as u64;
        let base = match &self.filter {
            Some(selection) => selection
                .bits
                .select(ordinal)
                .context("Позиция вне фильтра")?,
            None => ordinal,
        };
        Ok(Position {
            row: reader.get(base, tick)?,
            base,
        })
    }
}

struct Lookup<'a, S: RecordSource> {
    order: &'a Order,
    table: &'a S,
    reader: Reader<'a>,
    source: Resolver<'a, S::Cursor>,
    budget: &'a Budget,
    tick: Tick<'a>,
}

impl<'a, S: RecordSource> Lookup<'a, S> {
    fn new(
        order: &'a Order,
        table: &'a Arc<S>,
        index: &'a RwLock<SparseIndex>,
        budget: &'a Budget,
        tick: Tick<'a>,
    ) -> Result<Self> {
        Ok(Self {
            order,
            table,
            reader: order.reader(budget)?,
            source: Resolver::new(index, table.cursor()),
            budget,
            tick,
        })
    }

    fn lower_bound(&mut self, key: &[u8], row: u64) -> Result<u64> {
        let mut scratch = Vec::new();
        let (mut lo, mut hi) = (0, self.order.len());
        while lo < hi {
            (self.tick)(0)?;
            let mid = lo + (hi - lo) / 2;
            let id = self.reader.get(mid, self.tick)?;
            let record = self.source.read(id, self.tick)?;
            self.order
                .spec
                .encode(self.table, record, id, None, &mut scratch)?;
            if (scratch.as_slice(), id) < (key, row) {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Ok(lo)
    }

    fn change(
        &mut self,
        row: u64,
        delta: &DeltaSnapshot,
        known: Option<u64>,
        matched: Option<bool>,
        selection: Option<&Selection>,
    ) -> Result<Option<Change>> {
        let record = self.source.read(row, self.tick)?;
        let mut original = Vec::new();
        let mut key = Vec::new();
        self.order
            .spec
            .encode(self.table, record, row, None, &mut original)?;
        self.order
            .spec
            .encode(self.table, record, row, Some(delta), &mut key)?;
        let moved = key != original;
        if !moved && matched.is_none() {
            return Ok(None);
        }
        let old = match known {
            Some(pos) => pos,
            None => self.lower_bound(&original, row)?,
        };
        ensure!(
            self.reader.get(old, self.tick)? == row,
            "Не найдена исходная позиция правки"
        );
        let prior = selection.is_none_or(|s| s.bits.get(old) == Some(true));
        let visible = matched.unwrap_or(prior);
        if !moved && prior == visible {
            return Ok(None);
        }
        let gap = if moved {
            self.lower_bound(&key, row)?
        } else {
            old
        };
        let memory = self.budget.reserve(key.capacity() + 192)?;
        Ok(Some(Change {
            old,
            gap,
            key,
            visible,
            _memory: memory,
        }))
    }
}
