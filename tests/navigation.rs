//! End-to-end tests for navigation through the same workers used by the GUI.
use exeditor::{
    csv::decode_record_at,
    delta::DeltaBuffer,
    index::{NavigationStatus, SparseIndex},
    jobs::{
        run_export, run_index, run_search, IoMode, JobControl, JobProgress, SearchQuery,
        SearchState,
    },
    records::{RecordCursor, RecordSource, RowPosition},
    storage::{CsvOptions, Encoding, Source, WINDOW_BYTES},
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

fn build(source: &Arc<Source>) -> SparseIndex {
    let index = Arc::new(RwLock::new(SparseIndex::open(source)));
    if index.read().unwrap().needs_index_job() {
        run_index(
            source.clone(),
            index.clone(),
            Arc::new(JobControl::new(IoMode::Fast)),
            Arc::new(Mutex::new(JobProgress::default())),
        )
        .unwrap();
    }
    Arc::try_unwrap(index).unwrap().into_inner().unwrap()
}

fn sidecar(dir: &Path) -> PathBuf {
    let mut entries = fs::read_dir(dir.join(".exeditor")).unwrap();
    let nav = entries.next().unwrap().unwrap().path().join("rows.nav");
    assert!(entries.next().is_none());
    nav
}

fn assert_hit(index: &SparseIndex) {
    assert!(matches!(
        index.navigation(),
        NavigationStatus::NativeHit | NavigationStatus::DigestHit
    ));
    assert!(index.complete());
    assert!(!index.needs_index_job());
}

#[test]
fn empty_small_and_exact_stride_files_round_trip() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("данные.csv");
    for rows in [0_u64, 1, 255, 256, 257, 512, 513] {
        let data = "a,b\n".repeat(rows as usize);
        fs::write(&path, data.as_bytes()).unwrap();
        let source = Source::open(&path, CsvOptions::default()).unwrap();
        assert_eq!(build(&source).navigation(), NavigationStatus::Saved);
        drop(source);
        let reopened = Source::open(&path, CsvOptions::default()).unwrap();
        let index = build(&reopened);
        assert_hit(&index);
        assert_eq!(index.rows(), rows);
        assert_eq!(index.scanned_bytes(), rows * 4);
        for row in 0..rows {
            let anchor = row / 256 * 256;
            assert_eq!(index.anchor(row), (anchor, anchor * 4));
        }
    }
}

#[test]
fn corrupt_or_truncated_sidecar_is_replaced_and_options_are_isolated() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("items.csv");
    fs::write(&path, "a,b\n".repeat(800)).unwrap();
    let source = Source::open(&path, CsvOptions::default()).unwrap();
    build(&source);
    let nav = sidecar(temp.path());
    let original = fs::read(&nav).unwrap();
    let mut damaged = original.clone();
    damaged[90] ^= 0x40;
    for bytes in [
        &[][..],
        &original[..21],
        &original[..original.len() - 1],
        &damaged,
    ] {
        fs::write(&nav, bytes).unwrap();
        let index = build(&source);
        assert_eq!(index.navigation(), NavigationStatus::Saved);
        assert_eq!(fs::read(&nav).unwrap(), original);
    }
    for options in [
        CsvOptions {
            delimiter: b';',
            ..Default::default()
        },
        CsvOptions {
            encoding: Encoding::Windows1251,
            ..Default::default()
        },
        CsvOptions {
            max_record_bytes: 4096,
            ..Default::default()
        },
    ] {
        let different = Source::open(&path, options).unwrap();
        assert_eq!(build(&different).navigation(), NavigationStatus::Saved);
    }
    assert_hit(&build(&source));
}

#[test]
fn same_size_same_mtime_rewrite_or_replacement_invalidates_offsets() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("input.csv");
    let original = "a\nb\n".repeat(1000);
    let edited = "a\nb\n".repeat(500) + &"abc\n".repeat(500);
    fs::write(&path, &original).unwrap();
    let mtime = path.metadata().unwrap().modified().unwrap();
    let index = build(&Source::open(&path, CsvOptions::default()).unwrap());
    assert_eq!(index.rows(), 2000);
    for (replace, bytes, rows) in [(false, &edited, 1500), (true, &original, 2000)] {
        if replace {
            fs::rename(&path, temp.path().join("previous.csv")).unwrap();
        }
        fs::write(&path, bytes).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        assert_eq!(path.metadata().unwrap().len(), original.len() as u64);
        let current = Source::open(&path, CsvOptions::default()).unwrap();
        let rebuilt = build(&current);
        assert_eq!(rebuilt.navigation(), NavigationStatus::Saved);
        assert_eq!(rebuilt.rows(), rows);
        assert_hit(&build(&current));
    }
}

