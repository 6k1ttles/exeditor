//! An immutable, table-independent disjunction of conjunctions. Conditions
//! operate on individual decoded cells, never on a joined row or SQL syntax.
//! Compile once for the scan, subsequent single-row edits and filtered export.

mod decimal;
mod projection;

pub(crate) use projection::Projection;

use self::decimal::Decimal;
use crate::csv::{MAX_FIELDS, UTF8_BOM};
use crate::records::{RecordRef, RecordSource};
use crate::storage::{Encoding, Source};
use anyhow::{ensure, Context, Result};
use regex::{Regex, RegexBuilder};
use std::borrow::Cow;
use std::sync::Arc;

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
}

/// Column indices are zero-based. An empty list selects every cell. A test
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
    groups: Arc<[Vec<Predicate>]>,
}

struct Predicate {
    columns: Vec<usize>,
    case_sensitive: bool,
    operator: Operator,
    needle: String,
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
                let regex = if term.operator == Operator::Regex {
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
            groups: Arc::new([vec![Predicate::new(term, None)]]),
        }
    }

    /// Evaluate one decoded row after applying every edit to its original cells.
    pub fn matches(&self, fields: &[String]) -> bool {
        self.evaluate(fields.iter().map(String::as_str))
    }

    fn evaluate<'a>(&self, cells: impl Iterator<Item = &'a str> + Clone) -> bool {
        self.groups
            .iter()
            .any(|group| group.iter().all(|term| term.matches(cells.clone())))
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
            || memchr::memchr2(b'"', b'\r', record.bytes).is_some()
        {
            return Ok(self.matches(&source.decode(record)?));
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
        Self {
            columns: term.columns,
            operator: term.operator,
            case_sensitive: term.case_sensitive,
            needle,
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

    fn test_cell(&self, value: &str) -> bool {
        if let Some(regex) = &self.regex {
            return regex.is_match(value);
        }
        if let Some(number) = &self.number {
            return Decimal::parse(value).is_some_and(|v| self.ordered(v.compare(number)));
        }
        let value = if self.case_sensitive
            || value
                .bytes()
                .all(|c| c.is_ascii() && !c.is_ascii_uppercase())
        {
            Cow::Borrowed(value)
        } else {
            Cow::Owned(value.to_lowercase())
        };
        match self.operator {
            Operator::Contains => value.contains(self.needle.as_str()),
            Operator::Equals | Operator::NotEquals => value == self.needle,
            Operator::StartsWith => value.starts_with(self.needle.as_str()),
            Operator::EndsWith => value.ends_with(self.needle.as_str()),
            Operator::Regex => unreachable!("regex compiled before evaluation"),
            _ => self.ordered(value.as_ref().cmp(self.needle.as_str())),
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
        let needle = self.needle.as_bytes();
        if memchr::memmem::find(haystack, needle).is_some() {
            return true;
        }
        if self.case_sensitive {
            return false;
        }
        scratch.clear();
        scratch.extend_from_slice(haystack);
        scratch.make_ascii_lowercase();
        memchr::memmem::find(scratch, needle).is_some()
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
