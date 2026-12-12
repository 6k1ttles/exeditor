//! Table-local records shared by page reads, search, editing and export.
//!
//! A table owns its navigation index and delta. The ordinal is stable across
//! filtering and sorting. A locator is meaningful only in the same source
//! generation and table. It may point past syntax separating two records.

use crate::delta::DeltaSnapshot;
use anyhow::{Context, Result};
use std::sync::Arc;

/// Identity within a table and the cursor needed to fetch that original row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RowPosition {
    /// Zero-based ordinal, including a header when it is a physical record.
    pub row: u64,
    /// Byte offset for CSV or table-local tuple ordinal for SQL.
    pub offset: u64,
}

/// Source-specific payload and continuation cursor. CSV exposes original
/// record bytes, SQL exposes a transient frame for one tuple. Only decode a
/// record through its originating table.
#[derive(Clone, Copy, Debug)]
pub struct Record<B = Vec<u8>> {
    /// Locator for this record in the original table.
    pub offset: u64,
    /// Locator to use for the next read, independent of the displayed order.
    pub next_offset: u64,
    /// Encoded payload, before text decoding and applying edits.
    pub bytes: B,
}

/// A transient view of a mapped window or a cursor's reusable buffer.
pub type RecordRef<'a> = Record<&'a [u8]>;

/// One independent reader per consumer. A view cannot outlive a seek or remap.
pub trait RecordCursor {
    /// Read at a known record boundary. Only end of table returns `None`.
    fn read_at(&mut self, offset: u64) -> Result<Option<RecordRef<'_>>>;
}

/// One logical table. Implementations resolve physical boundaries and provide
/// the codec. The view and edit layer only needs positions and decoded cells.
pub trait RecordSource: Send + Sync {
    /// Cursor with its own bounded read buffers.
    type Cursor: RecordCursor;

    /// Verify that the underlying source still belongs to this session.
    fn validate(&self) -> Result<()>;

    /// Continuation position immediately after the final record.
    fn end_offset(&self) -> u64;

    /// Open an independent cursor without scanning the table.
    fn cursor(self: &Arc<Self>) -> Self::Cursor;

    /// Decode original values, including format-specific escaping.
    fn decode(&self, record: RecordRef<'_>) -> Result<Vec<String>>;

    /// Validate the entire prospective row, including encoding and size limits.
    fn validate_fields(&self, fields: &[String]) -> Result<()>;

    /// Apply a snapshot by original ordinal. An edit never changes a locator.
    fn fields_with_edits(
        &self,
        row: u64,
        record: RecordRef<'_>,
        delta: &DeltaSnapshot,
    ) -> Result<Vec<String>> {
        let mut fields = self.decode(record)?;
        for (&(_, column), value) in delta.range((row, 0)..=(row, usize::MAX)) {
            let field = fields
                .get_mut(column)
                .with_context(|| format!("Нет столбца {} в строке {}", column + 1, row + 1))?;
            field.clear();
            field.push_str(value);
        }
        Ok(fields)
    }
}
