//! A bounded sparse index of logical CSV record boundaries.

use crate::records::RowPosition;
use crate::storage::Source;

mod navigation;

const INITIAL_STRIDE: u64 = 256;
const MAX_ANCHORS: usize = 8 * 1024 * 1024;

/// Origin and persistence of the current navigation map.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavigationStatus {
    /// The caller explicitly requested a transient index.
    MemoryOnly,
    /// A scan or content check must finish before the map is reusable.
    Pending,
    /// A file-system change token matched, so opening skipped the scan.
    NativeHit,
    /// The worker matched a whole-file digest without parsing every row.
    DigestHit,
    /// A complete scan published a new map.
    Saved,
    /// Writing failed. This session still has a complete in-memory index.
    Unavailable,
}

/// Entry i holds the start of logical row i * stride. The first entry is zero.
/// A full index compacts in place while preserving that invariant.
#[derive(Debug, Clone)]
pub struct SparseIndex {
    anchors: Vec<u64>,
    max_entries: usize,
    stride: u64,
    rows: u64,
    scanned_bytes: u64,
    complete: bool,
    navigation: NavigationStatus,
    ordinal: bool,
}

impl SparseIndex {
    /// An explicitly sized, in-memory index. Existing library users opt in to
    /// persistence through `open` instead.
    pub fn new(max_entries: usize) -> Self {
        // At least two anchors allow useful compaction. Memory is allocated
        // lazily, never preallocated based on file length or row count.
        Self {
            anchors: Vec::new(),
            max_entries: max_entries.max(2),
            stride: INITIAL_STRIDE,
            rows: 0,
            scanned_bytes: 0,
            complete: false,
            navigation: NavigationStatus::MemoryOnly,
            ordinal: false,
        }
    }

    /// A table that resolves logical ordinals through its own physical index
    /// already has random access. It needs no duplicate CSV offset array.
    pub(crate) fn ordinals(rows: u64) -> Self {
        Self {
            stride: 1,
            rows,
            scanned_bytes: rows,
            complete: true,
            ordinal: true,
            ..Self::new(2)
        }
    }

    /// Restore a complete native-version hit in the page worker. A volume
    /// without a change token defers content verification to the index worker.
    pub fn open(source: &Source) -> Self {
        if source.version.is_some() {
            if let Some((mut index, _)) = navigation::load(source) {
                if source.validate_generation().is_ok() {
                    index.navigation = NavigationStatus::NativeHit;
                    return index;
                }
            }
        }
        let mut index = Self::new(MAX_ANCHORS);
        index.navigation = NavigationStatus::Pending;
        index
    }

    /// Report how this session obtained the map or why it remains in memory.
    pub fn navigation(&self) -> NavigationStatus {
        self.navigation
    }

    /// A short preview can reach EOF while its map still needs to be saved.
    pub fn needs_index_job(&self) -> bool {
        !self.complete || self.navigation == NavigationStatus::Pending
    }

    /// Extend the known contiguous prefix. Re-observing already indexed rows
    /// is harmless (a search may rescan the beginning). Gaps are deliberately
    /// ignored rather than pretending the intervening rows were indexed.
    pub fn observe(&mut self, row: u64, offset: u64, next_offset: u64) {
        if row == self.rows && next_offset > offset {
            self.observe_batch(RowPosition { row, offset }, &[next_offset]);
        }
    }

    /// Append the validated end offsets of an ordered batch. Foreground reads
    /// and a restarted search can overlap the known prefix. Check the join,
    /// then visit only anchor rows, even for millions of short records.
    pub(crate) fn observe_batch(&mut self, first: RowPosition, ends: &[u64]) {
        let end_row = first.row + ends.len() as u64;
        if self.complete || self.rows < first.row || self.rows >= end_row {
            return;
        }
        let offset_at = |row: u64| {
            if row == first.row {
                first.offset
            } else {
                ends[(row - first.row - 1) as usize]
            }
        };
        if offset_at(self.rows) != self.scanned_bytes {
            return;
        }
        let mut row = self.rows.next_multiple_of(self.stride);
        while row < end_row {
            if self.anchors.len() == self.max_entries {
                self.stride = self.stride.saturating_mul(2);
                let keep = self.anchors.len().div_ceil(2);
                for i in 1..keep {
                    self.anchors[i] = self.anchors[2 * i];
                }
                self.anchors.truncate(keep);
                // Odd capacities can skip the candidate that triggered compaction.
                row = row.next_multiple_of(self.stride);
                if row >= end_row {
                    break;
                }
            }
            if self.anchors.len() == self.anchors.capacity() {
                let capacity = self.anchors.capacity();
                let additional = capacity.max(4).min(self.max_entries - capacity);
                self.anchors.reserve_exact(additional);
            }
            self.anchors.push(offset_at(row));
            row += self.stride;
        }
        self.rows = end_row;
        self.scanned_bytes = ends[ends.len() - 1];
    }

    pub fn finish(&mut self) {
        self.complete = true;
    }

    /// Return the nearest known row at or before `row`. Callers must only seek
    /// within `rows()` unless they intentionally continue scanning forward.
    pub fn anchor(&self, row: u64) -> (u64, u64) {
        if self.ordinal {
            let at = row.min(self.rows);
            return (at, at);
        }
        let slot = (row / self.stride).min(self.anchors.len().saturating_sub(1) as u64);
        (
            slot * self.stride,
            self.anchors.get(slot as usize).copied().unwrap_or(0),
        )
    }

    pub fn rows(&self) -> u64 {
        self.rows
    }

    pub fn scanned_bytes(&self) -> u64 {
        self.scanned_bytes
    }

    pub fn complete(&self) -> bool {
        self.complete
    }

    /// Allocated capacity of the offsets, excluding temporary I/O buffers.
    pub fn memory_bytes(&self) -> usize {
        self.anchors.capacity() * std::mem::size_of::<u64>()
    }

    pub fn stride(&self) -> u64 {
        self.stride
    }
}
