//! End-to-end tests for navigation through the same workers used by the GUI.
use exeditor::{
    csv::decode_record_at,
    delta::DeltaBuffer,
    index::{NavigationStatus, SparseIndex},
    jobs::{run_index, run_search, IoMode, JobControl, JobProgress, SearchQuery, SearchState},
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
