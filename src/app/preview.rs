//! Bounded in-memory sample loader and cancellable parser for Screen 1.
//! Reads up to 4 MiB once without opening a `Source`, reserving engine memory,
//! building `rows.nav` or creating any cache directory.

use super::PREVIEW_CHARS;
use anyhow::Result;
use exeditor::csv::{decode_record_at, scan_one_record, UTF8_BOM};
use exeditor::storage::{CsvDialect, CsvOptions, Encoding};
use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Upper bound of source bytes read once into RAM for Screen 1 preview.
pub(super) const MAX_PREVIEW_BYTES: usize = 4 * 1024 * 1024;
/// Maximum diagnostics kept from the read preview fragment.
pub(super) const MAX_DIAGNOSTICS: usize = 100;
/// Cap retained decoded preview cell bytes so total preview RAM stays <= 16 MiB.
const MAX_PREVIEW_TEXT_BYTES: usize = 6 * 1024 * 1024;
/// Cap line index entries in raw mode so index RAM stays <= ~1.6 MiB.
const MAX_RAW_LINES: usize = 200_000;
const MAX_PRELIM_SQL_TABLES: usize = 512;

/// Immutable raw prefix loaded once per Screen 1 session.
#[derive(Clone)]
pub(super) struct SampleBuffer {
    pub file_len: u64,
    pub bytes: Arc<[u8]>,
    pub truncated_by_bytes: bool,
    pub is_sql: bool,
}

