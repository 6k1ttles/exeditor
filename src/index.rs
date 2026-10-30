//! A bounded sparse index of logical CSV record boundaries.

/// Keeps every `stride`th row. Once the configured entry budget fills, alternate
/// anchors are discarded and the stride doubles. No dense row-offset array or
/// on-disk sidecar grows with the size of the source.
#[derive(Debug)]
pub struct SparseIndex {
    anchors: Vec<(u64, u64)>,
    max_entries: usize,
    stride: u64,
    rows: u64,
    scanned_bytes: u64,
    complete: bool,
}

impl SparseIndex {
    pub fn new(max_entries: usize) -> Self {
        // At least two anchors allow useful compaction. Memory is allocated
        // lazily, never preallocated based on file length or row count.
        Self {
            anchors: Vec::new(),
            max_entries: max_entries.max(2),
            stride: 256,
            rows: 0,
            scanned_bytes: 0,
            complete: false,
        }
    }

    /// Extend the known contiguous prefix. Re-observing already indexed rows
    /// is harmless (a search may rescan the beginning). Gaps are deliberately
    /// ignored rather than pretending the intervening rows were indexed.
    pub fn observe(&mut self, row: u64, offset: u64, next_offset: u64) {
        if row != self.rows || next_offset <= offset {
            return;
        }
        if self.rows > 0 && offset != self.scanned_bytes {
            return;
        }
        if self.rows == 0 && offset != 0 {
            return;
        }
        if row.is_multiple_of(self.stride) {
            if self.anchors.len() >= self.max_entries {
                self.stride = self.stride.saturating_mul(2);
                let stride = self.stride;
                self.anchors.retain(|(r, _)| r % stride == 0);
            }
            if row.is_multiple_of(self.stride) {
                if self.anchors.len() == self.anchors.capacity() {
                    let additional = self
                        .anchors
                        .capacity()
                        .max(4)
                        .min(self.max_entries - self.anchors.capacity());
                    self.anchors.reserve_exact(additional);
                }
                self.anchors.push((row, offset));
            }
        }
        self.rows = row.saturating_add(1);
        self.scanned_bytes = next_offset;
    }

    pub fn finish(&mut self) {
        self.complete = true;
    }

    /// Return the nearest known row at or before `row`. Callers must only seek
    /// within `rows()` unless they intentionally continue scanning forward.
    pub fn anchor(&self, row: u64) -> (u64, u64) {
        let slot = self.anchors.partition_point(|(r, _)| *r <= row);
        slot.checked_sub(1)
            .map(|i| self.anchors[i])
            .unwrap_or((0, 0))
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

    pub fn memory_bytes(&self) -> usize {
        self.anchors.capacity() * std::mem::size_of::<(u64, u64)>()
    }

    pub fn stride(&self) -> u64 {
        self.stride
    }
}
