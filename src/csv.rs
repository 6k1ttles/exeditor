//! CSV record codec and table adapter. Random and parallel reads share the scanner.
//!
//! `decode_record` never removes a byte-order mark: U+FEFF can be legitimate data
//! in any record. File readers should use `decode_record_at` for the first record.

use anyhow::{bail, ensure, Context, Result};
use memchr::{memchr, memchr2};

use crate::records::{RecordRef, RecordSource};
use crate::storage::{CsvDialect, CsvOptions, Encoding, Reader, Source};
use std::sync::Arc;

pub(crate) mod scan;

impl RecordSource for Source {
    type Cursor = Reader;

    fn cache_origin(&self) -> Option<(&Source, crate::cache::TableId)> {
        Some((self, crate::cache::TableId::Csv))
    }

    fn group_weight(&self, record: RecordRef<'_>) -> usize {
        (record.next_offset - record.offset) as usize
    }

    fn validate(&self) -> Result<()> {
        Source::validate(self)
    }

    fn end_offset(&self) -> u64 {
        self.len
    }

    fn cursor(self: &Arc<Self>) -> Reader {
        self.reader()
    }

    fn decode(&self, record: RecordRef<'_>) -> Result<Vec<String>> {
        decode_record_at(record.bytes, &self.options, record.offset == 0)
    }

    fn validate_fields(&self, fields: &[String]) -> Result<()> {
        encode_record(fields, &self.options).map(drop)
    }
}

pub const MAX_FIELDS: usize = 4096;
pub const UTF8_BOM: &[u8] = b"\xef\xbb\xbf";

/// Result of locating one CSV record boundary within an in-memory buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordPreview {
    /// Total bytes consumed, including the trailing LF or CRLF if present.
    pub consumed: usize,
    /// Record payload bytes, excluding the trailing LF or CRLF.
    pub payload_len: usize,
}

/// Scan a single record boundary from an in-memory preview slice.
/// Returns `Ok(None)` when `eof` is `false` and the record extends past `bytes`.
pub fn scan_one_record(
    bytes: &[u8],
    start: u64,
    options: &CsvOptions,
    eof: bool,
) -> Result<Option<RecordPreview>> {
    validate_options(options)?;
    if bytes.is_empty() {
        return Ok(None);
    }
    Ok(scan::RecordScanner::default()
        .advance(bytes, start, options, eof)?
        .map(|b| RecordPreview {
            consumed: b.consumed,
            payload_len: b.payload_len,
        }))
}

fn display_delimiter(delimiter: u8) -> String {
    match delimiter {
        b'\t' => "\\t".to_owned(),
        b => char::from(b).to_string(),
    }
}

fn validate_options(options: &CsvOptions) -> Result<()> {
    ensure!(
        options.delimiter.is_ascii() && !matches!(options.delimiter, b'"' | b'\r' | b'\n' | 0),
        "CSV delimiter must be an ASCII character other than quote, newline or NUL"
    );
    Ok(())
}

pub(crate) fn decode_bytes(bytes: &[u8], encoding: Encoding) -> Result<String> {
    match encoding {
        Encoding::Utf8 => Ok(std::str::from_utf8(bytes)
            .context("Invalid UTF-8; select the correct source encoding")?
            .to_owned()),
        Encoding::Windows1251 => encoding_rs::WINDOWS_1251
            .decode_without_bom_handling_and_without_replacement(bytes)
            .map(|s| s.into_owned())
            .context("Invalid Windows-1251 byte sequence"),
    }
}

/// Decode a record, removing a UTF-8 BOM only at the beginning of the file.
pub fn decode_record_at(
    bytes: &[u8],
    options: &CsvOptions,
    is_first_record: bool,
) -> Result<Vec<String>> {
    let bytes = if is_first_record && matches!(options.encoding, Encoding::Utf8) {
        bytes.strip_prefix(UTF8_BOM).unwrap_or(bytes)
    } else {
        bytes
    };
    decode_record(bytes, options)
}

