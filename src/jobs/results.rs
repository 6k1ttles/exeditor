//! Ordered publication is the only point where the immutable job snapshot
//! meets newer edits. The bitmap and its counts always describe the same prefix.

use super::{JobProgress, SearchHit, SearchOrigin};
use crate::bitmap::MatchBitmap;
use crate::budget::{Budget, Reservation, MIB};
use anyhow::{ensure, Result};
use std::collections::BTreeMap;

// At most 16 MiB for clients that still request the offset preview. The grid
// selects rows from the bitmap directly and asks for no preview.
const MAX_PREVIEW: usize = 1024 * 1024;
const MAX_PENDING_EDITS: usize = 65_536;

/// One result generation per table and query. Share via `Arc<Mutex<_>>`.
/// `progress.truncated` describes only `hits`, never the bitmap.
#[derive(Default)]
pub struct SearchState {
    pub progress: JobProgress,
    pub hits: Vec<SearchHit>,
    pub bitmap: MatchBitmap,
    pub origin: SearchOrigin,
    pub total_groups: u32,
    pub pruned_groups: u32,
    pub trigrams_used: u8,
    _memory: Option<Reservation>,
    preview: usize,
    pending: BTreeMap<u64, bool>,
}

impl SearchState {
    /// Keep the bitmap, preview and live-edit directory charged for as long
    /// as the presentation layer retains this generation.
    pub(super) fn admit(&mut self, budget: &Budget) -> Result<()> {
        self._memory = Some(budget.reserve(
            crate::bitmap::BITMAP_BUDGET + 8 * MIB + self.preview * size_of::<SearchHit>(),
        )?);
        Ok(())
    }

    pub(super) fn remaining(&self) -> usize {
        self.preview - self.hits.len()
    }

    pub(super) fn begin(&mut self, max_hits: usize) {
        // A newly queued generation may already have edits made while the
        // preceding job was shutting down. Never discard these on startup.
        if self.progress.done || self.bitmap.rows() != 0 {
            *self = Self::default();
        }
        self.preview = max_hits.min(MAX_PREVIEW);
    }

    /// Update a bitmap-only search after evaluating the entire edited row.
    /// A later decision for the same ordinal supersedes all earlier decisions,
    /// including when undo removes the final entry from the edit snapshot.
    pub fn revise(&mut self, row: u64, matched: bool) -> Result<()> {
        ensure!(
            self.preview == 0,
            "Для правок нужен поиск без списка смещений"
        );
        if row < self.bitmap.rows() {
            self.bitmap.set(row, matched)?;
            self.update_counts();
        } else if !self.progress.done {
            ensure!(
                self.pending.len() < MAX_PENDING_EDITS || self.pending.contains_key(&row),
                "Слишком много правок впереди поиска"
            );
            self.pending.insert(row, matched);
        } else {
            // A cancelled or failed scan only owns its published prefix.
            ensure!(self.progress.error.is_some(), "Строка вне таблицы");
        }
        Ok(())
    }

    /// Publish flags in table order, with navigation already available. No
    /// decoding, I/O or regex evaluation may occur under the result lock.
    pub(super) fn append(
        &mut self,
        first: u64,
        flags: &mut [u8],
        bytes: u64,
        offset: impl Fn(usize) -> u64,
    ) -> Result<()> {
        ensure!(first == self.bitmap.rows(), "Нарушен порядок строк поиска");
        let end = first + flags.len() as u64;
        while let Some((&row, &matched)) = self.pending.first_key_value() {
            if row >= end {
                break;
            }
            flags[(row - first) as usize] = u8::from(matched);
            self.pending.pop_first();
        }
        self.bitmap.extend(flags)?;
        if self.hits.len() < self.preview {
            let needed = self.bitmap.count().min(self.preview as u64) as usize;
            if needed > self.hits.capacity() {
                let capacity = needed.max(self.hits.capacity() * 2).min(self.preview);
                self.hits.reserve_exact(capacity - self.hits.len());
            }
            for i in memchr::memchr_iter(1, flags).take(needed - self.hits.len()) {
                self.hits.push(SearchHit {
                    row: first + i as u64,
                    offset: offset(i),
                });
            }
        }
        self.progress.bytes = bytes;
        self.progress.rows = end;
        self.update_counts();
        Ok(())
    }

    fn update_counts(&mut self) {
        self.progress.matches = self.bitmap.count();
        self.progress.truncated = self.progress.matches > self.preview as u64;
    }

    pub(super) fn finish(&mut self, result: &Result<()>) {
        self.pending.clear();
        super::finish(&mut self.progress, result);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_budget_replaces_existing_rows_and_recovers_space_on_publication() {
        let mut state = SearchState::default();
        for row in 0..MAX_PENDING_EDITS as u64 {
            state.revise(row, true).unwrap();
        }
        let next = MAX_PENDING_EDITS as u64;
        assert!(state.revise(next, true).is_err());
        state.revise(0, false).unwrap();
        state.begin(0);
        state.append(0, &mut [1, 0], 4, |_| unreachable!()).unwrap();
        assert_eq!(state.bitmap.get(0), Some(false));
        assert_eq!(state.bitmap.get(1), Some(true));
        state.revise(next, true).unwrap();
        state.revise(1, false).unwrap();
        assert_eq!(state.progress.matches, 0);
        assert!(!state.progress.truncated);
        state.finish(&Err(anyhow::anyhow!("cancelled")));
        assert!(state.pending.is_empty());
        assert_eq!(state.bitmap.rows(), 2);
        assert!(state.progress.done);
        assert_eq!(state.progress.error.as_deref(), Some("cancelled"));
    }
}
