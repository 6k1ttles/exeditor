//! An immutable, table-independent disjunction of conjunctions. Conditions
//! operate on decoded cells or, explicitly, one complete logical CSV record.
//! Compile once for the scan, subsequent single-row edits and filtered export.

pub(crate) mod decimal;
mod literals;
mod projection;

use crate::cache::TableId;
pub(crate) use literals::{grams, Hint};

pub(crate) use projection::Projection;

use self::decimal::Decimal;
use crate::csv::{MAX_FIELDS, UTF8_BOM};
use crate::records::{RecordRef, RecordSource};
use crate::storage::{CsvDialect, Encoding, Source};
use anyhow::{ensure, Context, Result};
use regex::{Regex, RegexBuilder};
use std::sync::Arc;

/// Stable sub-group unit shared by postings and exact evaluators.
pub(crate) fn band(local: usize) -> u64 {
    1u64 << (local / 1024)
}

/// Limit expression size even when most branches short-circuit.
pub const MAX_CONDITIONS: usize = 32;
/// UTF-8 bytes per operand, including a regex pattern.
pub const MAX_VALUE_BYTES: usize = 8192;
const MAX_REGEXES: usize = 8;

/// Equality preserves textual distinctions such as leading zeros. Ordering
/// uses exact decimals for a numeric operand and lexical order otherwise.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum Operator {
    #[default]
    Contains,
    Regex,
    Equals,
    NotEquals,
    StartsWith,
    EndsWith,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
    /// Substring of the complete record including delimiters and quoting.
    RecordContains,
    /// Regex over the same logical payload, excluding the row terminator.
    RecordRegex,
}

impl Operator {
    /// Record predicates have no column selector.
    pub fn is_record(self) -> bool {
        matches!(self, Self::RecordContains | Self::RecordRegex)
    }
}

/// Column indices are zero-based. Record operators require an empty list.
/// For cell operators an empty list selects every cell. A test
/// succeeds on any selected cell, except `NotEquals` which excludes a row if
/// any selected cell equals the operand. Missing cells are never synthesized.
#[derive(Clone, Debug, Default)]
pub struct Condition {
    pub columns: Vec<usize>,
    pub operator: Operator,
    pub value: String,
    pub case_sensitive: bool,
}

/// Cheaply cloneable plan. Groups are OR alternatives, each containing AND
/// conditions. Regex uses the Rust regex engine without recursive backtracking.
#[derive(Clone)]
pub struct CompiledFilter {
    pub(crate) groups: Arc<[Vec<Predicate>]>,
    record: bool,
    record_only: bool,
}

pub(crate) struct Predicate {
    pub(crate) hint: Hint,
    pub(crate) columns: Vec<usize>,
    case_sensitive: bool,
    pub(crate) operator: Operator,
    needle: String,
    finder: Option<memchr::memmem::Finder<'static>>,
    regex: Option<Regex>,
    number: Option<Decimal<String>>,
}

