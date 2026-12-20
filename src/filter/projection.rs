//! Evaluate a group one column at a time. Two words per row suffice for
//! 32 predicates, including the distinction between absent and empty cells.

use super::{CompiledFilter, Operator, Predicate};

impl CompiledFilter {
    /// Include structural boundaries so neither concatenated literals nor
    /// rearranged AND/OR groups can alias a different query.
    pub(crate) fn cache_key(&self, generation: &[u8; 32]) -> [u8; 32] {
        let mut h = blake3::Hasher::new();
        h.update(b"exeditor/filter-semantics-v1");
        h.update(generation);
        for group in self.groups.iter() {
            h.update(&(group.len() as u32).to_le_bytes());
            for term in group {
                h.update(&[term.operator as u8, u8::from(term.case_sensitive)]);
                h.update(&(term.columns.len() as u32).to_le_bytes());
                for &column in &term.columns {
                    h.update(&(column as u64).to_le_bytes());
                }
                h.update(&(term.needle.len() as u64).to_le_bytes());
                h.update(term.needle.as_bytes());
            }
        }
        *h.finalize().as_bytes()
    }
}

pub(crate) struct Projection<'a> {
    terms: Vec<&'a Predicate>,
    alternatives: Vec<u32>,
    negative: u32,
    pub(crate) candidates: u64,
    present: Vec<u32>,
    found: Vec<u32>,
}

impl<'a> Projection<'a> {
    pub fn new(filter: &'a CompiledFilter, rows: usize) -> Self {
        let mut terms = Vec::new();
        let mut alternatives = Vec::new();
        let mut negative = 0;
        for group in filter.groups.iter() {
            let mut required = 0;
            for term in group {
                let bit = 1u32 << terms.len();
                if term.operator == Operator::NotEquals {
                    negative |= bit;
                }
                required |= bit;
                terms.push(term);
            }
            alternatives.push(required);
        }
        Self {
            terms,
            alternatives,
            negative,
            candidates: u64::MAX,
            present: vec![0; rows],
            found: vec![0; rows],
        }
    }

    pub fn reset(&mut self, rows: usize) {
        self.candidates = u64::MAX;
        self.present.clear();
        self.present.resize(rows, 0);
        self.found.clear();
        self.found.resize(rows, 0);
    }

    /// Whole-block SIMD pre-check is exact when this column evaluates one
    /// positive case-sensitive substring predicate with no negative bits.
    pub fn single_positive_contains(
        &self,
        selected: u32,
    ) -> Option<&memchr::memmem::Finder<'static>> {
        if selected.count_ones() != 1 || (selected & self.negative) != 0 {
            return None;
        }
        let term = self.terms[selected.trailing_zeros() as usize];
        (term.operator == Operator::Contains && term.case_sensitive)
            .then_some(term.finder.as_ref())
            .flatten()
    }

    pub fn possible(&self, row: usize) -> bool {
        self.candidates & super::band(row) != 0
    }

    pub fn selected(&self, column: usize) -> u32 {
        self.terms.iter().enumerate().fold(0, |mask, (i, term)| {
            if term.columns.is_empty() || term.columns.binary_search(&column).is_ok() {
                mask | (1 << i)
            } else {
                mask
            }
        })
    }

    /// Constant, run and dictionary values are tested once per distinct entry.
    pub fn evaluate_with(&self, mut selected: u32, value: &str, scratch: &mut Vec<u8>) -> u32 {
        let mut matches = 0;
        while selected != 0 {
            let i = selected.trailing_zeros() as usize;
            if self.terms[i].test_cell_with(value, scratch) {
                matches |= 1 << i;
            }
            selected &= selected - 1;
        }
        matches
    }

    pub fn record(&mut self, row: usize, selected: u32, matched: u32) {
        self.present[row] |= selected;
        self.found[row] |= matched;
    }

    pub fn to_flags(&self) -> Vec<u8> {
        self.present
            .iter()
            .zip(&self.found)
            .enumerate()
            .map(|(i, (&present, &found))| {
                if self.candidates & super::band(i) == 0 {
                    return 0;
                }
                let truth = present & (found ^ self.negative);
                u8::from(self.alternatives.iter().any(|&and| and & !truth == 0))
            })
            .collect()
    }

    #[cfg(test)]
    pub fn finish(self) -> Vec<u8> {
        self.to_flags()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::Condition;
    use std::collections::HashSet;

    #[test]
    fn query_keys_distinguish_generations_groups_operators_and_case() {
        let first = Condition {
            columns: vec![0],
            operator: Operator::Equals,
            value: "A".into(),
            case_sensitive: true,
        };
        let second = Condition {
            columns: vec![1],
            operator: Operator::Contains,
            value: "B".into(),
            case_sensitive: true,
        };
        let expressions = [
            vec![vec![first.clone(), second.clone()]],
            vec![vec![first.clone()], vec![second.clone()]],
            vec![vec![
                Condition {
                    case_sensitive: false,
                    ..first.clone()
                },
                second.clone(),
            ]],
            vec![vec![
                Condition {
                    operator: Operator::NotEquals,
                    ..first.clone()
                },
                second.clone(),
            ]],
            vec![vec![
                Condition {
                    columns: vec![2],
                    ..first.clone()
                },
                second.clone(),
            ]],
            vec![vec![
                Condition {
                    value: "AB".into(),
                    ..first.clone()
                },
                second.clone(),
            ]],
        ];
        let keys = expressions
            .into_iter()
            .map(|groups| CompiledFilter::compile(groups).unwrap().cache_key(&[1; 32]))
            .collect::<HashSet<_>>();
        assert_eq!(keys.len(), 6);
        let filter = CompiledFilter::compile(vec![vec![first, second]]).unwrap();
        assert!(!keys.contains(&filter.cache_key(&[2; 32])));
    }
}