#[test]
fn cancelled_and_invalid_scans_do_not_publish_partial_maps() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("input.csv");
    for cancelled in [true, false] {
        let mut data = "a,b\n".repeat(5000);
        if !cancelled {
            data.push_str("\"unterminated");
        }
        fs::write(&path, data).unwrap();
        let source = Source::open(&path, CsvOptions::default()).unwrap();
        let index = Arc::new(RwLock::new(SparseIndex::open(&source)));
        let control = Arc::new(JobControl::new(IoMode::Fast));
        if cancelled {
            control.cancel();
        }
        assert!(run_index(source, index.clone(), control, Arc::default()).is_err());
        assert!(!index.read().unwrap().complete());
        assert!(!temp.path().join(".exeditor").exists());
    }
}

#[test]
fn unavailable_cache_directory_preserves_in_memory_navigation() {
    let temp = tempfile::tempdir().unwrap();
    fs::write(temp.path().join(".exeditor"), b"reserved").unwrap();
    let path = temp.path().join("input.csv");
    fs::write(&path, "a,b\n".repeat(1024)).unwrap();
    let index = build(&Source::open(&path, CsvOptions::default()).unwrap());
    assert_eq!(index.navigation(), NavigationStatus::Unavailable);
    assert_eq!(index.anchor(999), (768, 3072));
    assert!(index.complete());
    assert_eq!(
        fs::read(temp.path().join(".exeditor")).unwrap(),
        b"reserved"
    );
}

fn encode(text: &str, encoding: Encoding) -> Vec<u8> {
    match encoding {
        Encoding::Utf8 => text.as_bytes().to_vec(),
        Encoding::Windows1251 => {
            let (bytes, _, errors) = encoding_rs::WINDOWS_1251.encode(text);
            assert!(!errors);
            bytes.into_owned()
        }
    }
}

/// Put the escaped quote of row 65,536 exactly across an 8 MiB mapping boundary.
fn fixture(encoding: Encoding) -> Vec<u8> {
    let mut data = Vec::new();
    if encoding == Encoding::Utf8 {
        data.extend_from_slice(b"\xef\xbb\xbf");
    }
    for row in 0..65_535 {
        let note = if row % 997 == 0 {
            "Найдено"
        } else {
            "Омск"
        };
        data.extend(encode(
            &format!("{row};\"{note}; \"\"текст\"\"\r\nстрока\"\n"),
            encoding,
        ));
    }
    data.resize(WINDOW_BYTES - 6, b'x');
    data.extend_from_slice(b";z\n");
    data.extend(encode(
        "\"x\"\"y\";\"Казань\nОмск\"\r\n65537;Найдено",
        encoding,
    ));
    data
}