impl CompiledFilter {
    /// Validate the complete expression before exposing a plan to workers.
    /// Empty groups, excessive programs and unsupported constructs are errors.
    pub fn compile(groups: Vec<Vec<Condition>>) -> Result<Self> {
        ensure!(
            !groups.is_empty()
                && groups.len() <= MAX_CONDITIONS
                && groups
                    .iter()
                    .all(|g| !g.is_empty() && g.len() <= MAX_CONDITIONS)
                && groups.iter().map(Vec::len).sum::<usize>() <= MAX_CONDITIONS,
            "Нужно от 1 до {MAX_CONDITIONS} условий без пустых групп"
        );
        let mut compiled = Vec::with_capacity(groups.len());
        let mut regexes = 0;
        for (i, group) in groups.into_iter().enumerate() {
            let mut predicates = Vec::with_capacity(group.len());
            for (j, mut term) in group.into_iter().enumerate() {
                ensure!(
                    term.columns.len() <= MAX_FIELDS
                        && term.columns.iter().all(|&c| c < MAX_FIELDS),
                    "Номер столбца должен быть от 1 до {MAX_FIELDS}"
                );
                ensure!(
                    term.value.len() <= MAX_VALUE_BYTES,
                    "Значение условия превышает {MAX_VALUE_BYTES} байт"
                );
                term.columns.sort_unstable();
                term.columns.dedup();
                ensure!(
                    !term.operator.is_record() || term.columns.is_empty(),
                    "Условие по записи не принимает номера столбцов"
                );
                let regex = if matches!(term.operator, Operator::Regex | Operator::RecordRegex) {
                    regexes += 1;
                    ensure!(regexes <= MAX_REGEXES, "Допустимо до {MAX_REGEXES} Regex");
                    Some(
                        RegexBuilder::new(&term.value)
                            .case_insensitive(!term.case_sensitive)
                            .nest_limit(64)
                            .size_limit(1024 * 1024)
                            .dfa_size_limit(256 * 1024)
                            .build()
                            .with_context(|| {
                                format!("Regex в группе {}, условие {}", i + 1, j + 1)
                            })?,
                    )
                } else {
                    None
                };
                predicates.push(Predicate::new(term, regex));
            }
            compiled.push(predicates);
        }
        Ok(Self {
            record: compiled
                .iter()
                .flatten()
                .any(|term| term.operator.is_record()),
            record_only: compiled
                .iter()
                .flatten()
                .all(|term| term.operator.is_record()),
            groups: compiled.into(),
        })
    }

    /// Keep the original infallible substring API, including its empty query
    /// convention even when a particular cell is missing from a short row.
    pub(crate) fn substring(text: String, column: Option<usize>, case_sensitive: bool) -> Self {
        let term = Condition {
            columns: column.filter(|_| !text.is_empty()).into_iter().collect(),
            operator: Operator::Contains,
            value: text,
            case_sensitive,
        };
        Self {
            record: false,
            record_only: false,
            groups: Arc::new([vec![Predicate::new(term, None)]]),
        }
    }

    /// Evaluate detached cells. Detached records use canonical comma CSV.
    /// Use `matches_record` when original quoting or dialect is significant.
    pub fn matches(&self, fields: &[String]) -> bool {
        if self.record {
            return crate::records::render(fields, b',')
                .is_ok_and(|text| self.with_record(fields, &text));
        }
        self.evaluate(fields.iter().map(String::as_str))
    }

    /// Whether a column projection alone is insufficient for this expression.
    pub fn needs_record(&self) -> bool {
        self.record
    }

    /// Evaluate a row using its native syntax, or export syntax after edits.
    pub fn matches_record(
        &self,
        table: &impl RecordSource,
        record: RecordRef<'_>,
        fields: &[String],
        edited: bool,
    ) -> Result<bool> {
        if !self.record {
            return Ok(self.matches(fields));
        }
        if edited {
            return self.matches_edited(table, fields);
        }
        let text = crate::records::record_text(table, record, fields)?;
        Ok(self.with_record(fields, &text))
    }

    /// The delta replaces all syntax of the edited row during export.
    pub fn matches_edited(&self, table: &impl RecordSource, fields: &[String]) -> Result<bool> {
        if !self.record {
            return Ok(self.matches(fields));
        }
        let (delimiter, dialect) = match table.cache_origin() {
            Some((source, TableId::Csv)) => (source.options.delimiter, source.options.dialect),
            _ => (b',', CsvDialect::Standard),
        };
        Ok(self.with_record(
            fields,
            &crate::records::render_with_dialect(fields, delimiter, dialect)?,
        ))
    }

    fn with_record(&self, fields: &[String], text: &str) -> bool {
        self.groups.iter().any(|group| {
            group.iter().all(|term| {
                if term.operator.is_record() {
                    term.test_cell(text)
                } else {
                    term.matches(fields.iter().map(String::as_str))
                }
            })
        })
    }

