use exeditor::{
    csv::{decode_record_at, encode_record},
    index::SparseIndex,
    storage::{CsvOptions, Source, WINDOW_BYTES},
};
use std::io::Write;

fn source(bytes: &[u8], options: CsvOptions) -> (tempfile::TempPath, std::sync::Arc<Source>) {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(bytes).unwrap();
    file.flush().unwrap();
    let path = file.into_temp_path();
    let source = Source::open(&path, options).unwrap();
    (path, source)
}

#[test]
fn logical_records_include_multiline_and_preserve_original_offsets() {
    let bytes = b"\xef\xbb\xbf\"head\",value\r\n1,\"line1\r\nline2\"\n2,\"a\"\"b\"\r\n3,last";
    let (_file, source) = source(bytes, CsvOptions::default());
    let mut reader = source.reader();
    assert_eq!(reader.mapped_bytes(), 0, "open must not touch input pages");
    let mut offset = 0;
    let mut rows = Vec::new();
    let mut raw = Vec::new();
    while let Some(record) = reader.next_record(offset).unwrap() {
        assert_eq!(record.offset, offset);
        rows.push(decode_record_at(&record.bytes, &source.options, offset == 0).unwrap());
        raw.extend_from_slice(&record.bytes);
        let terminator = record.next_offset - record.offset - record.bytes.len() as u64;
        match terminator {
            0 => {}
            1 => raw.push(b'\n'),
            2 => raw.extend_from_slice(b"\r\n"),
            other => panic!("unexpected terminator length {other}"),
        }
        offset = record.next_offset;
    }
    assert_eq!(
        rows,
        vec![
            vec!["head", "value"],
            vec!["1", "line1\r\nline2"],
            vec!["2", "a\"b"],
            vec!["3", "last"]
        ]
    );
    assert_eq!(raw, bytes);
}

#[test]
fn empty_file_blank_rows_and_no_phantom_trailing_row() {
    let (_file, empty) = source(b"", CsvOptions::default());
    assert!(empty.reader().next_record(0).unwrap().is_none());
    for (bytes, expected) in [(&b"\n"[..], 1), (&b"\r\n\n\r\n"[..], 3), (&b"a\n"[..], 1)] {
        let (_file, source) = source(bytes, CsvOptions::default());
        let mut reader = source.reader();
        let mut offset = 0;
        let mut rows = 0;
        while let Some(record) = reader.next_record(offset).unwrap() {
            rows += 1;
            offset = record.next_offset;
        }
        assert_eq!(rows, expected);
    }
}

#[test]
fn scanner_rejects_malformed_quotes_and_record_overflow() {
    for bytes in [
        &b"abc\"bad\n"[..],
        &b"\"unterminated\n"[..],
        &b"\"closed\" garbage\n"[..],
        &b"\"closed\"\r"[..],
    ] {
        let (_file, source) = source(bytes, CsvOptions::default());
        assert!(source.reader().next_record(0).is_err(), "{bytes:?}");
    }
    let options = CsvOptions {
        max_record_bytes: 4,
        ..Default::default()
    };
    for bytes in [
        &b"12345"[..],
        &b"12345\n"[..],
        &b"12345\r\n"[..],
        &b"\"12345\"\n"[..],
    ] {
        let (_file, source) = source(bytes, options.clone());
        assert!(source.reader().next_record(0).is_err());
    }
    for bytes in [&b"1234"[..], &b"1234\n"[..], &b"1234\r\n"[..]] {
        let (_file, source) = source(bytes, options.clone());
        assert_eq!(
            source.reader().next_record(0).unwrap().unwrap().bytes,
            b"1234"
        );
    }
}

#[test]
fn quoted_records_and_crlf_cross_mapping_boundary() {
    // Force a quoted record, doubled quote, and CRLF to cross the 8 MiB window.
    for suffix in [
        &b"\"x\"\"y\",z\r\n"[..],
        &b"\"x\",z\r\n"[..],
        &b"\"x\"\r\n"[..],
    ] {
        for boundary in 1..suffix.len() {
            let prefix_len = WINDOW_BYTES - boundary - 1;
            let mut bytes = vec![b'a'; prefix_len];
            bytes.push(b'\n');
            bytes.extend_from_slice(suffix);
            let (_file, source) = source(&bytes, CsvOptions::default());
            let mut reader = source.reader();
            let record = reader
                .next_record((prefix_len + 1) as u64)
                .unwrap()
                .unwrap();
            assert_eq!(record.bytes, &suffix[..suffix.len() - 2]);
            assert_eq!(record.next_offset, bytes.len() as u64);
            assert!(reader.mapped_bytes() <= WINDOW_BYTES);
        }
    }
}

#[test]
fn scanner_matches_independent_csv_reader_on_generated_records() {
    let options = CsvOptions::default();
    let mut file_bytes = b"\xef\xbb\xbf".to_vec();
    let mut expected = Vec::new();
    let alphabet = ['a', 'Б', ',', '"', '\n', '\r', ' ', '\t'];
    let mut seed = 123_u64;
    for row in 0..1000 {
        let mut fields = Vec::new();
        for column in 0..5 {
            let mut value = String::new();
            for _ in 0..((row + column) % 32) {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                value.push(alphabet[(seed >> 32) as usize % alphabet.len()]);
            }
            fields.push(value);
        }
        file_bytes.extend_from_slice(&encode_record(&fields, &options).unwrap());
        if row % 2 == 0 {
            file_bytes.extend_from_slice(b"\r\n");
        } else {
            file_bytes.push(b'\n');
        }
        expected.push(fields);
    }
    let (_file, source) = source(&file_bytes, options);
    let mut reader = source.reader();
    let mut offset = 0;
    let mut ours = Vec::new();
    let mut reusable = Vec::new();
    while let Some((start, next)) = reader.next_record_into(offset, &mut reusable).unwrap() {
        ours.push(decode_record_at(&reusable, &source.options, start == 0).unwrap());
        offset = next;
    }
    assert_eq!(ours, expected);
    let independent = ::csv::ReaderBuilder::new()
        .has_headers(false)
        .from_reader(file_bytes.as_slice())
        .records()
        .map(|r| r.unwrap().iter().map(str::to_owned).collect::<Vec<_>>())
        .collect::<Vec<_>>();
    assert_eq!(ours, independent);
}

#[test]
fn index_compacts_under_budget_and_keeps_contiguous_prefix() {
    let mut index = SparseIndex::new(3);
    index.observe(5, 50, 60);
    assert_eq!(index.rows(), 0);
    for row in 0..50_000 {
        index.observe(row, row * 10, (row + 1) * 10);
        assert!(index.memory_bytes() <= 3 * 16);
        let (anchor_row, offset) = index.anchor(row);
        assert!(anchor_row <= row);
        assert_eq!(offset, anchor_row * 10);
        assert!(row - anchor_row < index.stride());
    }
    assert_eq!(index.rows(), 50_000);
    assert_eq!(index.scanned_bytes(), 500_000);
    assert!(index.stride() > 256);
    index.observe(12, 120, 130);
    assert_eq!(index.rows(), 50_000);
    index.finish();
    assert!(index.complete());
}

#[cfg(unix)]
#[test]
fn external_modification_is_detected_before_new_mapping() {
    let (file, source) = source(b"a,b\n", CsvOptions::default());
    std::fs::write(&file, b"").unwrap();
    assert!(source.validate().is_err());
    assert!(source.reader().next_record(0).is_err());
}