#[test]
fn search_finishes_map_and_matches_independent_reader_across_windows_and_groups() {
    for encoding in [Encoding::Utf8, Encoding::Windows1251] {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("данные.csv");
        let data = fixture(encoding);
        fs::write(&path, &data).unwrap();
        let options = CsvOptions {
            encoding,
            delimiter: b';',
            ..Default::default()
        };
        let source = Source::open(&path, options.clone()).unwrap();
        let index = Arc::new(RwLock::new(SparseIndex::open(&source)));
        let mut delta = DeltaBuffer::new(4096, 4096);
        delta
            .set(0, 1, "Найдено; \"текст\"\r\nстрока", "замена".into())
            .unwrap();
        delta
            .set(65_536, 1, "Казань\nОмск", "Найдено".into())
            .unwrap();
        let state = Arc::new(Mutex::new(SearchState::default()));
        run_search(
            source.clone(),
            index.clone(),
            delta.snapshot(),
            SearchQuery {
                text: "Найдено".into(),
                column: Some(1),
                case_sensitive: true,
            },
            1000,
            Arc::new(JobControl::new(IoMode::Fast)),
            state.clone(),
        )
        .unwrap();
        assert_eq!(index.read().unwrap().navigation(), NavigationStatus::Saved);
        drop(source);
        let source = Source::open(&path, options).unwrap();
        let restored = build(&source);
        assert_hit(&restored);
        let mut reader = source.reader();
        let mut reference = csv::ReaderBuilder::new()
            .has_headers(false)
            .delimiter(b';')
            .from_reader(data.as_slice());
        let mut hits = Vec::new();
        let mut count = 0_u64;
        let needle = encode("Найдено", encoding);
        for record in reference.byte_records() {
            let record = record.unwrap();
            let original = &record[1];
            let matches = match count {
                0 => false,
                65_536 => true,
                _ => original.windows(needle.len()).any(|part| part == needle),
            };
            if matches {
                hits.push(count);
            }
            if count.is_multiple_of(256) {
                let (row, offset) = restored.anchor(count);
                assert_eq!(row, count);
                assert_eq!(offset, record.position().unwrap().byte());
                let raw = reader.next_record(offset).unwrap().unwrap();
                let fields = decode_record_at(&raw.bytes, &source.options, row == 0).unwrap();
                assert_eq!(fields.len(), record.len());
                for (field, expected) in fields.iter().zip(record.iter()) {
                    assert_eq!(encode(field, encoding), expected);
                }
            }
            count += 1;
        }
        assert_eq!(count, 65_538);
        assert_eq!(restored.rows(), count);
        let state = state.lock().unwrap();
        assert_eq!(state.hits.iter().map(|h| h.row).collect::<Vec<_>>(), hits);
        assert_eq!(state.progress.matches, hits.len() as u64);
    }
}

const CHUNK_BYTES: usize = 256 * 1024;

fn reference_rows(data: &[u8], options: &CsvOptions) -> Vec<(RowPosition, u64, Vec<String>)> {
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .delimiter(options.delimiter)
        .from_reader(data);
    let mut rows = Vec::new();
    let mut fields = csv::ByteRecord::new();
    let mut offset = 0;
    while reader.read_byte_record(&mut fields).unwrap() {
        let end = reader.position().byte() as usize;
        // csv-core can report a CRLF record before consuming its LF.
        let next = if end > 0 && data[end - 1] == b'\r' && data.get(end) == Some(&b'\n') {
            end + 1
        } else {
            end
        } as u64;
        let decoded = fields
            .iter()
            .map(|field| match options.encoding {
                Encoding::Utf8 => std::str::from_utf8(field).unwrap().to_owned(),
                Encoding::Windows1251 => encoding_rs::WINDOWS_1251
                    .decode_without_bom_handling_and_without_replacement(field)
                    .unwrap()
                    .into_owned(),
            })
            .collect();
        rows.push((
            RowPosition {
                row: rows.len() as u64,
                offset,
            },
            next,
            decoded,
        ));
        offset = next;
    }
    assert_eq!(offset, data.len() as u64);
    rows
}