impl SampleBuffer {
    /// Read at most `MAX_PREVIEW_BYTES` via ordinary buffered I/O (no `Source`).
    pub fn load(path: PathBuf, cancel: &AtomicBool) -> Result<Self> {
        let is_sql = path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("sql"));
        let mut file = File::open(&path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            anyhow::bail!("Можно открыть только обычный файл");
        }
        let file_len = meta.len();
        let cap = file_len.min(MAX_PREVIEW_BYTES as u64) as usize;
        let mut data = Vec::with_capacity(cap.min(64 * 1024));
        let mut chunk = [0u8; 64 * 1024];
        while data.len() < cap {
            if cancel.load(Ordering::Relaxed) {
                anyhow::bail!("Предпросмотр отменён");
            }
            let want = (cap - data.len()).min(chunk.len());
            let read = file.read(&mut chunk[..want])?;
            if read == 0 {
                break;
            }
            data.extend_from_slice(&chunk[..read]);
        }
        let truncated_by_bytes = (data.len() as u64) < file_len;
        Ok(Self {
            file_len,
            bytes: Arc::from(data),
            truncated_by_bytes,
            is_sql,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DiagnosticKind {
    /// Record cut off solely because the preview stopped at 4 MiB or N rows.
    PreviewLimit,
    /// Actual syntax, quote or encoding problem detected in the fragment.
    Error,
}

#[derive(Clone, Debug)]
pub(super) struct ParseDiagnostic {
    pub kind: DiagnosticKind,
    pub line: u64,
    pub offset: u64,
    pub message: String,
}

#[derive(Clone, Debug)]
pub(super) struct PreviewRow {
    pub number: u64,
    pub cells: Vec<String>,
    pub truncated: Vec<bool>,
    pub col_count: usize,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ParseRequest {
    pub generation: u64,
    pub delimiter: u8,
    pub encoding: Encoding,
    pub dialect: CsvDialect,
    pub no_headers: bool,
    pub row_limit: usize,
}

/// Result of parsing the in-memory `SampleBuffer` with one option set.
pub(super) struct PreviewData {
    pub generation: u64,
    pub headings: Vec<String>,
    pub rows: Vec<PreviewRow>,
    pub max_cols: usize,
    pub header_cols: usize,
    pub diagnostics: Vec<ParseDiagnostic>,
    pub raw_lines: Vec<(u32, u32)>,
    pub raw_truncated_lines: bool,
    pub truncated_by_rows: bool,
    pub truncated_by_bytes: bool,
    pub quote_errors: usize,
    pub encoding_errors: usize,
    pub sql_tables: Vec<String>,
    pub total_errors: usize,
}

fn clip_preview(value: &str) -> (String, bool) {
    let mut chars = value.chars();
    let out: String = chars.by_ref().take(PREVIEW_CHARS).collect();
    let truncated = chars.next().is_some();
    (out.replace(['\r', '\n'], " ↵ "), truncated)
}

fn clip_message(msg: &str) -> String {
    let mut it = msg.chars();
    let mut out: String = it.by_ref().take(260).collect();
    if it.next().is_some() {
        out.push('…');
    }
    out
}

/// Parse bytes with lossy display fallback ONLY for Screen 1 preview rendering.
fn decode_lossy_with_flag(bytes: &[u8], encoding: Encoding) -> (String, bool) {
    match encoding {
        Encoding::Utf8 => match std::str::from_utf8(bytes) {
            Ok(s) => (s.to_owned(), false),
            Err(_) => (String::from_utf8_lossy(bytes).into_owned(), true),
        },
        Encoding::Windows1251 => {
            let (cow, had_errors) = encoding_rs::WINDOWS_1251.decode_without_bom_handling(bytes);
            (cow.into_owned(), had_errors)
        }
    }
}

/// Split raw bytes into line spans `(start, end)` (including trailing `\n` when present).
fn index_raw_lines(bytes: &[u8]) -> (Vec<(u32, u32)>, bool) {
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut truncated = false;
    for pos in memchr::memchr_iter(b'\n', bytes) {
        if lines.len() >= MAX_RAW_LINES {
            truncated = true;
            break;
        }
        lines.push((start as u32, (pos + 1) as u32));
        start = pos + 1;
    }
    if !truncated && start < bytes.len() {
        if lines.len() < MAX_RAW_LINES {
            lines.push((start as u32, bytes.len() as u32));
        } else {
            truncated = true;
        }
    }
    (lines, truncated)
}

/// Format a raw byte slice for display only, replacing control bytes and invalid sequences.
/// Literal `\u0000` ASCII sequences remain completely untouched. Source bytes are never modified.
pub(super) fn format_raw_line(slice: &[u8], encoding: Encoding) -> (String, bool) {
    let mut out = String::with_capacity(slice.len().min(4096));
    let mut had_invalid = false;
    match encoding {
        Encoding::Utf8 => {
            let mut rest = slice;
            while !rest.is_empty() {
                match std::str::from_utf8(rest) {
                    Ok(valid) => {
                        push_display_chars(valid, &mut out);
                        break;
                    }
                    Err(err) => {
                        let ok = err.valid_up_to();
                        if ok > 0 {
                            let valid = std::str::from_utf8(&rest[..ok]).expect("valid prefix");
                            push_display_chars(valid, &mut out);
                        }
                        out.push('?');
                        had_invalid = true;
                        let skip = err.error_len().unwrap_or(rest.len() - ok).max(1);
                        rest = &rest[ok + skip..];
                    }
                }
            }
        }
        Encoding::Windows1251 => {
            let (decoded, err) = encoding_rs::WINDOWS_1251.decode_without_bom_handling(slice);
            had_invalid = err;
            push_display_chars(&decoded, &mut out);
        }
    }
    (out, had_invalid)
}

fn push_display_chars(text: &str, out: &mut String) {
    // Cap per-line rendered chars so a single 4 MiB line cannot stall egui layout.
    // ASCII/Latin-1 markers avoid missing-glyph boxes in built-in fonts.
    const MAX_LINE_CHARS: usize = 4096;
    for (count, ch) in (out.chars().count()..).zip(text.chars()) {
        if count >= MAX_LINE_CHARS {
            out.push_str("...");
            return;
        }
        match ch {
            '\0' => out.push_str("NUL"),
            '\t' => out.push('»'),
            '\r' => out.push_str("CR"),
            '\n' => out.push_str("LF"),
            c => out.push(c),
        }
    }
}

/// Lightweight preliminary scanner for `CREATE TABLE` and `INSERT INTO` in the sample.
fn scan_sql_tables(bytes: &[u8], encoding: Encoding) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut tables = Vec::new();
    let mut i = 0usize;
    let bytes = if encoding == Encoding::Utf8 {
        bytes.strip_prefix(UTF8_BOM).unwrap_or(bytes)
    } else {
        bytes
    };

    let skip_ws_and_comments = |pos: &mut usize| {
        while *pos < bytes.len() {
            match bytes[*pos] {
                b' ' | b'\t' | b'\r' | b'\n' => *pos += 1,
                b'-' if bytes.get(*pos + 1) == Some(&b'-') => {
                    *pos += 2;
                    *pos +=
                        memchr::memchr(b'\n', &bytes[*pos..]).map_or(bytes.len() - *pos, |n| n + 1);
                }
                b'#' => {
                    *pos += 1;
                    *pos +=
                        memchr::memchr(b'\n', &bytes[*pos..]).map_or(bytes.len() - *pos, |n| n + 1);
                }
                b'/' if bytes.get(*pos + 1) == Some(&b'*') => {
                    *pos += 2;
                    while *pos + 1 < bytes.len() {
                        if bytes[*pos] == b'*' && bytes[*pos + 1] == b'/' {
                            *pos += 2;
                            break;
                        }
                        *pos += 1;
                    }
                }
                _ => break,
            }
        }
    };

    let read_word = |pos: &mut usize| -> Option<&[u8]> {
        let start = *pos;
        while *pos < bytes.len() && (bytes[*pos].is_ascii_alphanumeric() || bytes[*pos] == b'_') {
            *pos += 1;
        }
        (*pos > start).then_some(&bytes[start..*pos])
    };

    let read_ident = |pos: &mut usize| -> Option<String> {
        skip_ws_and_comments(pos);
        if *pos >= bytes.len() {
            return None;
        }
        let read_part = |pos: &mut usize| -> Option<Vec<u8>> {
            let b = *bytes.get(*pos)?;
            if matches!(b, b'`' | b'"' | b'[') {
                let close = if b == b'[' { b']' } else { b };
                *pos += 1;
                let mut part = Vec::new();
                while *pos < bytes.len() {
                    let cur = bytes[*pos];
                    *pos += 1;
                    if cur == close {
                        if bytes.get(*pos) == Some(&close) {
                            part.push(close);
                            *pos += 1;
                        } else {
                            return Some(part);
                        }
                    } else {
                        part.push(cur);
                    }
                }
                None
            } else {
                read_word(pos).map(|w| w.to_vec())
            }
        };
        let mut raw = read_part(pos)?;
        loop {
            let save = *pos;
            skip_ws_and_comments(pos);
            if bytes.get(*pos) == Some(&b'.') {
                *pos += 1;
                skip_ws_and_comments(pos);
                if let Some(next) = read_part(pos) {
                    raw.push(b'.');
                    raw.extend_from_slice(&next);
                    continue;
                }
            }
            *pos = save;
            break;
        }
        let (name, _) = decode_lossy_with_flag(&raw, encoding);
        (!name.is_empty()).then_some(name)
    };

    while i < bytes.len() && tables.len() < MAX_PRELIM_SQL_TABLES {
        skip_ws_and_comments(&mut i);
        if i >= bytes.len() {
            break;
        }
        match bytes[i] {
            b'\'' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i = (i + 2).min(bytes.len());
                    } else if bytes[i] == b'\'' {
                        i += 1;
                        if bytes.get(i) == Some(&b'\'') {
                            i += 1;
                        } else {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                if let Some(word) = read_word(&mut i) {
                    let is_create_table = if word.eq_ignore_ascii_case(b"CREATE") {
                        skip_ws_and_comments(&mut i);
                        let Some(next) = read_word(&mut i) else {
                            continue;
                        };
                        if next.eq_ignore_ascii_case(b"TABLE") {
                            true
                        } else if next.eq_ignore_ascii_case(b"TEMPORARY") {
                            skip_ws_and_comments(&mut i);
                            read_word(&mut i).is_some_and(|w| w.eq_ignore_ascii_case(b"TABLE"))
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if is_create_table {
                        let mut save = i;
                        skip_ws_and_comments(&mut save);
                        if let Some(w) = read_word(&mut save) {
                            if w.eq_ignore_ascii_case(b"IF") {
                                skip_ws_and_comments(&mut save);
                                if read_word(&mut save)
                                    .is_some_and(|k| k.eq_ignore_ascii_case(b"NOT"))
                                {
                                    skip_ws_and_comments(&mut save);
                                    if read_word(&mut save)
                                        .is_some_and(|k| k.eq_ignore_ascii_case(b"EXISTS"))
                                    {
                                        i = save;
                                    }
                                }
                            }
                        }
                        if let Some(name) = read_ident(&mut i) {
                            if !name.eq_ignore_ascii_case("IF")
                                && !name.eq_ignore_ascii_case("EXISTS")
                                && seen.insert(name.to_lowercase())
                            {
                                tables.push(name);
                            }
                        }
                    } else if word.eq_ignore_ascii_case(b"INSERT") {
                        skip_ws_and_comments(&mut i);
                        let save = i;
                        let next = read_word(&mut i);
                        let has_into = if next.is_some_and(|w| w.eq_ignore_ascii_case(b"INTO")) {
                            true
                        } else if next.is_some_and(|w| {
                            w.eq_ignore_ascii_case(b"IGNORE")
                                || w.eq_ignore_ascii_case(b"OR")
                                || w.eq_ignore_ascii_case(b"LOW_PRIORITY")
                                || w.eq_ignore_ascii_case(b"DELAYED")
                                || w.eq_ignore_ascii_case(b"HIGH_PRIORITY")
                        }) {
                            let mut found = false;
                            for _ in 0..3 {
                                skip_ws_and_comments(&mut i);
                                let Some(w) = read_word(&mut i) else { break };
                                if w.eq_ignore_ascii_case(b"INTO") {
                                    found = true;
                                    break;
                                }
                            }
                            found
                        } else {
                            i = save;
                            false
                        };
                        if has_into {
                            if let Some(name) = read_ident(&mut i) {
                                if seen.insert(name.to_lowercase()) {
                                    tables.push(name);
                                }
                            }
                        }
                    }
                }
            }
            _ => i += 1,
        }
    }
    tables
}

/// Split a raw CSV line lossily by delimiter solely for error-recovery preview.
fn split_preview_lossy(payload: &[u8], options: &CsvOptions) -> (Vec<String>, bool) {
    let mut fields = Vec::new();
    let mut cursor = 0usize;
    let mut had_enc_error = false;
    loop {
        if fields.len() >= exeditor::csv::MAX_FIELDS {
            break;
        }
        let end = memchr::memchr(options.delimiter, &payload[cursor..])
            .map_or(payload.len(), |n| cursor + n);
        let (cell, bad) = decode_lossy_with_flag(&payload[cursor..end], options.encoding);
        had_enc_error |= bad;
        fields.push(cell);
        if end == payload.len() {
            break;
        }
        cursor = end + 1;
    }
    (fields, had_enc_error)
}

/// Parse the in-RAM sample buffer with cancellation support. Never reads the disk.
pub(super) fn parse_sample(
    sample: &SampleBuffer,
    req: ParseRequest,
    cancel: &AtomicBool,
) -> Result<PreviewData> {
    let bytes = sample.bytes.as_ref();
    let (raw_lines, raw_truncated_lines) = index_raw_lines(bytes);
    let mut data = PreviewData {
        generation: req.generation,
        headings: Vec::new(),
        rows: Vec::new(),
        max_cols: 0,
        header_cols: 0,
        diagnostics: Vec::new(),
        raw_lines,
        raw_truncated_lines,
        truncated_by_rows: false,
        truncated_by_bytes: sample.truncated_by_bytes,
        quote_errors: 0,
        encoding_errors: 0,
        sql_tables: Vec::new(),
        total_errors: 0,
    };

    if sample.is_sql {
        // Count invalid UTF-8 / Windows-1251 bytes in raw lines (bounded check).
        for (line_idx, &(start, end)) in data.raw_lines.iter().take(req.row_limit).enumerate() {
            if cancel.load(Ordering::Relaxed) {
                anyhow::bail!("Отменено");
            }
            let (_, bad) = format_raw_line(&bytes[start as usize..end as usize], req.encoding);
            if bad {
                data.encoding_errors += 1;
                if data.diagnostics.len() < MAX_DIAGNOSTICS {
                    data.diagnostics.push(ParseDiagnostic {
                        kind: DiagnosticKind::Error,
                        line: (line_idx + 1) as u64,
                        offset: start as u64,
                        message: "Некорректная байтовая последовательность в выбранной кодировке"
                            .into(),
                    });
                }
            }
        }
        data.sql_tables = scan_sql_tables(bytes, req.encoding);
        data.total_errors = data.encoding_errors;
        return Ok(data);
    }

    let options = CsvOptions {
        delimiter: req.delimiter,
        encoding: req.encoding,
        dialect: req.dialect,
        ..CsvOptions::default()
    };

    let mut pos = 0usize;
    let mut line = 1u64;
    let mut logical_row = 0u64;
    let mut retained_bytes = 0usize;
    let eof = !sample.truncated_by_bytes;
    let row_cap = req.row_limit.clamp(1, super::profile::MAX_PREVIEW_LIMIT);
    let total_rows_wanted = row_cap + usize::from(!req.no_headers);

    while pos < bytes.len() && (logical_row as usize) < total_rows_wanted {
        if cancel.load(Ordering::Relaxed) {
            anyhow::bail!("Отменено");
        }
        let slice = &bytes[pos..];
        let (consumed, payload_len, scan_error) = match scan_one_record(
            slice, pos as u64, &options, eof,
        ) {
            Ok(Some(preview)) => (preview.consumed, preview.payload_len, None),
            Ok(None) => {
                // Reached end of the 4 MiB preview fragment before record terminator.
                if data.diagnostics.len() < MAX_DIAGNOSTICS {
                    data.diagnostics.push(ParseDiagnostic {
                        kind: DiagnosticKind::PreviewLimit,
                        line,
                        offset: pos as u64,
                        message: "Запись обрезана границей фрагмента предпросмотра (4 МиБ) — это не ошибка файла".into(),
                    });
                }
                data.truncated_by_bytes = true;
                break;
            }
            Err(err) => {
                // Real syntax/quote/length error: record it and recover to next LF.
                let msg = format!("{err:#}");
                data.quote_errors += 1;
                data.total_errors += 1;
                if data.diagnostics.len() < MAX_DIAGNOSTICS {
                    data.diagnostics.push(ParseDiagnostic {
                        kind: DiagnosticKind::Error,
                        line,
                        offset: pos as u64,
                        message: clip_message(&msg),
                    });
                }
                let next_lf = memchr::memchr(b'\n', slice);
                let consumed = next_lf.map_or(slice.len(), |n| n + 1);
                let payload_len = match next_lf {
                    Some(n) if n > 0 && slice[n - 1] == b'\r' => n - 1,
                    Some(n) => n,
                    None => slice.len(),
                };
                (consumed, payload_len, Some(msg))
            }
        };

        let raw_payload = &slice[..payload_len];
        let first_record = pos == 0;
        let payload = if first_record && options.encoding == Encoding::Utf8 {
            raw_payload.strip_prefix(UTF8_BOM).unwrap_or(raw_payload)
        } else {
            raw_payload
        };

        let decoded = if scan_error.is_none() {
            match decode_record_at(raw_payload, &options, first_record) {
                Ok(fields) => fields,
                Err(err) => {
                    let msg = format!("{err:#}");
                    if msg.contains("UTF-8") || msg.contains("Windows-1251") {
                        data.encoding_errors += 1;
                    } else {
                        data.quote_errors += 1;
                    }
                    data.total_errors += 1;
                    if data.diagnostics.len() < MAX_DIAGNOSTICS {
                        data.diagnostics.push(ParseDiagnostic {
                            kind: DiagnosticKind::Error,
                            line,
                            offset: pos as u64,
                            message: clip_message(&msg),
                        });
                    }
                    split_preview_lossy(payload, &options).0
                }
            }
        } else {
            let (fields, bad_enc) = split_preview_lossy(payload, &options);
            if bad_enc {
                data.encoding_errors += 1;
                data.total_errors += 1;
                if data.diagnostics.len() < MAX_DIAGNOSTICS {
                    data.diagnostics.push(ParseDiagnostic {
                        kind: DiagnosticKind::Error,
                        line,
                        offset: pos as u64,
                        message: "Некорректная кодировка в этой строке".into(),
                    });
                }
            }
            fields
        };

        let col_count = decoded.len();
        data.max_cols = data.max_cols.max(col_count);
        let is_header = !req.no_headers && logical_row == 0;
        if is_header {
            data.header_cols = col_count;
            data.headings = decoded
                .iter()
                .map(|s| {
                    let (p, _) = clip_preview(s);
                    retained_bytes = retained_bytes.saturating_add(p.len());
                    p
                })
                .collect();
        } else if retained_bytes < MAX_PREVIEW_TEXT_BYTES {
            let mut cells = Vec::with_capacity(decoded.len());
            let mut truncated = Vec::with_capacity(decoded.len());
            for value in &decoded {
                if retained_bytes >= MAX_PREVIEW_TEXT_BYTES {
                    truncated.push(true);
                    cells.push(String::new());
                    continue;
                }
                let (p, cut) = clip_preview(value);
                retained_bytes = retained_bytes.saturating_add(p.len());
                cells.push(p);
                truncated.push(cut);
            }
            data.rows.push(PreviewRow {
                number: logical_row + 1,
                cells,
                truncated,
                col_count,
            });
        } else {
            data.truncated_by_bytes = true;
            break;
        }

        let newlines = memchr::memchr_iter(b'\n', &slice[..consumed]).count() as u64;
        line += newlines;
        pos += consumed;
        logical_row += 1;
    }

    if pos < bytes.len() && (logical_row as usize) >= total_rows_wanted {
        data.truncated_by_rows = true;
        if data.diagnostics.len() < MAX_DIAGNOSTICS {
            data.diagnostics.push(ParseDiagnostic {
                kind: DiagnosticKind::PreviewLimit,
                line,
                offset: pos as u64,
                message: format!("Показано первых {row_cap} строк (лимит предпросмотра)"),
            });
        }
    }

    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_line_replaces_controls_and_invalid_utf8_without_touching_literal_escapes() {
        let raw = b"a\x00b\tc\\u0000\r\n\xFF";
        let (rendered, invalid) = format_raw_line(raw, Encoding::Utf8);
        assert!(invalid);
        assert_eq!(rendered, "aNULb»c\\u0000CRLF?");
        // Source slice stays byte-identical.
        assert_eq!(raw, b"a\x00b\tc\\u0000\r\n\xFF");
    }

    #[test]
    fn sample_loader_caps_bytes_and_parse_distinguishes_preview_limit_from_errors() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("big.csv");
        let line = b"a,b\n";
        let total = MAX_PREVIEW_BYTES + 128 * 1024;
        std::fs::write(&big, line.repeat(total / line.len())).unwrap();
        let cancel = AtomicBool::new(false);
        let sample = SampleBuffer::load(big, &cancel).unwrap();
        assert_eq!(sample.bytes.len(), MAX_PREVIEW_BYTES);
        assert!(sample.truncated_by_bytes);

        let data = parse_sample(
            &sample,
            ParseRequest {
                generation: 1,
                delimiter: b',',
                encoding: Encoding::Utf8,
                dialect: CsvDialect::Standard,
                no_headers: false,
                row_limit: 100,
            },
            &cancel,
        )
        .unwrap();
        assert_eq!(data.rows.len(), 100);
        assert!(data.truncated_by_rows);
        assert_eq!(data.total_errors, 0);
        assert!(data
            .diagnostics
            .iter()
            .any(|d| d.kind == DiagnosticKind::PreviewLimit));

        let sql_path = dir.path().join("dump.sql");
        std::fs::write(
            &sql_path,
            "CREATE TABLE IF NOT EXISTS `users` (id INT);\nINSERT INTO orders VALUES (1);\n",
        )
        .unwrap();
        let sql_sample = SampleBuffer::load(sql_path, &cancel).unwrap();
        let sql_data = parse_sample(
            &sql_sample,
            ParseRequest {
                generation: 2,
                delimiter: b',',
                encoding: Encoding::Utf8,
                dialect: CsvDialect::Standard,
                no_headers: false,
                row_limit: 100,
            },
            &cancel,
        )
        .unwrap();
        assert_eq!(sql_data.sql_tables, vec!["users", "orders"]);
    }
}
