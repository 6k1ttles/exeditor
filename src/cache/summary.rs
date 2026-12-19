//! Group-local dictionaries and 2 KiB Bloom filters. Only decoded values
//! enter the sketch. The final slot describes complete logical records.

use super::archive::Writer;
use super::column::Column;
use super::format::{string, word, Input};
use super::Group;
use crate::csv::MAX_FIELDS;
use crate::filter::{grams, Predicate};
use anyhow::{ensure, Result};
use std::collections::HashSet;

const BYTES: usize = 2048;
const KEYS: usize = 96;
const DICT: u8 = 0;
const BLOOM: u8 = 1;
const SATURATED: u8 = 2;

fn bits(key: u32) -> [usize; 2] {
    [
        key as usize % (8 * BYTES),
        (key >> 16) as usize % (8 * BYTES),
    ]
}

struct Bloom {
    bytes: Box<[u8; BYTES]>,
    free: usize,
}

impl Bloom {
    fn insert(&mut self, value: &str) {
        if self.free == 0 {
            return;
        }
        grams(value, |key| {
            for bit in bits(key) {
                let byte = &mut self.bytes[bit / 8];
                let flag = 1 << (bit % 8);
                self.free -= usize::from(*byte & flag == 0);
                *byte |= flag;
            }
        });
    }
}

/// Keep tiny dictionaries exact. Once a dictionary outgrows its allowance
/// every earlier value also enters the Bloom filter, including the first one.
#[derive(Default)]
struct Sketch {
    values: HashSet<String>,
    size: usize,
    bloom: Option<Bloom>,
}

impl Sketch {
    fn push(&mut self, value: &str) {
        if let Some(bloom) = &mut self.bloom {
            bloom.insert(value);
        } else if !self.values.contains(value) {
            self.size += value.len() + 4;
            if self.size <= BYTES && self.values.len() < KEYS {
                self.values.insert(value.to_owned());
            } else {
                let mut bloom = Bloom {
                    bytes: Box::new([0; BYTES]),
                    free: 8 * BYTES,
                };
                for old in std::mem::take(&mut self.values) {
                    bloom.insert(&old);
                }
                bloom.insert(value);
                self.bloom = Some(bloom);
            }
        }
    }

    fn encode(self, out: &mut Vec<u8>) {
        match self.bloom {
            Some(bloom) if bloom.free == 0 => out.push(SATURATED),
            Some(bloom) => {
                out.push(BLOOM);
                out.extend_from_slice(bloom.bytes.as_slice());
            }
            None => {
                out.push(DICT);
                word(out, self.values.len());
                let mut values: Vec<_> = self.values.into_iter().collect();
                values.sort_unstable();
                for value in values {
                    string(out, &value);
                }
            }
        }
    }
}

pub(super) struct Summary {
    pub writer: Writer,
    columns: Vec<Sketch>,
    record: Sketch,
}

impl Summary {
    pub fn new(writer: Writer) -> Self {
        Self {
            writer,
            columns: Vec::new(),
            record: Sketch::default(),
        }
    }

    pub fn record(&mut self, text: &str) {
        self.record.push(text);
    }

    /// During the 5A build the columns already exist. Reuse their text
    /// and free each sketch before starting the next one.
    pub fn flush_columns(
        &mut self,
        group: Group,
        columns: &[Column],
        mut tick: impl FnMut(usize) -> Result<()>,
    ) -> Result<()> {
        let mut data = Vec::new();
        word(&mut data, columns.len());
        for column in columns {
            tick(0)?;
            let mut sketch = Sketch::default();
            for value in column.values() {
                sketch.push(value);
            }
            sketch.encode(&mut data);
        }
        self.write(group, data, tick)
    }

    /// The one-time upgrade of a legacy generation has no transpose.
    pub fn push(&mut self, fields: &[String], record: &str) -> Result<()> {
        ensure!(
            (1..=MAX_FIELDS).contains(&fields.len()),
            "Ширина search.idx"
        );
        if self.columns.len() < fields.len() {
            self.columns.resize_with(fields.len(), Sketch::default);
        }
        for (sketch, field) in self.columns.iter_mut().zip(fields) {
            sketch.push(field);
        }
        self.record.push(record);
        Ok(())
    }