#[test]
fn parallel_search_and_borrowed_cursor_match_reference_at_chunk_and_mmap_cuts() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("edges.csv");
    let cuts = [
        ("before opening quote", "", ",", "\"two\nlines\",\r\n"),
        ("after opening quote", "", ",\"", "two\nlines\",\r\n"),
        ("between escaped quotes", "\"", "\"", "\"two\nlines\",\n"),
        ("before closing quote", "\"", "", "\",\r\n"),
        ("after closing quote", "\"", "\"", ",\r\n"),
        ("between CR and LF", "\"", "\"\r", "\n"),
        ("inside multiline field", "\"a\r\n", "\n", "two\nlines\",\n"),
    ];
    for (encoding, bom) in [
        (Encoding::Utf8, false),
        (Encoding::Utf8, true),
        (Encoding::Windows1251, false),
    ] {
        for boundary in [CHUNK_BYTES, WINDOW_BYTES] {
            let mut cases = cuts
                .iter()
                .map(|&(label, start, left, right)| {
                    (
                        label,
                        start.as_bytes().to_vec(),
                        left.as_bytes().to_vec(),
                        right.as_bytes().to_vec(),
                    )
                })
                .collect::<Vec<_>>();
            if encoding == Encoding::Utf8 {
                let cyrillic = "Ж".as_bytes();
                let right = [&cyrillic[1..], b"\nend\",\n"].concat();
                cases.push((
                    "inside UTF-8 scalar",
                    b"\"".to_vec(),
                    cyrillic[..1].into(),
                    right,
                ));
            }
            for (cut, start, left, right) in cases {
                let mut data = Vec::new();
                if bom {
                    data.extend_from_slice(b"\xef\xbb\xbf");
                }
                data.extend_from_slice(b"\"head\",tag\r\nold,hit\n");
                let row_start = data.len();
                let edge = if boundary == CHUNK_BYTES {
                    // The framer first returns the prefix above, then reads a chunk from here.
                    row_start + CHUNK_BYTES
                } else {
                    WINDOW_BYTES
                };
                data.extend(start);
                data.resize(edge - left.len(), b'x');
                data.extend(left);
                assert_eq!(data.len(), edge);
                if cut == "inside multiline field" {
                    for _ in 0..3 {
                        data.resize(data.len() + CHUNK_BYTES - 1, b'y');
                        data.push(b'\n');
                    }
                }
                data.extend(right);
                let final_row = if encoding == Encoding::Utf8 {
                    "\u{feff}Москва,последняя"
                } else {
                    "Москва,последняя"
                };
                data.extend(encode(final_row, encoding));
                fs::write(&path, &data).unwrap();
                let options = CsvOptions {
                    encoding,
                    max_record_bytes: if cut == "between CR and LF" {
                        edge - row_start - 1
                    } else {
                        WINDOW_BYTES + 4 * CHUNK_BYTES
                    },
                    ..Default::default()
                };
                let reference = reference_rows(&data, &options);
                assert_eq!(reference.len(), 4, "{cut}, {edge}, {encoding:?}");
                let source = Source::open(&path, options).unwrap();
                let mut cursor = source.cursor();
                let state = Arc::new(Mutex::new(SearchState::default()));
                run_search(
                    source.clone(),
                    Arc::new(RwLock::new(SparseIndex::new(4))),
                    Default::default(),
                    SearchQuery {
                        text: String::new(),
                        column: None,
                        case_sensitive: true,
                    },
                    reference.len(),
                    Arc::new(JobControl::new(IoMode::Fast)),
                    state.clone(),
                )
                .unwrap_or_else(|error| panic!("{cut}, {edge}, {encoding:?}: {error:#}"));
                let state = state.lock().unwrap();
                assert_eq!(state.progress.matches, 4);
                assert_eq!(state.hits.len(), reference.len());
                let mut next = 0;
                for (hit, (pos, expected_next, fields)) in state.hits.iter().zip(reference) {
                    assert_eq!(*hit, pos, "{cut}, {edge}, {encoding:?}");
                    let record = cursor.read_at(next).unwrap().unwrap();
                    assert_eq!(
                        (record.offset, record.next_offset),
                        (pos.offset, expected_next)
                    );
                    assert_eq!(source.decode(record).unwrap(), fields);
                    next = record.next_offset;
                }
                assert_eq!(next, source.end_offset());
                assert!(cursor.read_at(next).unwrap().is_none());
            }
        }
    }
}