    fn evaluate<'a>(&self, cells: impl Iterator<Item = &'a str> + Clone) -> bool {
        self.groups
            .iter()
            .any(|group| group.iter().all(|term| term.matches(cells.clone())))
    }

    /// The row builder validated the native CSV before publication. A pure
    /// record query can now borrow the payload without allocating any cells.
    pub(crate) fn matches_packed(
        &self,
        table: &impl RecordSource,
        record: RecordRef<'_>,
    ) -> Result<bool> {
        if self.record_only && matches!(table.cache_origin(), Some((_, TableId::Csv))) {
            return self.matches_record(table, record, &[], false);
        }
        self.matches_record(table, record, &table.decode(record)?, false)
    }

    /// Plain UTF-8 can borrow cell slices. A single substring can also search
    /// the entire payload if it cannot straddle a delimiter. Quoted records
    /// and legacy encodings always go through the source codec.
    pub(crate) fn matches_original(
        &self,
        source: &Source,
        record: RecordRef<'_>,
        scratch: &mut Vec<u8>,
    ) -> Result<bool> {
        if source.options.encoding != Encoding::Utf8
            || (source.options.dialect == CsvDialect::Standard
                && memchr::memchr2(b'"', b'\r', record.bytes).is_some())
        {
            return self.matches_record(source, record, &source.decode(record)?, false);
        }
        let bytes = if record.offset == 0 {
            record.bytes.strip_prefix(UTF8_BOM).unwrap_or(record.bytes)
        } else {
            record.bytes
        };
        let text = std::str::from_utf8(bytes).context("Некорректный UTF-8")?;
        let delimiter = source.options.delimiter;
        ensure!(
            memchr::memchr_iter(delimiter, bytes).count() < MAX_FIELDS,
            "Слишком много столбцов в записи"
        );
        let cells = text.split(char::from(delimiter));
        if self.record {
            return Ok(self.groups.iter().any(|group| {
                group.iter().all(|term| {
                    if term.operator.is_record() {
                        term.test_cell(text)
                    } else {
                        term.matches(cells.clone())
                    }
                })
            }));
        }
        if self.groups.len() == 1 && self.groups[0].len() == 1 {
            let term = &self.groups[0][0];
            if term.operator == Operator::Contains
                && term.columns.len() <= 1
                && (term.case_sensitive
                    || (bytes.is_ascii()
                        && term.needle.is_ascii()
                        && !delimiter.is_ascii_alphabetic()))
            {
                if term.needle.as_bytes().contains(&delimiter) {
                    return Ok(false);
                }
                let haystack = match term.columns.first() {
                    Some(&column) => cells.clone().nth(column),
                    None => Some(text),
                };
                return Ok(haystack.is_some_and(|s| term.plain_contains(s.as_bytes(), scratch)));
            }
        }
        Ok(self.evaluate(cells))
    }
}

impl Predicate {
    fn new(term: Condition, regex: Option<Regex>) -> Self {
        let number = match term.operator {
            Operator::Less
            | Operator::LessOrEqual
            | Operator::Greater
            | Operator::GreaterOrEqual => Decimal::parse(&term.value).map(Decimal::into_owned),
            _ => None,
        };
        let needle = if term.case_sensitive || regex.is_some() {
            term.value
        } else {
            term.value.to_lowercase()
        };
        let finder = (matches!(term.operator, Operator::Contains | Operator::RecordContains)
            && !needle.is_empty())
        .then(|| memchr::memmem::Finder::new(needle.as_bytes()).into_owned());
        Self {
            hint: Hint::new(term.operator, &needle, term.case_sensitive),
            columns: term.columns,
            operator: term.operator,
            case_sensitive: term.case_sensitive,
            needle,
            finder,
            regex,
            number,
        }
    }

