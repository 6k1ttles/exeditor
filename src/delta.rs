//! In-memory cell changes with a bounded Command-pattern undo/redo history.
//!
//! Budgets are conservative allocation estimates, not process RSS limits. They
//! include text, Arc allocation overhead, map entries, and history capacity.
//! Snapshots clone map entries and share string allocations; callers should keep
//! only the snapshots they need (the desktop app keeps one background job).

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use anyhow::{bail, Result};

pub type Cell = (u64, usize);
pub type DeltaSnapshot = BTreeMap<Cell, Arc<str>>;

// Deliberately exceed the normal per-entry costs on 64-bit BTreeMap and VecDeque.
// The estimates also charge a shared Arc to every owner instead of depending on
// allocator internals or reference counts to promise an exact resident size.
const MAP_ENTRY_BYTES: usize = 192;
const COMMAND_BYTES: usize = 192;
const ARC_BYTES: usize = 32;

fn text_bytes(len: usize) -> usize {
    len.saturating_add(15)
        .saturating_div(16)
        .saturating_mul(16)
        .saturating_add(ARC_BYTES)
}

fn entry_bytes(value: Option<&Arc<str>>) -> usize {
    value.map_or(0, |value| {
        MAP_ENTRY_BYTES.saturating_add(text_bytes(value.len()))
    })
}

#[derive(Debug)]
struct Command {
    cell: Cell,
    before: Option<Arc<str>>,
    after: Option<Arc<str>>,
    bytes: usize,
}

impl Command {
    fn new(cell: Cell, before: Option<Arc<str>>, after: Option<Arc<str>>) -> Self {
        let bytes = COMMAND_BYTES
            .saturating_add(before.as_ref().map_or(0, |s| text_bytes(s.len())))
            .saturating_add(after.as_ref().map_or(0, |s| text_bytes(s.len())));
        Self {
            cell,
            before,
            after,
            bytes,
        }
    }
}

/// Changes relative to the immutable source file.
///
/// `original` in [`Self::set`] must always be the source value, even when a cell
/// has already been edited. Setting that value removes the delta entry. A new
/// edit clears redo; a no-op or rejected edit leaves both histories unchanged.
#[derive(Debug)]
pub struct DeltaBuffer {
    cells: DeltaSnapshot,
    undo: VecDeque<Command>,
    redo: VecDeque<Command>,
    max_bytes: usize,
    max_history_bytes: usize,
    used_bytes: usize,
    used_history_bytes: usize,
    revision: u64,
    last_change: Option<Cell>,
}

impl DeltaBuffer {
    pub fn new(max_bytes: usize, history_bytes: usize) -> Self {
        Self {
            cells: BTreeMap::new(),
            undo: VecDeque::new(),
            redo: VecDeque::new(),
            max_bytes,
            max_history_bytes: history_bytes,
            used_bytes: 0,
            used_history_bytes: 0,
            revision: 0,
            last_change: None,
        }
    }

    /// Reassign the active table's share of a document-wide budget on switch.
    /// Existing edits and both history stacks must fit before limits change.
    pub fn set_limits(&mut self, max_bytes: usize, history_bytes: usize) -> Result<()> {
        if self.used_bytes > max_bytes || self.used_history_bytes > history_bytes {
            bail!("Недостаточно памяти для правок и истории таблицы");
        }
        self.max_bytes = max_bytes;
        self.max_history_bytes = history_bytes;
        Ok(())
    }