#[test]
fn parallel_search_keeps_blank_rows_and_enforces_csv_limits() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("limits.csv");
    let mut prefix = b"a\tb\nc\td\r\n".repeat(CHUNK_BYTES / 9);
    prefix.extend_from_slice(b"\r\n\n\t\t\n");
    let records = [
        (b"\"123456\"\r\n".as_slice(), None),
        (b"12345678".as_slice(), None),
        (b"123456789\n".as_slice(), Some("превышает лимит")),
        (b"\"12345\n".as_slice(), Some("Незакрытая кавычка")),
        (b"\"a\"bad\n".as_slice(), Some("Недопустимый символ")),
        (b"a\"b\n".as_slice(), Some("Кавычка внутри")),
        (b"a\t\xd0\n".as_slice(), Some("Некорректный UTF-8")),
    ];
    for (last, expected_error) in records {
        fs::write(&path, [&prefix, last].concat()).unwrap();
        let source = Source::open(
            &path,
            CsvOptions {
                delimiter: b'\t',
                max_record_bytes: 8,
                ..Default::default()
            },
        )
        .unwrap();
        let index = Arc::new(RwLock::new(SparseIndex::open(&source)));
        let state = Arc::new(Mutex::new(SearchState::default()));
        let result = run_search(
            source.clone(),
            index.clone(),
            Default::default(),
            SearchQuery {
                text: String::new(),
                column: None,
                case_sensitive: true,
            },
            usize::MAX,
            Arc::new(JobControl::new(IoMode::Fast)),
            state.clone(),
        );
        if let Some(expected) = expected_error {
            let error = result.unwrap_err();
            assert!(format!("{error:#}").contains(expected), "{error:#}");
            assert!(!index.read().unwrap().complete());
            assert!(state.lock().unwrap().progress.error.is_some());
            continue;
        }
        result.unwrap();
        let rows = (CHUNK_BYTES / 9) * 2;
        let state = state.lock().unwrap();
        assert_eq!(state.hits.len(), rows + 4);
        let blank_offset = prefix.len() as u64 - 6;
        let mut cursor = source.cursor();
        for (i, (offset, fields)) in [
            (blank_offset, vec![""]),
            (blank_offset + 2, vec![""]),
            (blank_offset + 3, vec!["", "", ""]),
        ]
        .into_iter()
        .enumerate()
        {
            assert_eq!(
                state.hits[rows + i],
                RowPosition {
                    row: (rows + i) as u64,
                    offset
                }
            );
            assert_eq!(
                source
                    .decode(cursor.read_at(offset).unwrap().unwrap())
                    .unwrap(),
                fields
            );
        }
        let last = cursor.read_at(prefix.len() as u64).unwrap().unwrap();
        assert_eq!(last.next_offset, source.end_offset());
        assert_eq!(last.bytes.len(), 8);
    }
}

