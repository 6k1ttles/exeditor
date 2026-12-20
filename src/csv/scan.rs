//! Structural CSV scanning shared by random reads and the cold pass.
//!
//! The framer only selects work boundaries. The strict scanner checks quote
//! placement before a worker can publish any offsets from a quoted block.

use super::UTF8_BOM;
use crate::records::{Record, RecordRef};
use crate::storage::{CsvDialect, CsvOptions, Encoding};
use anyhow::{bail, ensure, Context, Result};
use memchr::{memchr, memchr2, memchr2_iter, memchr_iter, memrchr};

/// A fresh framer starts at a known logical record boundary. If no safe LF
/// occurs, append the entire piece and continue with the same framer.
#[derive(Default)]
pub(crate) struct Framer {
    literal: bool,
    quoted: bool,
    saw_quote: bool,
}

impl Framer {
    pub(crate) fn new(literal: bool) -> Self {
        Self {
            literal,
            ..Self::default()
        }
    }

    /// Return the longest prefix ending outside quotes, including its LF.
    /// Quote parity at LF is exact for valid CSV: the two quotes in an escape
    /// toggle twice, even if they land on different sides of a piece boundary.
    /// The backward walk normally visits only the last few bytes of the piece.
    pub(crate) fn split(&mut self, bytes: &[u8], eof: bool) -> Option<usize> {
        if self.literal {
            return if eof {
                Some(bytes.len())
            } else {
                memrchr(b'\n', bytes).map(|i| i + 1)
            };
        }
        if eof {
            self.saw_quote |= memchr(b'"', bytes).is_some();
            return Some(bytes.len());
        }
        let quotes = memchr_iter(b'"', bytes).count();
        if quotes == 0 {
            return if self.quoted {
                None
            } else {
                memrchr(b'\n', bytes).map(|i| i + 1)
            };
        }
        self.saw_quote = true;
        self.quoted ^= !quotes.is_multiple_of(2);
        let mut inside = self.quoted;
        for i in memchr2_iter(b'"', b'\n', bytes).rev() {
            if bytes[i] == b'"' {
                inside = !inside;
            } else if !inside {
                return Some(i + 1);
            }
        }
        None
    }

    /// A quote in the unconsumed suffix may conservatively disable the fast path.
    /// Literal mode never enters quotes, so it always uses the fast LF path.
    pub(crate) fn quote_free(&self) -> bool {
        self.literal || !self.saw_quote
    }
}

/// A boundary relative to the current input slice and the entire logical row.
pub(crate) struct Boundary {
    pub(crate) consumed: usize,
    pub(crate) payload_len: usize,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Field {
    #[default]
    Start,
    Bare,
    Quoted,
    Closed,
    AfterCr,
}

/// Strict state for one record, retained across mmap windows. Outside quotes
/// delimiters only matter immediately before a quote. Skipping other delimiters
/// avoids a separate scanner event for every column of a wide row.
#[derive(Default)]
pub(crate) struct RecordScanner {
    field: Field,
    previous_bytes: usize,
    previous_cr: bool,
}

impl RecordScanner {
    /// Scan one nonempty piece. `None` requires another piece of this record.
    /// Only CR immediately before the terminating LF is excluded from the cap.
    pub(crate) fn advance(
        &mut self,
        input: &[u8],
        start: u64,
        options: &CsvOptions,
        eof: bool,
    ) -> Result<Option<Boundary>> {
        let limit = options.max_record_bytes;
        let remaining = limit.saturating_add(2) - self.previous_bytes;
        let bytes = &input[..input.len().min(remaining)];
        let position = start + self.previous_bytes as u64;
        let lf = if options.dialect == CsvDialect::Literal {
            memchr(b'\n', bytes)
        } else {
            self.find_lf(bytes, position, options)?
        };
        let end = lf.unwrap_or(bytes.len());
        let cr = if end == 0 {
            self.previous_cr
        } else {
            bytes[end - 1] == b'\r'
        };
        let length = self.previous_bytes + end;
        let strip_cr = cr && (lf.is_some() || !eof);
        let payload_len = length - usize::from(strip_cr);
        check_length(start, payload_len, limit)?;
        if let Some(i) = lf {
            return Ok(Some(Boundary {
                consumed: i + 1,
                payload_len,
            }));
        }
        if !eof {
            self.previous_bytes = length;
            self.previous_cr = cr;
            return Ok(None);
        }
        match self.field {
            Field::Quoted => bail!("Незакрытая кавычка в записи со смещения {start}"),
            Field::AfterCr => bail!("Одиночный CR после закрывающей кавычки (смещение {start})"),
            _ => Ok(Some(Boundary {
                consumed: end,
                payload_len,
            })),
        }
    }