    pub fn flush(&mut self, group: Group, tick: impl FnMut(usize) -> Result<()>) -> Result<()> {
        let mut data = Vec::new();
        word(&mut data, self.columns.len());
        for sketch in self.columns.drain(..) {
            sketch.encode(&mut data);
        }
        self.write(group, data, tick)
    }

    fn write(
        &mut self,
        group: Group,
        mut data: Vec<u8>,
        tick: impl FnMut(usize) -> Result<()>,
    ) -> Result<()> {
        std::mem::take(&mut self.record).encode(&mut data);
        self.writer.push(group, &data, data.len(), tick)
    }
}

enum Cell<'a> {
    Dictionary(&'a [u8]),
    Bloom(&'a [u8]),
    Unknown,
}

pub(super) struct Directory<'a>(Vec<Cell<'a>>);

impl<'a> Directory<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Self> {
        let mut input = Input(data);
        let width = input.word()? as usize;
        ensure!((1..=MAX_FIELDS).contains(&width), "Ширина индекса");
        let mut cells = Vec::with_capacity(width + 1);
        for _ in 0..=width {
            cells.push(match input.take(1)?[0] {
                DICT => {
                    let count = input.word()? as usize;
                    ensure!((1..=KEYS).contains(&count), "Размер словаря");
                    let start = input.0;
                    for _ in 0..count {
                        input.string()?;
                    }
                    Cell::Dictionary(&start[..start.len() - input.0.len()])
                }
                BLOOM => Cell::Bloom(input.take(BYTES)?),
                SATURATED => Cell::Unknown,
                _ => anyhow::bail!("Тип поискового индекса"),
            });
        }
        input.done()?;
        Ok(Self(cells))
    }

    pub fn width(&self) -> usize {
        self.0.len() - 1
    }

    /// The caller handles negative predicates before entering this method.
    /// Dictionaries can disprove a group, never identify a matching row.
    pub fn possible(&self, term: &Predicate, column: Option<usize>) -> bool {
        let i = column.unwrap_or(self.width());
        if column.is_some() && i >= self.width() {
            return false;
        }
        match &self.0[i] {
            Cell::Unknown => true,
            Cell::Dictionary(data) => {
                let mut values = Input(data);
                while !values.0.is_empty() {
                    let Ok(text) = values.string() else {
                        return true;
                    };
                    if term.test_cell(text) {
                        return true;
                    }
                }
                false
            }
            Cell::Bloom(bytes) => {
                term.hint.candidates(&mut |key| {
                    if bits(key)
                        .iter()
                        .all(|bit| bytes[bit / 8] & (1 << (bit % 8)) != 0)
                    {
                        u64::MAX
                    } else {
                        0
                    }
                }) != 0
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::{CompiledFilter, Condition, Operator};

    #[test]
    fn constant_dictionary_and_bloom_transition_preserve_possible_values() {
        let mut constant = Sketch::default();
        for _ in 0..100 {
            constant.push("constant");
        }
        let mut many = Sketch::default();
        many.push("ERROR");
        many.push("timeout");
        for i in 0..(KEYS - 2) {
            many.push(&format!("row{i:02}"));
        }
        assert!(many.bloom.is_none());
        many.push("other");
        assert!(many.bloom.is_some());
        let mut data = Vec::new();
        word(&mut data, 1);
        constant.encode(&mut data);
        assert_eq!(data[4], DICT);
        let next = data.len();
        many.encode(&mut data);
        assert_eq!(data[next], BLOOM);
        let summary = Directory::parse(&data).unwrap();
        let plan = |operator, value: &str| {
            CompiledFilter::compile(vec![vec![Condition {
                operator,
                value: value.into(),
                case_sensitive: true,
                ..Default::default()
            }]])
            .unwrap()
        };
        let exact = plan(Operator::Equals, "constant");
        assert!(summary.possible(&exact.groups[0][0], Some(0)));
        let absent = plan(Operator::Equals, "absent");
        assert!(!summary.possible(&absent.groups[0][0], Some(0)));
        let conjunction = plan(Operator::RecordRegex, "ERROR.*timeout");
        assert!(summary.possible(&conjunction.groups[0][0], None));
        assert!(!conjunction.matches(&["ERROR".into()]));
        assert!(!conjunction.matches(&["timeout".into()]));
    }
}