    pub fn set(&mut self, row: u64, col: usize, original: &str, value: String) -> Result<()> {
        let cell = (row, col);
        let next = (value != original).then_some(value.as_str());
        let current = self.cells.get(&cell);
        if current.map(AsRef::as_ref) == next {
            return Ok(());
        }

        // Validate before allocating an Arc or mutating any history. Replacing
        // an existing value needs only the final-state budget, not twice its size.
        let retained = self.used_bytes - entry_bytes(current);
        let required = next.map_or(0, |s| MAP_ENTRY_BYTES.saturating_add(text_bytes(s.len())));
        let new_used = match retained.checked_add(required) {
            Some(bytes) if bytes <= self.max_bytes => bytes,
            _ => bail!(
                "Лимит памяти правок исчерпан ({} байт). Экспортируйте изменения в новый файл.",
                self.max_bytes
            ),
        };

        let before = current.cloned();
        let after: Option<Arc<str>> = next.map(Arc::from);
        let command = Command::new(cell, before, after.clone());
        self.replace(cell, after);
        self.used_bytes = new_used;
        self.revision = self.revision.wrapping_add(1);

        for command in self.redo.drain(..) {
            self.used_history_bytes -= command.bytes;
        }
        // Do not retain spare storage after dropping a large redo branch.
        self.redo = VecDeque::new();

        if command.bytes > self.max_history_bytes {
            // An unrecordable command is a history boundary. Keeping earlier
            // commands would allow undo to skip this edit and corrupt ordering.
            self.undo = VecDeque::new();
            self.used_history_bytes = 0;
            return Ok(());
        }

        while self.used_history_bytes > self.max_history_bytes - command.bytes {
            if let Some(oldest) = self.undo.pop_front() {
                self.used_history_bytes -= oldest.bytes;
            } else {
                break;
            }
        }
        self.used_history_bytes += command.bytes;
        self.undo.push_back(command);
        self.trim_capacity();
        Ok(())
    }

    pub fn get(&self, row: u64, col: usize) -> Option<&str> {
        self.cells.get(&(row, col)).map(AsRef::as_ref)
    }

    pub fn undo(&mut self) -> bool {
        let Some(command) = self.undo.back() else {
            return false;
        };
        let Some(new_used) = self.checked_replacement(command.cell, command.before.as_ref()) else {
            return false;
        };
        let command = self.undo.pop_back().expect("command was checked above");
        self.replace(command.cell, command.before.clone());
        self.used_bytes = new_used;
        self.redo.push_back(command);
        self.revision = self.revision.wrapping_add(1);
        self.trim_capacity();
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(command) = self.redo.back() else {
            return false;
        };
        let Some(new_used) = self.checked_replacement(command.cell, command.after.as_ref()) else {
            return false;
        };
        let command = self.redo.pop_back().expect("command was checked above");
        self.replace(command.cell, command.after.clone());
        self.used_bytes = new_used;
        self.undo.push_back(command);
        self.revision = self.revision.wrapping_add(1);
        self.trim_capacity();
        true
    }

    pub fn snapshot(&self) -> DeltaSnapshot {
        self.cells.clone()
    }

    /// Snapshot just one logical record for cell validation without traversing
    /// or cloning the map for edits elsewhere in a large document.
    pub fn snapshot_row(&self, row: u64) -> DeltaSnapshot {
        self.cells
            .range((row, 0)..=(row, usize::MAX))
            .map(|(&cell, value)| (cell, Arc::clone(value)))
            .collect()
    }