    fn matches<'a>(&self, mut cells: impl Iterator<Item = &'a str>) -> bool {
        let negative = self.operator == Operator::NotEquals;
        let mut present = false;
        let mut test = |value| {
            present = true;
            self.test_cell(value)
        };
        let found = if self.columns.is_empty() {
            cells.any(test)
        } else {
            let mut next = 0;
            self.columns.iter().any(|&column| {
                let value = cells.nth(column - next);
                next = column.saturating_add(1);
                value.is_some_and(&mut test)
            })
        };
        present && found != negative
    }

    pub(crate) fn test_cell(&self, value: &str) -> bool {
        let mut scratch = Vec::new();
        self.test_cell_with(value, &mut scratch)
    }

    pub(crate) fn test_cell_with(&self, value: &str, scratch: &mut Vec<u8>) -> bool {
        if let Some(regex) = &self.regex {
            return regex.is_match(value);
        }
        if let Some(number) = &self.number {
            return Decimal::parse(value).is_some_and(|v| self.ordered(v.compare(number)));
        }
        let hay = if self.case_sensitive
            || value
                .bytes()
                .all(|c| c.is_ascii() && !c.is_ascii_uppercase())
        {
            value.as_bytes()
        } else {
            lowercase_into(value, scratch);
            scratch.as_slice()
        };
        let needle = self.needle.as_bytes();
        match self.operator {
            Operator::Contains | Operator::RecordContains => match &self.finder {
                Some(finder) => finder.find(hay).is_some(),
                None => true,
            },
            Operator::Equals | Operator::NotEquals => hay == needle,
            Operator::StartsWith => hay.starts_with(needle),
            Operator::EndsWith => hay.ends_with(needle),
            Operator::Regex | Operator::RecordRegex => {
                unreachable!("regex compiled before evaluation")
            }
            _ => self.ordered(hay.cmp(needle)),
        }
    }

    fn ordered(&self, order: std::cmp::Ordering) -> bool {
        match self.operator {
            Operator::Less => order.is_lt(),
            Operator::LessOrEqual => order.is_le(),
            Operator::Greater => order.is_gt(),
            Operator::GreaterOrEqual => order.is_ge(),
            _ => unreachable!("only ordering predicates compare magnitudes"),
        }
    }

    fn plain_contains(&self, haystack: &[u8], scratch: &mut Vec<u8>) -> bool {
        let Some(finder) = &self.finder else {
            return true;
        };
        if finder.find(haystack).is_some() {
            return true;
        }
        if self.case_sensitive {
            return false;
        }
        scratch.clear();
        scratch.extend_from_slice(haystack);
        scratch.make_ascii_lowercase();
        finder.find(scratch).is_some()
    }
}

/// Fast allocation-free lowercasing into `scratch` for ASCII and Russian Cyrillic,
/// falling back to `char::to_lowercase()` (or `str::to_lowercase()` for Greek Σ)
/// to preserve 100% Unicode semantics.
fn lowercase_into(value: &str, scratch: &mut Vec<u8>) {
    scratch.clear();
    let bytes = value.as_bytes();
    if scratch.capacity() < bytes.len() {
        scratch.reserve(bytes.len());
    }
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b < 0x80 {
            scratch.push(if b.is_ascii_uppercase() { b + 32 } else { b });
            i += 1;
        } else if b == 0xD0 && i + 1 < bytes.len() {
            let b2 = bytes[i + 1];
            match b2 {
                0x90..=0x9F => {
                    scratch.push(0xD0);
                    scratch.push(b2 + 0x20);
                }
                0xA0..=0xAF => {
                    scratch.push(0xD1);
                    scratch.push(b2 - 0x20);
                }
                0x81 => {
                    scratch.push(0xD1);
                    scratch.push(0x91);
                }
                0xB0..=0xBF => {
                    scratch.push(0xD0);
                    scratch.push(b2);
                }
                _ => {
                    lowercase_fallback(value, scratch);
                    return;
                }
            }
            i += 2;
        } else if b == 0xD1 && i + 1 < bytes.len() {
            let b2 = bytes[i + 1];
            if matches!(b2, 0x80..=0x8F | 0x91) {
                scratch.push(0xD1);
                scratch.push(b2);
                i += 2;
            } else {
                lowercase_fallback(value, scratch);
                return;
            }
        } else {
            lowercase_fallback(value, scratch);
            return;
        }
    }
}