/// Decode one record without its LF or CRLF terminator.
///
/// In `CsvDialect::Standard`, quotes are legal only at the beginning of a field,
/// escaped quotes and embedded LF/CRLF are supported, and malformed quoting fails.
/// In `CsvDialect::Literal`, quotes are treated as ordinary characters and fields
/// split strictly on `options.delimiter`. Invalid encoding is always an error.
pub fn decode_record(bytes: &[u8], options: &CsvOptions) -> Result<Vec<String>> {
    validate_options(options)?;
    ensure!(
        bytes.len() <= options.max_record_bytes,
        "CSV record exceeds the configured {} byte limit",
        options.max_record_bytes
    );
    let delimiter = options.delimiter;
    let mut fields = Vec::new();
    let mut cursor = 0;
    if options.dialect == CsvDialect::Literal {
        loop {
            ensure!(
                fields.len() < MAX_FIELDS,
                "CSV record exceeds {MAX_FIELDS} columns"
            );
            let start = cursor;
            cursor += memchr(delimiter, &bytes[cursor..]).unwrap_or(bytes.len() - cursor);
            fields.push(decode_bytes(&bytes[start..cursor], options.encoding)?);
            if cursor == bytes.len() {
                return Ok(fields);
            }
            cursor += 1;
        }
    }
    loop {
        ensure!(
            fields.len() < MAX_FIELDS,
            "CSV record exceeds {MAX_FIELDS} columns"
        );
        let value = if bytes.get(cursor) == Some(&b'"') {
            cursor += 1;
            let mut segment_start = cursor;
            let mut unescaped: Option<Vec<u8>> = None;
            loop {
                let relative =
                    memchr(b'"', &bytes[cursor..]).context("Unterminated quoted CSV field")?;
                let quote = cursor + relative;
                if bytes.get(quote + 1) == Some(&b'"') {
                    let decoded = unescaped.get_or_insert_with(Vec::new);
                    decoded.extend_from_slice(&bytes[segment_start..quote]);
                    decoded.push(b'"');
                    cursor = quote + 2;
                    segment_start = cursor;
                } else {
                    cursor = quote + 1;
                    ensure!(
                        cursor == bytes.len() || bytes[cursor] == delimiter,
                        "Unexpected byte after closing CSV quote at byte {cursor}"
                    );
                    break if let Some(mut decoded) = unescaped {
                        decoded.extend_from_slice(&bytes[segment_start..quote]);
                        decode_bytes(&decoded, options.encoding)?
                    } else {
                        decode_bytes(&bytes[segment_start..quote], options.encoding)?
                    };
                }
            }
        } else {
            let start = cursor;
            cursor += memchr2(delimiter, b'"', &bytes[cursor..]).unwrap_or(bytes.len() - cursor);
            ensure!(
                bytes.get(cursor) != Some(&b'"'),
                "Quote inside an unquoted CSV field at byte {cursor}"
            );
            ensure!(
                memchr2(b'\r', b'\n', &bytes[start..cursor]).is_none(),
                "Newline inside an unquoted CSV field"
            );
            decode_bytes(&bytes[start..cursor], options.encoding)?
        };
        fields.push(value);
        if cursor == bytes.len() {
            return Ok(fields);
        }
        cursor += 1; // delimiter; the next iteration also handles a trailing empty field.
    }
}

fn append_bounded(output: &mut Vec<u8>, bytes: &[u8], limit: usize) -> Result<()> {
    let size = output
        .len()
        .checked_add(bytes.len())
        .context("CSV encoded record length overflow")?;
    ensure!(
        size <= limit,
        "Encoded CSV record exceeds the configured {limit} byte limit"
    );
    output.extend_from_slice(bytes);
    Ok(())
}