#[test]
fn edited_boundary_rows_keep_their_positions_through_index_search_and_export() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("edits.csv");
    let width = 256;
    let boundary = CHUNK_BYTES / width;
    let count = 3 * boundary;
    let mut data = Vec::new();
    for row in 0..count {
        let value = match row {
            0 => "heading",
            r if r == boundary - 1 || r == boundary + 1 => "hit",
            r if r == 2 * boundary => "HIT",
            _ => "cold",
        };
        let line = format!("{row:04},{value},");
        data.extend_from_slice(line.as_bytes());
        let newline: &[u8] = if row + 1 == count {
            b""
        } else if row % 2 == 0 {
            b"\r\n"
        } else {
            b"\n"
        };
        data.resize((row + 1) * width - newline.len(), b'x');
        data.extend_from_slice(newline);
    }
    fs::write(&path, &data).unwrap();
    let options = CsvOptions::default();
    let reference = reference_rows(&data, &options);
    let source = Source::open(&path, options.clone()).unwrap();
    let control = || Arc::new(JobControl::new(IoMode::Fast));
    let index = Arc::new(RwLock::new(SparseIndex::new(3)));
    let mut cursor = source.cursor();
    let mut next = 0;
    for row in 0..129 {
        let record = cursor.read_at(next).unwrap().unwrap();
        index
            .write()
            .unwrap()
            .observe(row, record.offset, record.next_offset);
        next = record.next_offset;
    }
    assert_eq!(next, 129 * width as u64);
    run_index(source.clone(), index.clone(), control(), Arc::default()).unwrap();
    let check_map = |index: &SparseIndex, stride: u64| {
        assert!(index.complete());
        assert_eq!(index.rows(), count as u64);
        assert_eq!(index.scanned_bytes(), data.len() as u64);
        assert_eq!(index.stride(), stride);
        for (pos, _, _) in &reference {
            let anchor = pos.row / stride * stride;
            assert_eq!(
                index.anchor(pos.row),
                (anchor, reference[anchor as usize].0.offset)
            );
        }
    };
    check_map(&index.read().unwrap(), boundary as u64);
    assert!(index.read().unwrap().memory_bytes() <= 3 * size_of::<u64>());

    let mut delta = DeltaBuffer::new(4096, 4096);
    let mut expected = Vec::new();
    for (row, column, value) in [
        (boundary - 1, 1, "gone"),
        (boundary, 1, "HiT, edited"),
        (boundary, 2, "line 1\r\nline \"2\""),
        (2 * boundary - 1, 2, "also a hit"),
    ] {
        delta
            .set(row as u64, column, &reference[row].2[column], value.into())
            .unwrap();
    }
    let snapshot = delta.snapshot();
    for (pos, _, original) in &reference {
        let mut fields = original.clone();
        for (&(_, col), value) in snapshot.range((pos.row, 0)..=(pos.row, usize::MAX)) {
            fields[col] = value.to_string();
        }
        if fields
            .iter()
            .any(|field| field.to_lowercase().contains("hit"))
        {
            expected.push((*pos, fields));
        }
    }
    assert_eq!(
        expected
            .iter()
            .map(|(pos, _)| pos.row as usize)
            .collect::<Vec<_>>(),
        [boundary, boundary + 1, 2 * boundary - 1, 2 * boundary]
    );

    let query = SearchQuery {
        text: "hit".into(),
        column: None,
        case_sensitive: false,
    };
    let persistent = Arc::new(RwLock::new(SparseIndex::open(&source)));
    for cap in [2, 0, expected.len()] {
        let state = Arc::new(Mutex::new(SearchState::default()));
        run_search(
            source.clone(),
            persistent.clone(),
            snapshot.clone(),
            query.clone(),
            cap,
            control(),
            state.clone(),
        )
        .unwrap();
        let state = state.lock().unwrap();
        assert!(state.progress.done);
        assert_eq!(state.progress.rows, count as u64);
        assert_eq!(state.progress.bytes, data.len() as u64);
        assert_eq!(state.progress.matches, expected.len() as u64);
        assert_eq!(state.progress.truncated, cap < expected.len());
        assert!(state
            .hits
            .iter()
            .copied()
            .eq(expected.iter().take(cap).map(|(pos, _)| *pos)));
    }
    assert_eq!(
        persistent.read().unwrap().navigation(),
        NavigationStatus::Saved
    );
    check_map(&persistent.read().unwrap(), 256);
    assert!(sidecar(temp.path()).is_file());

    // Read a filtered/reordered selection with independent cursors and original ordinals.
    let mut other = source.cursor();
    let header = other.read_at(0).unwrap().unwrap();
    for (pos, fields) in expected.iter().rev() {
        let record = cursor.read_at(pos.offset).unwrap().unwrap();
        assert_eq!(record.offset, pos.offset);
        let actual = source
            .fields_with_edits(pos.row, record, &snapshot)
            .unwrap();
        assert_eq!(&actual, fields);
        source.validate_fields(&actual).unwrap();
    }
    assert_eq!(source.decode(header).unwrap(), reference[0].2);

    let destination = temp.path().join("filtered.csv");
    let progress = Arc::<Mutex<JobProgress>>::default();
    run_export(
        source.clone(),
        snapshot,
        Some(query),
        true,
        destination.clone(),
        control(),
        progress.clone(),
    )
    .unwrap();
    let exported_bytes = fs::read(destination).unwrap();
    let exported = reference_rows(&exported_bytes, &options);
    let selected =
        std::iter::once(&reference[0].2).chain(expected.iter().map(|(_, fields)| fields));
    assert!(exported.iter().map(|(_, _, fields)| fields).eq(selected));
    let progress = progress.lock().unwrap();
    assert_eq!(progress.matches, (expected.len() + 1) as u64);
    assert!(progress.done);
    for (out, source_row) in exported
        .iter()
        .zip(std::iter::once(0).chain(expected.iter().map(|(pos, _)| pos.row)))
    {
        let (original, end, _) = &reference[source_row as usize];
        let expected_span = &data[original.offset as usize..*end as usize];
        let actual_span = &exported_bytes[out.0.offset as usize..out.1 as usize];
        let newline = |span: &[u8]| if span.ends_with(b"\r\n") { 2 } else { 1 };
        assert_eq!(newline(actual_span), newline(expected_span));
        if [0, boundary + 1, 2 * boundary].contains(&(source_row as usize)) {
            assert_eq!(actual_span, expected_span);
        }
    }
    drop((source, cursor, other));
    let reopened = Source::open(&path, options).unwrap();
    let restored = build(&reopened);
    assert_hit(&restored);
    check_map(&restored, 256);
}
