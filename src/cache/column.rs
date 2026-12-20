//! Independent, typed column blocks. A sparse ordinal prefix preserves ragged
//! rows without expanding a single wide row into a rectangular group.

use super::format::{string, word, Input, CHUNK, ROWS};
use crate::filter::Projection;
use anyhow::{ensure, Result};
use lz4_flex::block::{compress, decompress_into};
use std::collections::HashMap;

const CONSTANT: u8 = 0;
const RUNS: u8 = 1;
const DICTIONARY: u8 = 2;
const TEXT: u8 = 3;
const LZ4: u8 = 4;
const MAX_KEYS: usize = 4096;
const MAX_TEXT: usize = 32 * CHUNK;
pub(super) const MAX_BLOCK: usize = MAX_TEXT + CHUNK;

#[derive(Default)]
pub(super) struct Column {
    rows: Vec<u16>,
    ends: Vec<u32>,
    data: String,
}

impl Column {
    pub fn push(&mut self, row: usize, value: &str) -> Result<()> {
        ensure!(
            value.len() <= MAX_TEXT - self.data.len(),
            "Слишком длинный блок"
        );
        self.rows.push(row as u16);
        self.data.push_str(value);
        self.ends.push(self.data.len() as u32);
        Ok(())
    }

    pub(super) fn values(&self) -> impl Iterator<Item = &str> {
        let mut start = 0;
        self.ends.iter().map(move |&end| {
            let value = &self.data[start..end as usize];
            start = end as usize;
            value
        })
    }

    /// Compare encoded RLE and dictionary costs to the offsets+text baseline.
    /// Dictionary keys borrow column bytes and the cardinality probe is capped.
    pub fn encode(&self, rows: usize) -> Vec<u8> {
        let mut out = Vec::new();
        word(&mut out, self.rows.len());
        if self.rows.len() < rows {
            for id in &self.rows {
                out.extend_from_slice(&id.to_le_bytes());
            }
        }
        let mut previous = None;
        let mut runs = 0;
        let mut run_cost = 0;
        let mut dictionary = HashMap::new();
        let mut keys = Vec::new();
        let mut codes = Vec::with_capacity(self.ends.len());
        let mut dict_cost = 4 + 2 * self.ends.len();
        for value in self.values() {
            if previous != Some(value) {
                runs += 1;
                run_cost += 8 + value.len();
                previous = Some(value);
            }
            if keys.len() <= MAX_KEYS {
                let code = dictionary.entry(value).or_insert_with(|| {
                    dict_cost += 4 + value.len();
                    keys.push(value);
                    (keys.len() - 1) as u16
                });
                codes.push(*code);
            }
        }
        if keys.len() > MAX_KEYS {
            dict_cost = usize::MAX;
        }
        let text_cost = self.data.len() + 4 * self.ends.len();
        if runs == 1 {
            out.push(CONSTANT);
            string(&mut out, keys[0]);
        } else if run_cost <= text_cost && run_cost <= dict_cost {
            out.push(RUNS);
            let mut values = self.values().peekable();
            while let Some(value) = values.next() {
                let mut count = 1;
                while values.next_if_eq(&value).is_some() {
                    count += 1;
                }
                word(&mut out, count);
                string(&mut out, value);
            }
        } else if dict_cost < text_cost {
            out.push(DICTIONARY);
            word(&mut out, keys.len());
            for value in keys {
                string(&mut out, value);
            }
            for code in codes {
                out.extend_from_slice(&code.to_le_bytes());
            }
        } else {
            self.text(&mut out);
        }
        out
    }

    /// Sample payload only. A highly compressible offset array must not
    /// trigger expensive compression of incompressible text.
    fn text(&self, out: &mut Vec<u8>) {
        let data = self.data.as_bytes();
        let sample = &data[..data.len().min(32 * 1024)];
        let encoded = (sample.len() >= 128 && compress(sample).len() * 10 < sample.len() * 9)
            .then(|| compress(data))
            .filter(|bytes| bytes.len() < data.len());
        out.push(if encoded.is_some() { LZ4 } else { TEXT });
        for end in &self.ends {
            out.extend_from_slice(&end.to_le_bytes());
        }
        out.extend_from_slice(encoded.as_deref().unwrap_or(data));
    }
}

/// Apply just the selected predicates. Offsets and ordinals are checked before
/// indexing. Missing cells never call `record`, including for negative tests.
#[cfg(test)]
pub(super) fn evaluate(
    block: &[u8],
    rows: usize,
    selected: u32,
    plan: &mut Projection<'_>,
    checkpoint: impl FnMut() -> Result<()>,
) -> Result<()> {
    let mut lz4 = Vec::new();
    let mut lower = Vec::new();
    evaluate_with(
        block, rows, selected, plan, &mut lz4, &mut lower, checkpoint,
    )
}