/// Encode a record in the source encoding, escaping CSV syntax without a newline.
/// Unrepresentable Windows-1251 text is rejected rather than replaced.
pub fn encode_record(fields: &[String], options: &CsvOptions) -> Result<Vec<u8>> {
    validate_options(options)?;
    ensure!(
        !fields.is_empty(),
        "A CSV record must contain at least one field"
    );
    ensure!(
        fields.len() <= MAX_FIELDS,
        "CSV record exceeds {MAX_FIELDS} columns"
    );
    let mut output = Vec::new();
    for (column, value) in fields.iter().enumerate() {
        if column > 0 {
            append_bounded(&mut output, &[options.delimiter], options.max_record_bytes)?;
        }
        let bytes = match options.encoding {
            Encoding::Utf8 => std::borrow::Cow::Borrowed(value.as_bytes()),
            Encoding::Windows1251 => {
                let (bytes, _, had_errors) = encoding_rs::WINDOWS_1251.encode(value);
                if had_errors {
                    bail!(
                        "Column {} contains text not representable in Windows-1251",
                        column + 1
                    );
                }
                bytes
            }
        };
        if options.dialect == CsvDialect::Literal {
            ensure!(
                memchr(options.delimiter, &bytes).is_none(),
                "В режиме «Игнорировать кавычки» ячейка {} не может содержать разделитель '{}'. Выключите режим или уберите разделитель.",
                column + 1,
                display_delimiter(options.delimiter)
            );
            ensure!(
                memchr2(b'\r', b'\n', &bytes).is_none(),
                "В режиме «Игнорировать кавычки» ячейка {} не может содержать перевод строки. Выключите режим или уберите перевод строки.",
                column + 1
            );
            append_bounded(&mut output, &bytes, options.max_record_bytes)?;
            continue;
        }
        // A single empty field needs explicit quotes: an empty byte sequence at
        // EOF is an empty file, not an empty logical CSV record.
        // At the beginning of a file unquoted U+FEFF would be read as a BOM,
        // rather than cell data. Quoting also makes filtered exports safe when
        // a later record becomes the first record in the destination.
        let quoted = (fields.len() == 1 && bytes.is_empty())
            || (column == 0 && options.encoding == Encoding::Utf8 && bytes.starts_with(UTF8_BOM))
            || memchr2(options.delimiter, b'"', &bytes).is_some()
            || memchr2(b'\r', b'\n', &bytes).is_some();
        if !quoted {
            append_bounded(&mut output, &bytes, options.max_record_bytes)?;
            continue;
        }
        append_bounded(&mut output, b"\"", options.max_record_bytes)?;
        let mut cursor = 0;
        while let Some(relative) = memchr(b'"', &bytes[cursor..]) {
            let quote = cursor + relative;
            append_bounded(&mut output, &bytes[cursor..quote], options.max_record_bytes)?;
            append_bounded(&mut output, b"\"\"", options.max_record_bytes)?;
            cursor = quote + 1;
        }
        append_bounded(&mut output, &bytes[cursor..], options.max_record_bytes)?;
        append_bounded(&mut output, b"\"", options.max_record_bytes)?;
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf8() -> CsvOptions {
        CsvOptions::default()
    }

    #[test]
    fn quoted_delimiters_quotes_and_newlines_round_trip() {
        let fields = vec![
            "Москва".to_owned(),
            "two, columns".to_owned(),
            "a \"quote\"\r\nand a line\n".to_owned(),
            String::new(),
        ];
        let encoded = encode_record(&fields, &utf8()).unwrap();
        assert_eq!(decode_record(&encoded, &utf8()).unwrap(), fields);
        assert_eq!(encoded.last(), Some(&b','));
    }

    #[test]
    fn empty_fields_and_empty_record() {
        assert_eq!(decode_record(b"", &utf8()).unwrap(), [""]);
        assert_eq!(decode_record(b",,", &utf8()).unwrap(), ["", "", ""]);
        assert_eq!(decode_record(b"\"\",\"\"", &utf8()).unwrap(), ["", ""]);
        assert_eq!(encode_record(&[String::new()], &utf8()).unwrap(), b"\"\"");
    }

    #[test]
    fn malformed_records_and_invalid_utf8_are_rejected() {
        for invalid in [
            &b"unquoted\"quote"[..],
            &b"\"unterminated"[..],
            &b"\"closed\"trailing"[..],
            &b"\"closed\" ,x"[..],
            &b"unquoted\nnewline"[..],
            &b"\xff"[..],
        ] {
            assert!(decode_record(invalid, &utf8()).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn bom_is_removed_only_when_explicitly_first_record() {
        let bytes = b"\xef\xbb\xbfhello,world";
        assert_eq!(decode_record_at(bytes, &utf8(), true).unwrap()[0], "hello");
        assert_eq!(
            decode_record_at(bytes, &utf8(), false).unwrap()[0],
            "\u{feff}hello"
        );
        assert_eq!(decode_record(bytes, &utf8()).unwrap()[0], "\u{feff}hello");
        assert_eq!(
            decode_record_at(b"\xef\xbb\xbf\"hello\"", &utf8(), true).unwrap(),
            ["hello"]
        );
    }

    #[test]
    fn windows_1251_and_unrepresentable_edits() {
        let options = CsvOptions {
            encoding: Encoding::Windows1251,
            delimiter: b';',
            ..utf8()
        };
        let values = vec!["Привет; мир".to_owned(), "Ёж".to_owned()];
        let encoded = encode_record(&values, &options).unwrap();
        assert_ne!(encoded, values.join(";").into_bytes());
        assert_eq!(decode_record(&encoded, &options).unwrap(), values);
        assert!(encode_record(&["emoji 🐈".to_owned()], &options).is_err());
    }

    #[test]
    fn hard_limits_apply_to_both_input_and_escaped_output() {
        let options = CsvOptions {
            max_record_bytes: 4,
            ..utf8()
        };
        assert!(decode_record(b"12345", &options).is_err());
        assert!(encode_record(&["a,b".to_owned()], &options).is_err());
        assert_eq!(
            encode_record(&["1234".to_owned()], &options).unwrap(),
            b"1234"
        );
        let record = vec![b','; MAX_FIELDS];
        assert!(decode_record(&record, &utf8()).is_err());
        assert!(encode_record(&vec![String::new(); MAX_FIELDS + 1], &utf8()).is_err());
    }

    #[test]
    fn codec_matches_independent_csv_implementation() {
        let alphabet = ['a', 'Ж', 'é', ',', '"', '\r', '\n', '\t', ' '];
        let mut seed = 0x9e37_79b9_u64;
        for example in 0..200 {
            let mut fields = Vec::new();
            for column in 0..(2 + example % 7) {
                let mut value = String::new();
                for _ in 0..((example + column * 3) % 31) {
                    seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                    value.push(alphabet[(seed >> 32) as usize % alphabet.len()]);
                }
                fields.push(value);
            }
            let mut ours = encode_record(&fields, &utf8()).unwrap();
            assert_eq!(decode_record(&ours, &utf8()).unwrap(), fields);
            ours.push(b'\n');
            let mut independent = ::csv::ReaderBuilder::new()
                .has_headers(false)
                .from_reader(ours.as_slice());
            let decoded = independent.records().next().unwrap().unwrap();
            assert_eq!(
                decoded.iter().collect::<Vec<_>>(),
                fields.iter().map(String::as_str).collect::<Vec<_>>()
            );

            let mut writer = ::csv::WriterBuilder::new().from_writer(Vec::new());
            writer.write_record(&fields).unwrap();
            let encoded = writer.into_inner().unwrap();
            assert_eq!(
                decode_record(&encoded[..encoded.len() - 1], &utf8()).unwrap(),
                fields
            );
        }
    }
}