fn lowercase_fallback(value: &str, scratch: &mut Vec<u8>) {
    scratch.clear();
    // Greek capital sigma (U+03A3, UTF-8 0xCE 0xA3) is the only context-sensitive
    // lowercase mapping in Unicode; fall back to str::to_lowercase only when present.
    if memchr::memmem::find(value.as_bytes(), &[0xCE, 0xA3]).is_some() {
        scratch.extend_from_slice(value.to_lowercase().as_bytes());
        return;
    }
    let mut buf = [0u8; 4];
    for ch in value.chars() {
        for lc in ch.to_lowercase() {
            scratch.extend_from_slice(lc.encode_utf8(&mut buf).as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regex_modes_unicode_anchors_newlines_and_limits() {
        let term = |value: &str, case_sensitive| Condition {
            operator: Operator::Regex,
            value: value.into(),
            case_sensitive,
            ..Default::default()
        };
        let fields = ["Ёж\nЛИС".into(), "aЁж".into()];
        for (pattern, sensitive, expected) in [
            (r"^ёж", false, true),
            (r"^ёж", true, false),
            (r"^Ёж.*ЛИС$", true, false),
            (r"(?s)^Ёж.*ЛИС$", true, true),
            (r"(?m)^лис$", false, true),
            (r"^\p{Cyrillic}+$", false, false),
        ] {
            let plan = CompiledFilter::compile(vec![vec![term(pattern, sensitive)]]).unwrap();
            assert_eq!(plan.matches(&fields), expected, "{pattern:?}");
        }
        for invalid in [
            "[".to_owned(),
            r"(a)\1".into(),
            format!("{}a{}", "(".repeat(70), ")".repeat(70)),
            r"\p{L}{10000000}".into(),
        ] {
            let error = CompiledFilter::compile(vec![vec![term(&invalid, true)]])
                .err()
                .unwrap();
            assert!(error.to_string().contains("Regex в группе 1, условие 1"));
        }
        assert!(CompiledFilter::compile(vec![vec![term("x", true); MAX_REGEXES]]).is_ok());
        assert!(CompiledFilter::compile(vec![vec![term("x", true); MAX_REGEXES + 1]]).is_err());
        let exact = Condition {
            value: "Я".repeat(MAX_VALUE_BYTES / 2),
            ..Default::default()
        };
        assert!(CompiledFilter::compile(vec![vec![exact.clone(); MAX_CONDITIONS]]).is_ok());
        assert!(CompiledFilter::compile(vec![vec![exact.clone(); MAX_CONDITIONS + 1]]).is_err());
        let too_long = Condition {
            value: exact.value + "я",
            ..Default::default()
        };
        assert!(CompiledFilter::compile(vec![vec![too_long]]).is_err());
        assert!(CompiledFilter::compile(vec![vec![]]).is_err());
        assert!(CompiledFilter::compile(vec![vec![Condition {
            columns: vec![MAX_FIELDS],
            ..Default::default()
        }]])
        .is_err());
    }

    #[test]
    fn ordering_handles_extreme_exponents_and_textual_equality() {
        for (value, threshold, operator, expected) in [
            ("1e2147483647", "9e2147483646", Operator::Greater, true),
            ("-1e2147483647", "-9e2147483646", Operator::Less, true),
            ("1e-2147483648", "0", Operator::Greater, true),
            ("-0e2147483647", "0.00", Operator::GreaterOrEqual, true),
            (
                "9007199254740993",
                "9007199254740992",
                Operator::Greater,
                true,
            ),
            ("5.e-2", "+.050", Operator::LessOrEqual, true),
            ("3e2147483648", "1", Operator::Greater, false),
            ("NaN", "0", Operator::GreaterOrEqual, false),
            ("001", "1", Operator::Equals, false),
            ("Я", "а", Operator::Greater, true),
        ] {
            let plan = CompiledFilter::compile(vec![vec![Condition {
                operator,
                value: threshold.into(),
                ..Default::default()
            }]])
            .unwrap();
            assert_eq!(
                plan.matches(&[value.into()]),
                expected,
                "{value} {operator:?} {threshold}"
            );
        }
    }
}
