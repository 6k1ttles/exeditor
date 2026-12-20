//! Prefix-free comparison keys. A byte comparison is enough in memory,
//! across runs, during dictionary enumeration and for delta binary searches.

use crate::csv::MAX_FIELDS;
use crate::delta::DeltaSnapshot;
use crate::filter::decimal::sort_number;
use crate::records::{RecordRef, RecordSource};
use anyhow::{ensure, Result};
use std::borrow::Cow;

pub(super) const KEY_LIMIT: usize = 32 * crate::budget::MIB;
/// The limits apply to the entire lexicographic sort.
pub const MAX_KEYS: usize = 8;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Direction {
    #[default]
    Asc,
    Desc,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum Comparison {
    #[default]
    Text = 0,
    /// Exact decimals precede non-numeric text in ascending order.
    Number = 1,
    /// Character count (`chars().count()`), with RowId ascending tie-breaker.
    Length = 2,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Empty {
    First,
    #[default]
    Last,
}

/// One zero-based component. Empty string, missing field and SQL NULL tie.
/// Empty placement is independent of direction. RowId always breaks ties ASC.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SortKey {
    pub column: usize,
    pub direction: Direction,
    pub comparison: Comparison,
    pub ignore_case: bool,
    pub empty: Empty,
}

/// CSV row zero is excluded only when `header` is set. SQL headings are
/// metadata and never participate in the ordering.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SortSpec {
    pub keys: Vec<SortKey>,
    pub header: bool,
}

impl SortSpec {
    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            (1..=MAX_KEYS).contains(&self.keys.len()),
            "Нужно от 1 до {MAX_KEYS} ключей"
        );
        for (i, key) in self.keys.iter().enumerate() {
            ensure!(key.column < MAX_FIELDS, "Нет такого столбца");
            ensure!(
                !self.keys[..i].iter().any(|k| k.column == key.column),
                "Столбец сортировки указан дважды"
            );
        }
        Ok(())
    }

    pub(super) fn identity(&self, source: &[u8; 32], rows: u64) -> blake3::Hash {
        let mut h = blake3::Hasher::new();
        let (major, minor, patch) = char::UNICODE_VERSION;
        h.update(b"exeditor/stable-order-v1");
        h.update(source);
        h.update(&rows.to_le_bytes());
        h.update(&[major, minor, patch, self.header as u8]);
        for key in &self.keys {
            h.update(&(key.column as u32).to_le_bytes());
            h.update(&[
                key.direction as u8,
                key.comparison as u8,
                key.ignore_case as u8,
                key.empty as u8,
            ]);
        }
        h.finalize()
    }

    pub(super) fn encode(
        &self,
        table: &impl RecordSource,
        record: RecordRef<'_>,
        row: u64,
        delta: Option<&DeltaSnapshot>,
        out: &mut Vec<u8>,
    ) -> Result<()> {
        let fields = table.decode(record)?;
        let nulls = if table.declared_columns().is_some()
            && self
                .keys
                .iter()
                .any(|key| fields.get(key.column).is_some_and(|s| s == "NULL"))
        {
            table.nulls(record)?
        } else {
            Vec::new()
        };
        out.clear();
        for key in &self.keys {
            let value = match delta.and_then(|edits| edits.get(&(row, key.column))) {
                Some(edit) => edit.as_ref(),
                None if nulls.get(key.column) == Some(&true) => "",
                None => fields.get(key.column).map_or("", String::as_str),
            };
            key.append(value, out)?;
        }
        Ok(())
    }
}

impl SortKey {
    pub(super) fn append(&self, text: &str, out: &mut Vec<u8>) -> Result<()> {
        if text.is_empty() {
            out.push(if self.empty == Empty::First { 0 } else { 2 });
            return Ok(());
        }
        out.push(1);
        let start = out.len();
        if self.comparison == Comparison::Length {
            let len = text.chars().count() as u64;
            out.extend_from_slice(&len.to_be_bytes());
        } else if self.comparison != Comparison::Number || !sort_number(text, out) {
            let value = if self.ignore_case {
                Cow::Owned(text.to_lowercase())
            } else {
                Cow::Borrowed(text)
            };
            // 0,1,2 are the sign tags of a valid number. Byte zero
            // escapes as 0,255 so 0,0 sorts before all continuations.
            out.push(3);
            let zeros = memchr::memchr_iter(0, value.as_bytes()).count();
            ensure!(
                out.len() + value.len() + zeros + 2 <= KEY_LIMIT,
                "Ключ больше 32 МиБ"
            );
            if zeros == 0 {
                out.extend_from_slice(value.as_bytes());
            } else {
                for &byte in value.as_bytes() {
                    out.push(byte);
                    if byte == 0 {
                        out.push(255);
                    }
                }
            }
            out.extend_from_slice(&[0, 0]);
        }
        ensure!(out.len() <= KEY_LIMIT, "Ключ больше 32 МиБ");
        if self.direction == Direction::Desc {
            for b in &mut out[start..] {
                *b = !*b;
            }
        }
        Ok(())
    }
}