    pub fn len(&self) -> usize {
        self.cells.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    /// Conservative live delta allocation estimate, excluding history/snapshots.
    pub fn memory_bytes(&self) -> usize {
        self.used_bytes
    }

    /// Conservative combined Undo and Redo allocation estimate.
    pub fn history_bytes(&self) -> usize {
        self.used_history_bytes
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Cell responsible for the current revision, including undo and redo.
    /// No-ops and rejected changes leave both revision and identity intact.
    pub fn last_change(&self) -> Option<Cell> {
        self.last_change
    }

    fn checked_replacement(&self, cell: Cell, value: Option<&Arc<str>>) -> Option<usize> {
        let retained = self.used_bytes - entry_bytes(self.cells.get(&cell));
        retained
            .checked_add(entry_bytes(value))
            .filter(|bytes| *bytes <= self.max_bytes)
    }

    fn replace(&mut self, cell: Cell, value: Option<Arc<str>>) {
        self.last_change = Some(cell);
        if let Some(value) = value {
            self.cells.insert(cell, value);
        } else {
            self.cells.remove(&cell);
        }
    }

    fn trim_capacity(&mut self) {
        // A long history moving between two deques must not leave two large
        // retained backing allocations. Shrink geometrically, not on every edit.
        for queue in [&mut self.undo, &mut self.redo] {
            if queue.is_empty() {
                *queue = VecDeque::new();
            } else if queue.capacity() > queue.len().saturating_mul(3) {
                queue.shrink_to_fit();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_snapshot_isolates_the_requested_record_and_shares_immutable_values() {
        let mut delta = DeltaBuffer::new(16 * 1024, 16 * 1024);
        delta.set(4, 1, "", "first".into()).unwrap();
        delta.set(4, 99, "", "last".into()).unwrap();
        delta.set(5, 0, "", "other record".into()).unwrap();
        let row = delta.snapshot_row(4);
        assert_eq!(row.len(), 2);
        assert_eq!(row.get(&(4, 1)).map(AsRef::as_ref), Some("first"));
        assert_eq!(row.get(&(4, 99)).map(AsRef::as_ref), Some("last"));
        assert!(Arc::ptr_eq(
            row.get(&(4, 1)).unwrap(),
            delta.cells.get(&(4, 1)).unwrap()
        ));
        assert!(delta.snapshot_row(u64::MAX).is_empty());
        delta.set(4, 1, "", "changed".into()).unwrap();
        assert_eq!(row.get(&(4, 1)).map(AsRef::as_ref), Some("first"));
    }

    #[test]
    fn edit_revert_undo_redo_and_revision() {
        let mut delta = DeltaBuffer::new(4096, 8192);
        assert!(delta.is_empty());
        assert!(!delta.undo());
        assert!(!delta.redo());
        delta.set(7, 3, "source", "first".into()).unwrap();
        delta.set(7, 3, "source", "second".into()).unwrap();
        assert_eq!(delta.get(7, 3), Some("second"));
        delta.set(7, 3, "source", "source".into()).unwrap();
        assert!(delta.is_empty());
        assert_eq!(delta.memory_bytes(), 0);
        assert!(delta.undo());
        assert_eq!(delta.get(7, 3), Some("second"));
        assert!(delta.undo());
        assert_eq!(delta.get(7, 3), Some("first"));
        assert!(delta.undo());
        assert!(delta.is_empty());
        assert!(!delta.undo());
        for _ in 0..3 {
            assert!(delta.redo());
        }
        assert!(delta.is_empty());
        assert!(!delta.redo());
        assert_eq!(delta.revision(), 9);
    }

    #[test]
    fn failures_and_noops_are_atomic_and_preserve_redo() {
        let mut delta = DeltaBuffer::new(256, 8192);
        delta.set(0, 0, "", "a".into()).unwrap();
        assert!(delta.undo());
        let revision = delta.revision();
        let history = delta.history_bytes();
        assert!(delta.set(0, 1, "", "x".repeat(1000)).is_err());
        delta.set(0, 0, "", "".into()).unwrap();
        assert_eq!(delta.revision(), revision);
        assert_eq!(delta.history_bytes(), history);
        assert!(delta.can_redo());
        assert!(delta.redo());
        assert_eq!(delta.get(0, 0), Some("a"));
        assert!(delta.set(1, 0, "", "b".into()).is_err());
        assert_eq!(delta.len(), 1);
        delta.set(0, 0, "", "b".into()).unwrap();
        assert_eq!(delta.get(0, 0), Some("b"));
    }

    #[test]
    fn new_branch_discards_redo_but_not_snapshot() {
        let mut delta = DeltaBuffer::new(8192, 8192);
        delta.set(1, 0, "", "old".into()).unwrap();
        let snapshot = delta.snapshot();
        assert!(Arc::ptr_eq(
            snapshot.get(&(1, 0)).unwrap(),
            delta.cells.get(&(1, 0)).unwrap()
        ));
        delta.set(1, 0, "", "new".into()).unwrap();
        assert!(delta.undo());
        delta.set(2, 0, "", "branch".into()).unwrap();
        assert!(!delta.can_redo());
        assert_eq!(snapshot.get(&(1, 0)).map(AsRef::as_ref), Some("old"));
        assert_eq!(snapshot.len(), 1);
        assert_eq!(delta.len(), 2);
    }

    #[test]
    fn oldest_commands_evict_without_losing_current_changes() {
        let mut delta = DeltaBuffer::new(8192, 500);
        for row in 0..100 {
            delta.set(row % 10, 0, "", format!("{row}")).unwrap();
            assert!(delta.history_bytes() <= 500);
        }
        assert_eq!(delta.len(), 10);
        assert!(delta.undo());
        assert_eq!(delta.get(9, 0), Some("89"));
        // Replacement commands cost 192 + 2*48 = 288, so only one fits.
        assert!(!delta.undo());
        assert!(delta.redo());
        assert_eq!(delta.get(9, 0), Some("99"));
    }

    #[test]
    fn unrecordable_edit_is_a_history_boundary() {
        let mut delta = DeltaBuffer::new(8192, 300);
        delta.set(0, 0, "", "a".into()).unwrap();
        assert!(delta.can_undo());
        delta.set(0, 0, "", "b".repeat(512)).unwrap();
        assert!(!delta.can_undo());
        assert!(!delta.can_redo());
        assert_eq!(delta.history_bytes(), 0);
        assert_eq!(delta.get(0, 0), Some("b".repeat(512).as_str()));
        let mut no_history = DeltaBuffer::new(4096, 0);
        no_history.set(0, 0, "", "x".into()).unwrap();
        assert!(!no_history.undo());
    }

    #[test]
    fn empty_unicode_and_maximum_row_id_are_exact() {
        let mut delta = DeltaBuffer::new(4096, 8192);
        delta
            .set(u64::MAX, usize::MAX, "не пусто", String::new())
            .unwrap();
        assert_eq!(delta.get(u64::MAX, usize::MAX), Some(""));
        assert!(!delta.is_empty());
        delta
            .set(0, 0, "", "таблица 🦀\n\"значение\"".into())
            .unwrap();
        let before = delta.snapshot();
        assert!(delta.undo());
        assert!(delta.redo());
        assert_eq!(delta.snapshot(), before);
    }

    #[test]
    fn randomized_commands_match_reference_history_and_budgets() {
        // Deterministic generator avoids a property-test dependency. History is
        // ample here so we can compare every successful transition to a model.
        let mut delta = DeltaBuffer::new(4096, 2 * 1024 * 1024);
        let mut model = BTreeMap::<Cell, Arc<str>>::new();
        let mut undo = Vec::new();
        let mut redo = Vec::new();
        let mut seed = 0x0123_4567_89ab_cdefu64;
        for _ in 0..5000 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            match seed % 5 {
                0 => {
                    let expected = undo.pop();
                    assert_eq!(delta.undo(), expected.is_some());
                    if let Some(previous) = expected {
                        redo.push(model);
                        model = previous;
                    }
                }
                1 => {
                    let expected = redo.pop();
                    assert_eq!(delta.redo(), expected.is_some());
                    if let Some(next) = expected {
                        undo.push(model);
                        model = next;
                    }
                }
                _ => {
                    let cell = ((seed >> 8) % 16, ((seed >> 16) % 3) as usize);
                    let value = if (seed >> 24).is_multiple_of(4) {
                        String::new()
                    } else {
                        format!("{}", seed >> 32)
                    };
                    let mut next = model.clone();
                    if value.is_empty() {
                        next.remove(&cell);
                    } else {
                        next.insert(cell, Arc::from(value.as_str()));
                    }
                    if delta.set(cell.0, cell.1, "", value).is_ok() && next != model {
                        undo.push(model);
                        redo.clear();
                        model = next;
                    }
                }
            }
            assert_eq!(delta.snapshot(), model);
            assert!(delta.memory_bytes() <= 4096);
            assert!(delta.history_bytes() <= 2 * 1024 * 1024);
            assert_eq!(delta.can_undo(), !undo.is_empty());
            assert_eq!(delta.can_redo(), !redo.is_empty());
        }
    }
}
