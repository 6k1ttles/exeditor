//! Optional candidate pruning shared by packed rows and projections.
//! A missing component is the universal set. In particular an unreadable
//! positive OR branch must never be treated as an empty result.

use super::archive::{Archive, Kind};
use super::summary::Directory;
use super::{targets, trigram, Accelerator, Group, Layout};
use crate::budget::{Reservation, MIB};
use crate::filter::{CompiledFilter, Hint, Operator, Predicate};
use crate::jobs::JobControl;
use anyhow::Result;
use std::collections::HashMap;

#[derive(Default)]
pub(crate) struct SearchIndex {
    summary: Option<Archive>,
    inverted: HashMap<Option<usize>, trigram::Reader>,
    _memory: Option<Reservation>,
    next: usize,
}

impl SearchIndex {
    pub fn open(
        layout: &Layout<'_>,
        filter: &CompiledFilter,
        rows: u64,
        end: u64,
        control: &JobControl,
    ) -> Result<Self> {
        let mut index = Self::default();
        if filter
            .groups
            .iter()
            .flatten()
            .all(|term| matches!(term.hint, Hint::Any))
        {
            return Ok(index);
        }
        let kind = Kind::Summary;
        for path in layout.paths.candidates(kind.name()) {
            control.checkpoint(0)?;
            if let Ok(archive) = Archive::open(&path, kind, layout, Some(rows), end, |n| {
                control.checkpoint(n)
            }) {
                index.summary = Some(archive);
                break;
            }
        }
        if let Ok(memory) = layout.source.policy().budget.reserve(8 * MIB) {
            index._memory = Some(memory);
            for target in targets(filter).into_iter().take(5) {
                let column = match target {
                    Accelerator::Rows => continue,
                    Accelerator::Record => None,
                    Accelerator::Column(i) => Some(i),
                };
                control.checkpoint(0)?;
                if let Ok(reader) = trigram::Reader::open(layout, column, rows, end) {
                    index.inverted.insert(column, reader);
                    if index.inverted.len() == 4 {
                        break;
                    }
                }
            }
        }
        control.checkpoint(0)?;
        Ok(index)
    }

    pub fn group(&self, i: usize) -> Option<Group> {
        self.summary.as_ref()?.group(i)
    }

    pub fn inverted_count(&self) -> u8 {
        self.inverted.len() as u8
    }

    /// The very first record query can use search.idx before rows.pack
    /// exists. Keep the parallel source scanner if the first groups show
    /// no pruning benefit, avoiding a serial pass over a saturated Bloom.
    pub fn can_skip_source_groups(
        &mut self,
        filter: &CompiledFilter,
        control: &JobControl,
    ) -> Result<bool> {
        for i in 0..4 {
            let Some(group) = self.group(i) else { break };
            if self.candidates(filter, group, control)? == 0 {
                self.next = 0;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Intersect necessary conditions within a conjunction. Union alternatives
    /// and alternative cells. NOT stays entirely inside the exact evaluator.
    pub fn candidates(
        &mut self,
        filter: &CompiledFilter,
        group: Group,
        control: &JobControl,
    ) -> Result<u64> {
        let i = self.next;
        self.next += 1;
        control.checkpoint(0)?;
        let data = self
            .summary
            .as_mut()
            .filter(|archive| archive.group(i) == Some(group))
            .and_then(|archive| archive.read(i, |n| control.checkpoint(n)).ok());
        let summary = data
            .as_deref()
            .and_then(|bytes| Directory::parse(bytes).ok());
        let mut scope = |term: &Predicate, column| {
            if summary.as_ref().is_some_and(|s| !s.possible(term, column)) {
                return 0;
            }
            self.inverted.get_mut(&column).map_or(u64::MAX, |index| {
                index.candidates(i, group, &term.hint, |n| control.checkpoint(n))
            })
        };
        let mut union = 0;
        for branch in filter.groups.iter() {
            let mut and = u64::MAX;
            for term in branch {
                if term.operator == Operator::NotEquals || matches!(term.hint, Hint::Any) {
                    continue;
                }
                control.checkpoint(0)?;
                let possible = if term.operator.is_record() {
                    scope(term, None)
                } else if term.columns.is_empty() {
                    if let Some(summary) = &summary {
                        let mut any = 0;
                        for col in 0..summary.width() {
                            any |= scope(term, Some(col));
                            if any == u64::MAX {
                                break;
                            }
                        }
                        any
                    } else {
                        u64::MAX
                    }
                } else {
                    let mut any = 0;
                    for &col in &term.columns {
                        any |= scope(term, Some(col));
                        if any == u64::MAX {
                            break;
                        }
                    }
                    any
                };
                and &= possible;
                if and == 0 {
                    break;
                }
            }
            union |= and;
            if union == u64::MAX {
                break;
            }
        }
        control.checkpoint(0)?;
        Ok(union)
    }
}
