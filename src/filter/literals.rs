//! Necessary conditions for a match. A set bit always means "maybe".
//! Unusable syntax, empty alternatives and exhausted planning limits widen
//! the result. A negative predicate never participates in pruning.

use super::Operator;
use regex_syntax::hir::{Class, Hir, HirKind};

/// Hash three Unicode scalars, folding ASCII for both case modes. For
/// insensitive substring search also index the exact whole-string lowercase
/// used by the evaluator (expansions and contextual sigma included).
pub(crate) fn grams(text: &str, mut emit: impl FnMut(u32)) {
    visit(text, &mut emit);
    if !text.is_ascii() {
        let lower = text.to_lowercase();
        if lower != text {
            visit(&lower, emit);
        }
    }
}

fn visit(text: &str, mut emit: impl FnMut(u32)) {
    let mut chars = text.chars().map(|ch| ch.to_ascii_lowercase() as u32);
    let (Some(mut a), Some(mut b)) = (chars.next(), chars.next()) else {
        return;
    };
    for c in chars {
        let hash = a.wrapping_mul(0x9e37_79b1) ^ b.wrapping_mul(0x85eb_ca77) ^ c;
        let hash = (hash ^ (hash >> 16)).wrapping_mul(0x7feb_352d);
        emit(hash ^ (hash >> 15));
        a = b;
        b = c;
    }
}

pub(crate) enum Hint {
    Any,
    Literal(Vec<u32>),
    All(Vec<Hint>),
    Either(Vec<Hint>),
}

impl Hint {
    pub fn new(op: Operator, needle: &str, sensitive: bool) -> Self {
        match op {
            Operator::Contains
            | Operator::RecordContains
            | Operator::Equals
            | Operator::StartsWith
            | Operator::EndsWith => Self::literal(needle),
            Operator::Regex | Operator::RecordRegex => {
                let Ok(hir) = regex_syntax::ParserBuilder::new()
                    .case_insensitive(!sensitive)
                    .nest_limit(64)
                    .build()
                    .parse(needle)
                else {
                    return Self::Any;
                };
                Self::required(&hir, &mut 128)
            }
            _ => Self::Any,
        }
    }

    fn literal(text: &str) -> Self {
        let mut keys = Vec::new();
        visit(text, |key| {
            if keys.len() < 12 && !keys.contains(&key) {
                keys.push(key);
            }
        });
        if keys.is_empty() {
            Self::Any
        } else {
            Self::Literal(keys)
        }
    }

    /// Only merge a class when every possible scalar has the same ASCII
    /// fold. In particular S/s/long-s and K/k/Kelvin are not such classes.
    fn extend(hir: &Hir, run: &mut String) -> bool {
        match hir.kind() {
            HirKind::Literal(lit) => {
                if let Ok(s) = std::str::from_utf8(&lit.0) {
                    run.push_str(s);
                    return true;
                }
            }
            HirKind::Class(Class::Unicode(class)) => {
                if let Some(first) = class.iter().next() {
                    let folded = first.start().to_ascii_lowercase();
                    if class
                        .iter()
                        .all(|r| r.start() == r.end() && r.start().to_ascii_lowercase() == folded)
                    {
                        run.push(folded);
                        return true;
                    }
                }
            }
            _ => {}
        }
        false
    }