/// Evaluate one verified column block while reusing LZ4 and case-folding scratch buffers.
pub(super) fn evaluate_with(
    block: &[u8],
    rows: usize,
    selected: u32,
    plan: &mut Projection<'_>,
    lz4_scratch: &mut Vec<u8>,
    lower_scratch: &mut Vec<u8>,
    mut checkpoint: impl FnMut() -> Result<()>,
) -> Result<()> {
    let mut input = Input(block);
    let count = input.word()? as usize;
    ensure!(
        (1..=rows).contains(&count) && rows <= ROWS,
        "Размер столбца"
    );
    let ids = if count < rows {
        let mut ids = Vec::with_capacity(count);
        for pair in input.take(count * 2)?.as_chunks::<2>().0 {
            let row = u16::from_le_bytes(*pair);
            ensure!(
                (row as usize) < rows && ids.last().is_none_or(|&prev| prev < row),
                "Порядок номеров строк"
            );
            ids.push(row);
        }
        Some(ids)
    } else {
        None
    };
    let id = |i: usize| ids.as_ref().map_or(i, |map| map[i] as usize);
    let codec = input.take(1)?[0];
    match codec {
        CONSTANT | RUNS => {
            let mut pos = 0;
            let mut until_check = 0;
            while pos < count {
                let run = if codec == CONSTANT {
                    count
                } else {
                    input.word()? as usize
                };
                ensure!((1..=count - pos).contains(&run), "Длина серии");
                if pos >= until_check {
                    checkpoint()?;
                    until_check = pos + 1024;
                }
                let bits = plan.evaluate_with(selected, input.string()?, lower_scratch);
                for i in pos..pos + run {
                    plan.record(id(i), selected, bits);
                }
                pos += run;
            }
        }
        DICTIONARY => {
            let len = input.word()? as usize;
            ensure!((1..=MAX_KEYS).contains(&len), "Размер словаря");
            let mut dict = Vec::with_capacity(len);
            for i in 0..len {
                if i % 256 == 0 {
                    checkpoint()?;
                }
                dict.push(plan.evaluate_with(selected, input.string()?, lower_scratch));
            }
            for (i, code) in input.take(2 * count)?.as_chunks::<2>().0.iter().enumerate() {
                let key = u16::from_le_bytes(*code) as usize;
                ensure!(key < dict.len(), "Код словаря");
                plan.record(id(i), selected, dict[key]);
            }
        }
        TEXT | LZ4 => {
            let ends = input.take(4 * count)?.as_chunks::<4>().0;
            let len = u32::from_le_bytes(ends[count - 1]) as usize;
            ensure!(len <= MAX_TEXT, "Размер распакованного текста");
            let bytes = if codec == LZ4 {
                lz4_scratch.clear();
                lz4_scratch.resize(len, 0);
                let encoded = input.take(input.0.len())?;
                ensure!(decompress_into(encoded, lz4_scratch)? == len, "Длина LZ4");
                lz4_scratch.as_slice()
            } else {
                input.take(len)?
            };
            // Validate UTF-8 once for the whole contiguous column block instead of per cell.
            let text = std::str::from_utf8(bytes)?;
            if let Some(finder) = plan.single_positive_contains(selected) {
                if finder.find(bytes).is_none() {
                    return input.done();
                }
            }
            let mut start = 0;
            for (i, &end) in ends.iter().enumerate() {
                if i % 1024 == 0 {
                    checkpoint()?;
                }
                let end = u32::from_le_bytes(end) as usize;
                ensure!(start <= end && end <= len, "Смещение строки");
                if plan.possible(id(i)) {
                    ensure!(
                        text.is_char_boundary(start) && text.is_char_boundary(end),
                        "Граница UTF-8"
                    );
                    let value = &text[start..end];
                    let bits = plan.evaluate_with(selected, value, lower_scratch);
                    plan.record(id(i), selected, bits);
                }
                start = end;
            }
        }
        _ => anyhow::bail!("Неизвестный кодек столбца"),
    }
    input.done()
}