    fn find_lf(
        &mut self,
        bytes: &[u8],
        position: u64,
        options: &CsvOptions,
    ) -> Result<Option<usize>> {
        let mut i =
            if position == 0 && options.encoding == Encoding::Utf8 && bytes.starts_with(UTF8_BOM) {
                UTF8_BOM.len()
            } else {
                0
            };
        while i < bytes.len() {
            match self.field {
                Field::Start | Field::Bare => {
                    let Some(relative) = memchr2(b'"', b'\n', &bytes[i..]) else {
                        self.field = if bytes.last() == Some(&options.delimiter) {
                            Field::Start
                        } else {
                            Field::Bare
                        };
                        break;
                    };
                    let at = i + relative;
                    if bytes[at] == b'\n' {
                        return Ok(Some(at));
                    }
                    let legal = if at == i {
                        self.field == Field::Start
                    } else {
                        bytes[at - 1] == options.delimiter
                    };
                    ensure!(
                        legal,
                        "Кавычка внутри неэкранированного поля (смещение {})",
                        position + at as u64
                    );
                    self.field = Field::Quoted;
                    i = at + 1;
                }
                Field::Quoted => {
                    let Some(relative) = memchr(b'"', &bytes[i..]) else {
                        break;
                    };
                    i += relative + 1;
                    self.field = Field::Closed;
                }
                Field::Closed => {
                    self.field = match bytes[i] {
                        b'"' => Field::Quoted,
                        b'\n' => return Ok(Some(i)),
                        b'\r' => Field::AfterCr,
                        b if b == options.delimiter => Field::Start,
                        _ => bail!(
                            "Недопустимый символ после закрывающей кавычки (смещение {})",
                            position + i as u64
                        ),
                    };
                    i += 1;
                }
                Field::AfterCr => {
                    ensure!(
                        bytes[i] == b'\n',
                        "После CR ожидается LF (смещение {})",
                        position + i as u64
                    );
                    return Ok(Some(i));
                }
            }
        }
        Ok(None)
    }
}

/// A record cap applies to the encoded payload, including any initial BOM.
pub(crate) fn check_length(start: u64, length: usize, limit: usize) -> Result<()> {
    ensure!(
        length <= limit,
        "Запись со смещения {start} превышает лимит {limit} байт"
    );
    Ok(())
}

/// Construct a view from a complete physical span, stripping just its terminator.
/// A standalone CR at EOF stays in the payload.
pub(crate) fn view(offset: u64, span: &[u8]) -> RecordRef<'_> {
    let bytes = match span.strip_suffix(b"\n") {
        Some(line) => line.strip_suffix(b"\r").unwrap_or(line),
        None => span,
    };
    Record {
        offset,
        next_offset: offset + span.len() as u64,
        bytes,
    }
}

/// Visit complete records without copying their payloads. For blocks known to
/// contain no quotes, the SIMD LF iterator supplies all boundaries directly.
pub(crate) fn visit(
    bytes: &[u8],
    base: u64,
    eof: bool,
    quote_free: bool,
    options: &CsvOptions,
    mut emit: impl FnMut(RecordRef<'_>) -> Result<()>,
) -> Result<()> {
    let mut start = 0;
    if quote_free {
        for lf in memchr_iter(b'\n', bytes) {
            let record = view(base + start as u64, &bytes[start..=lf]);
            check_length(record.offset, record.bytes.len(), options.max_record_bytes)?;
            emit(record)?;
            start = lf + 1;
        }
        if start < bytes.len() {
            ensure!(eof, "Блок CSV заканчивается внутри записи");
            let record = view(base + start as u64, &bytes[start..]);
            check_length(record.offset, record.bytes.len(), options.max_record_bytes)?;
            emit(record)?;
        }
        return Ok(());
    }

    while start < bytes.len() {
        let offset = base + start as u64;
        let end = RecordScanner::default()
            .advance(&bytes[start..], offset, options, eof)?
            .context("Блок CSV заканчивается внутри записи")?;
        let next = start + end.consumed;
        emit(Record {
            offset,
            next_offset: base + next as u64,
            bytes: &bytes[start..start + end.payload_len],
        })?;
        start = next;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_record_survives_every_split_including_escaped_quote_and_crlf() {
        let options = CsvOptions {
            delimiter: b';',
            max_record_bytes: 18,
            ..Default::default()
        };
        let record = "a;\"Ж\"\"y\r\nz\";\"end\"\r\n".as_bytes();
        let payload = record.len() - 2;
        assert_eq!(payload, options.max_record_bytes);
        let mut reference = ::csv::ReaderBuilder::new()
            .has_headers(false)
            .delimiter(options.delimiter)
            .from_reader(record);
        let fields = reference.records().next().unwrap().unwrap();
        for split in 1..record.len() {
            let (left, right) = record.split_at(split);
            let mut framer = Framer::default();
            assert_eq!(framer.split(left, false), None, "split at {split}");
            assert_eq!(
                framer.split(right, false),
                Some(right.len()),
                "split at {split}"
            );
            assert!(!framer.quote_free());

            let mut scanner = RecordScanner::default();
            assert!(scanner.advance(left, 0, &options, false).unwrap().is_none());
            let boundary = scanner.advance(right, 0, &options, false).unwrap().unwrap();
            assert_eq!(
                (boundary.consumed, boundary.payload_len),
                (right.len(), payload)
            );
        }
        visit(record, 0, true, false, &options, |actual| {
            assert_eq!(
                (actual.offset, actual.next_offset),
                (0, record.len() as u64)
            );
            assert_eq!(actual.bytes, &record[..payload]);
            let decoded = crate::csv::decode_record(actual.bytes, &options)?;
            assert!(decoded.iter().map(String::as_str).eq(fields.iter()));
            Ok(())
        })
        .unwrap();
    }
}
