//! Table-local records shared by page reads, search, editing and export.
//!
//! A table owns its navigation index and delta. The ordinal is stable across
//! filtering and sorting. A locator is meaningful only in the same source
//! generation and table. It may point past syntax separating two records.

use crate::cache::TableId;
use crate::delta::DeltaSnapshot;
use crate::storage::{CsvDialect, CsvOptions, Encoding, Source};
use anyhow::{Context, Result};
use std::borrow::Cow;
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
    /// Hint that the consumer advances through this table in row order.
    fn set_sequential(&mut self, _enabled: bool) {}

    /// Read at a known record boundary. Only end of table returns `None`.
    fn read_at(&mut self, offset: u64) -> Result<Option<RecordRef<'_>>>;
}

/// One logical table. Implementations resolve physical boundaries and provide
/// the codec. The view and edit layer only needs positions and decoded cells.
pub trait RecordSource: Send + Sync {
    /// Cursor with its own bounded read buffers.
    type Cursor: RecordCursor;

    /// Persistent cache identity, available only for immutable file tables.
    /// Adapters without a stable identity retain the streaming path.
    fn cache_origin(&self) -> Option<(&Source, TableId)> {
        None
    }

    /// Weight used to close a group. Both mask and column writers must use
    /// the same boundaries, independently of edits and filter selection.
    fn group_weight(&self, record: RecordRef<'_>) -> usize {
        record.bytes.len()
    }

    /// Verify that the underlying source still belongs to this session.
    fn validate(&self) -> Result<()>;

    /// Continuation position immediately after the final record.
    fn end_offset(&self) -> u64;

    /// Open an independent cursor without scanning the table.
    fn cursor(self: &Arc<Self>) -> Self::Cursor;

    /// Decode original values, including format-specific escaping.
    fn decode(&self, record: RecordRef<'_>) -> Result<Vec<String>>;

    /// Distinguish SQL NULL and omitted fields from literal text "NULL".
    /// An empty mask means every present value is a string.
    fn nulls(&self, _record: RecordRef<'_>) -> Result<Vec<bool>> {
        Ok(Vec::new())
    }

    /// SQL headings are metadata. A CSV header, if present, is record zero.
    fn declared_columns(&self) -> Option<&[String]> {
        None
    }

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
        apply_edits(&mut fields, row, delta)?;
        Ok(fields)
    }
}

/// The unedited CSV payload keeps redundant quotes, delimiters and embedded
/// line endings. SQL frames are private storage, so expose the projected CSV.
pub(crate) fn record_text<'a>(
    table: &impl RecordSource,
    record: RecordRef<'a>,
    fields: &[String],
) -> Result<Cow<'a, str>> {
    match table.cache_origin() {
        Some((source, TableId::Csv)) => match source.options.encoding {
            Encoding::Utf8 => {
                let bytes = if record.offset == 0 {
                    record
                        .bytes
                        .strip_prefix(crate::csv::UTF8_BOM)
                        .unwrap_or(record.bytes)
                } else {
                    record.bytes
                };
                Ok(Cow::Borrowed(std::str::from_utf8(bytes)?))
            }
            encoding => Ok(Cow::Owned(crate::csv::decode_bytes(
                record.bytes,
                encoding,
            )?)),
        },
        _ => Ok(Cow::Owned(render(fields, b',')?)),
    }
}

/// Encode Unicode cells with exactly the quoting rules of a CSV export.
/// The decoded text of a Windows-1251 row may exceed its source byte limit.
pub(crate) fn render(fields: &[String], delimiter: u8) -> Result<String> {
    render_with_dialect(fields, delimiter, CsvDialect::Standard)
}

/// Encode Unicode cells using the specified CSV dialect.
pub(crate) fn render_with_dialect(
    fields: &[String],
    delimiter: u8,
    dialect: CsvDialect,
) -> Result<String> {
    let options = CsvOptions {
        delimiter,
        dialect,
        encoding: Encoding::Utf8,
        max_record_bytes: usize::MAX,
    };
    Ok(String::from_utf8(crate::csv::encode_record(
        fields, &options,
    )?)?)
}

/// Apply all changes in one pass and report whether the row was touched.
pub(crate) fn apply_edits(fields: &mut [String], row: u64, delta: &DeltaSnapshot) -> Result<bool> {
    let mut changed = false;
    for (&(_, column), value) in delta.range((row, 0)..=(row, usize::MAX)) {
        let field = fields
            .get_mut(column)
            .with_context(|| format!("Нет столбца {} в строке {}", column + 1, row + 1))?;
        field.clear();
        field.push_str(value);
        changed = true;
    }
    Ok(changed)
}