/// Expand only the codes of low-cardinality encodings. Values still borrow
/// the verified group block. Missing cells retain their original row slots.
pub(super) fn symbols(block: &[u8], rows: usize) -> Result<Vec<Option<&str>>> {
    let mut input = Input(block);
    let count = input.word()? as usize;
    ensure!(
        (1..=rows).contains(&count) && rows <= ROWS,
        "Размер столбца"
    );
    let ids = if count < rows {
        Some(input.take(2 * count)?.as_chunks::<2>().0)
    } else {
        None
    };
    let mut values = vec![None; rows];
    let mut pos = 0;
    let mut add = |value, repeat: usize| -> Result<()> {
        ensure!(repeat != 0 && repeat <= count - pos, "Длина серии");
        for i in pos..pos + repeat {
            let id = ids.map_or(i, |map| u16::from_le_bytes(map[i]) as usize);
            ensure!(id < rows && values[id].is_none(), "Код строки");
            values[id] = Some(value);
        }
        pos += repeat;
        Ok(())
    };
    match input.take(1)?[0] {
        CONSTANT => add(input.string()?, count)?,
        RUNS => {
            while !input.0.is_empty() {
                let n = input.word()? as usize;
                add(input.string()?, n)?;
            }
        }
        DICTIONARY => {
            let len = input.word()? as usize;
            ensure!((1..=MAX_KEYS).contains(&len), "Размер словаря");
            let mut keys = Vec::with_capacity(len);
            for _ in 0..len {
                keys.push(input.string()?);
            }
            for bytes in input.take(2 * count)?.as_chunks::<2>().0 {
                let code = u16::from_le_bytes(*bytes) as usize;
                ensure!(code < keys.len(), "Код словаря");
                add(keys[code], 1)?;
            }
        }
        _ => anyhow::bail!("Нужна внешняя сортировка"),
    }
    input.done()?;
    ensure!(pos == count, "Неполный словарь");
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::{CompiledFilter, Condition, Operator};

    fn check(values: &[Option<String>], codec: u8) {
        let mut column = Column::default();
        for (row, value) in values.iter().enumerate() {
            if let Some(value) = value {
                column.push(row, value).unwrap();
            }
        }
        let block = column.encode(values.len());
        let count = column.rows.len();
        let tag = if count == values.len() {
            4
        } else {
            4 + count * 2
        };
        assert_eq!(block[tag], codec);
        for (operator, value) in [(Operator::NotEquals, ""), (Operator::StartsWith, "Ёж")] {
            let matcher = CompiledFilter::compile(vec![vec![Condition {
                columns: vec![0],
                operator,
                value: value.into(),
                case_sensitive: true,
            }]])
            .unwrap();
            let mut projected = Projection::new(&matcher, values.len());
            evaluate(&block, values.len(), 1, &mut projected, || Ok(())).unwrap();
            let expected = values
                .iter()
                .map(|field| {
                    u8::from(field.as_ref().is_some_and(|field| {
                        if operator == Operator::NotEquals {
                            !field.is_empty()
                        } else {
                            field.starts_with(value)
                        }
                    }))
                })
                .collect::<Vec<_>>();
            assert_eq!(projected.finish(), expected);
        }
    }

    #[test]
    fn all_column_codecs_agree_with_row_wise_values() {
        check(
            &[None, Some(String::new()), None, Some(String::new())],
            CONSTANT,
        );
        let runs = (0..256)
            .map(|i| {
                Some(
                    if i < 128 {
                        "Ёж\r\n\"текст\""
                    } else {
                        ""
                    }
                    .into(),
                )
            })
            .collect::<Vec<_>>();
        check(&runs, RUNS);
        let dictionary = (0..2 * MAX_KEYS)
            .map(|i| Some(format!("Ёж{:04x}", i % MAX_KEYS)))
            .collect::<Vec<_>>();
        check(&dictionary, DICTIONARY);
        let compressed = (0..=MAX_KEYS)
            .map(|i| Some(format!("Ёж{}:{i:04}", "a".repeat(60))))
            .collect::<Vec<_>>();
        check(&compressed, LZ4);
        let mut seed = 0x726f_7773_u32;
        let plain = (0..1024)
            .map(|_| {
                Some(
                    (0..80)
                        .map(|_| {
                            seed ^= seed << 13;
                            seed ^= seed >> 17;
                            seed ^= seed << 5;
                            char::from(33 + (seed % 94) as u8)
                        })
                        .collect(),
                )
            })
            .collect::<Vec<_>>();
        check(&plain, TEXT);
    }

    #[test]
    fn lz4_rejects_bogus_lengths_and_payload_before_recording_bits() {
        let matcher = CompiledFilter::compile(vec![vec![Condition::default()]]).unwrap();
        let mut invalid = vec![1, 0, 0, 0, LZ4];
        invalid.extend_from_slice(&u32::MAX.to_le_bytes());
        invalid.push(0);
        let mut plan = Projection::new(&matcher, 1);
        let error = evaluate(&invalid, 1, 1, &mut plan, || Ok(())).unwrap_err();
        assert!(error.to_string().contains("Размер распакованного текста"));
        assert_eq!(plan.finish(), [0]);
        invalid[5..9].copy_from_slice(&64u32.to_le_bytes());
        let mut plan = Projection::new(&matcher, 1);
        assert!(evaluate(&invalid, 1, 1, &mut plan, || Ok(())).is_err());
        assert_eq!(plan.finish(), [0]);
    }
}