    fn required(hir: &Hir, budget: &mut usize) -> Self {
        if *budget == 0 {
            return Self::Any;
        }
        *budget -= 1;
        match hir.kind() {
            HirKind::Literal(lit) => std::str::from_utf8(&lit.0).map_or(Self::Any, Self::literal),
            HirKind::Capture(capture) => Self::required(&capture.sub, budget),
            HirKind::Repetition(rep) if rep.min != 0 => Self::required(&rep.sub, budget),
            HirKind::Alternation(parts) => {
                let mut branches = Vec::new();
                for part in parts {
                    let branch = Self::required(part, budget);
                    if matches!(branch, Self::Any) {
                        return Self::Any;
                    }
                    branches.push(branch);
                }
                Self::Either(branches)
            }
            HirKind::Concat(parts) => {
                let mut hints = Vec::new();
                let mut run = String::new();
                for part in parts {
                    if !Self::extend(part, &mut run) {
                        hints.push(Self::literal(&run));
                        run.clear();
                        hints.push(Self::required(part, budget));
                        if *budget == 0 {
                            break;
                        }
                    }
                }
                hints.push(Self::literal(&run));
                hints.retain(|hint| !matches!(hint, Self::Any));
                if hints.is_empty() {
                    Self::Any
                } else {
                    Self::All(hints)
                }
            }
            _ => Self::Any,
        }
    }

    /// Combine supersets only by intersection and union. No complement.
    pub fn candidates(&self, lookup: &mut impl FnMut(u32) -> u64) -> u64 {
        match self {
            Self::Any => u64::MAX,
            Self::Literal(keys) => {
                keys.iter().fold(
                    u64::MAX,
                    |mask, &key| {
                        if mask == 0 {
                            0
                        } else {
                            mask & lookup(key)
                        }
                    },
                )
            }
            Self::All(parts) => parts.iter().fold(u64::MAX, |mask, part| {
                if mask == 0 {
                    0
                } else {
                    mask & part.candidates(lookup)
                }
            }),
            Self::Either(parts) => parts.iter().fold(0, |mask, part| {
                if mask == u64::MAX {
                    mask
                } else {
                    mask | part.candidates(lookup)
                }
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::{CompiledFilter, Condition};
    use std::collections::HashSet;

    #[test]
    fn regex_hints_keep_every_exact_match_under_inline_flags_and_unicode() {
        let examples = [
            ("ERROR.*timeout", "ERROR network timeout"),
            ("ERROR|WARN", "WARN only"),
            (r"^\d+$", "٣٢"),
            ("ERROR|", "unrelated"),
            ("(?i)привет", "ПрИвЕт"),
            ("(?i)ΣΣΣ", "σσς"),
            ("(?i)fooİ", "FOOİ"),
            ("(?i)KSS", "Kſſ"),
            ("(?i)KART", "kart"),
            ("🧪😀🎉", "x🧪😀🎉y"),
            ("ERROR(?:WARN)?", "ERROR"),
            ("(?s)abc.*(WARN|ERROR)", "abc\r\nWARN"),
            ("(?:abc){2,4}", "abcabc"),
            ("(?i:ERROR)(?-i:abc)", "ErRoRabc"),
        ];
        for (regex, value) in examples {
            let filter = CompiledFilter::compile(vec![vec![Condition {
                operator: Operator::Regex,
                value: regex.into(),
                case_sensitive: true,
                ..Default::default()
            }]])
            .unwrap();
            assert!(
                filter.matches(&[value.into()]),
                "invalid positive example {regex:?} {value:?}"
            );
            let mut keys = HashSet::new();
            grams(value, |key| {
                keys.insert(key);
            });
            let candidate = filter.groups[0][0]
                .hint
                .candidates(&mut |key| u64::from(keys.contains(&key)));
            assert_ne!(candidate, 0, "lost exact match {regex:?} {value:?}");
        }
        let selective = Hint::new(Operator::Regex, "ERROR.*timeout", true);
        assert_eq!(selective.candidates(&mut |_| 0), 0);
        for pattern in [r"^\d+$", "abc|", "(?i)привет"] {
            let all = Hint::new(Operator::Regex, pattern, true);
            assert_eq!(all.candidates(&mut |_| 0), u64::MAX);
        }
        for pattern in ["[", r"(a)\1", r"\p{L}{10000000}"] {
            assert!(CompiledFilter::compile(vec![vec![Condition {
                operator: Operator::RecordRegex,
                value: pattern.into(),
                ..Default::default()
            }]])
            .is_err());
        }
    }
}
