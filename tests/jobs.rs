use exeditor::delta::DeltaSnapshot;
use exeditor::index::SparseIndex;
use exeditor::jobs::{
    run_export, run_index, run_search, IoMode, JobControl, JobProgress, SearchQuery, SearchState,
};
use exeditor::storage::{CsvOptions, Encoding, Source};
use std::fs;
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

fn source(bytes: &[u8]) -> (tempfile::TempDir, Arc<Source>) {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("input.csv");
    fs::write(&input, bytes).unwrap();
    let source = Source::open(&input, CsvOptions::default()).unwrap();
    (temp, source)
}

fn control() -> Arc<JobControl> {
    Arc::new(JobControl::new(IoMode::Fast))
}

fn progress() -> Arc<Mutex<JobProgress>> {
    Arc::new(Mutex::new(JobProgress::default()))
}

fn query(text: &str) -> SearchQuery {
    SearchQuery {
        text: text.into(),
        column: None,
        case_sensitive: true,
    }
}

#[test]
fn index_resumes_without_duplicate_rows_and_counts_multiline_record_once() {
    let (_temp, source) = source(b"name,value\r\n\"a\nb\",1\r\nlast,2");
    let mut reader = source.reader();
    let first = reader.next_record(0).unwrap().unwrap();
    let index = Arc::new(RwLock::new(SparseIndex::new(32)));
    index.write().unwrap().observe(0, 0, first.next_offset);
    let status = progress();
    run_index(source.clone(), index.clone(), control(), status.clone()).unwrap();
    assert_eq!(index.read().unwrap().rows(), 3);
    assert!(index.read().unwrap().complete());
    assert_eq!(status.lock().unwrap().bytes, source.len);
    assert!(status.lock().unwrap().done);
    run_index(source, index.clone(), control(), status).unwrap();
    assert_eq!(index.read().unwrap().rows(), 3);
}

#[test]
fn searches_decoded_values_with_unicode_case_and_edit_snapshot() {
    let (_temp, source) = source("name,value\nМосква,\"a\"\"b\"\nПетербург,10\n".as_bytes());
    let index = Arc::new(RwLock::new(SparseIndex::new(32)));
    let state = Arc::new(Mutex::new(SearchState::default()));
    run_search(
        source.clone(),
        index.clone(),
        DeltaSnapshot::new(),
        query("a\"b"),
        100,
        control(),
        state.clone(),
    )
    .unwrap();
    assert_eq!(state.lock().unwrap().hits[0].row, 1);
    let mut delta = DeltaSnapshot::new();
    delta.insert((2, 0), Arc::from("МОСКВА"));
    run_search(
        source,
        index,
        delta,
        SearchQuery {
            text: "москва".into(),
            column: Some(0),
            case_sensitive: false,
        },
        100,
        control(),
        state.clone(),
    )
    .unwrap();
    let state = state.lock().unwrap();
    assert_eq!(state.progress.matches, 2);
    assert_eq!(
        state.hits.iter().map(|hit| hit.row).collect::<Vec<_>>(),
        [1, 2]
    );
}

#[test]
fn ascii_case_insensitive_fast_path_matches_decoded_reference() {
    let (temp, source) = source(
        concat!(
            "Name,Value,Tag\n",
            "MIXED,AbC,match\n",
            "normal,MiX,unused\n",
            "\"quoted,mix\",\"a\nB\",withquotes\n",
            "МОСКВА,ÜBER,ß\n",
            "lower,\u{feff}value,final\n"
        )
        .as_bytes(),
    );
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .from_path(&source.path)
        .unwrap();
    let rows = reader
        .records()
        .map(|record| {
            record
                .unwrap()
                .iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    for needle in [
        "",
        "MiX",
        "aBc",
        "quoted,mix",
        "a\nB",
        "МОСКВА",
        "üBer",
        "ß",
        "\u{feff}value",
        "missing",
    ] {
        for column in [None, Some(0), Some(1), Some(2), Some(9)] {
            let state = Arc::new(Mutex::new(SearchState::default()));
            let query = SearchQuery {
                text: needle.into(),
                column,
                case_sensitive: false,
            };
            run_search(
                source.clone(),
                Arc::new(RwLock::new(SparseIndex::new(32))),
                DeltaSnapshot::new(),
                query,
                100,
                control(),
                state.clone(),
            )
            .unwrap();
            let lowered = needle.to_lowercase();
            let expected = rows
                .iter()
                .enumerate()
                .filter_map(|(row, fields)| {
                    let matched = if lowered.is_empty() {
                        true
                    } else {
                        match column {
                            Some(column) => fields
                                .get(column)
                                .is_some_and(|value| value.to_lowercase().contains(&lowered)),
                            None => fields
                                .iter()
                                .any(|value| value.to_lowercase().contains(&lowered)),
                        }
                    };
                    matched.then_some(row as u64)
                })
                .collect::<Vec<_>>();
            assert_eq!(
                state
                    .lock()
                    .unwrap()
                    .hits
                    .iter()
                    .map(|hit| hit.row)
                    .collect::<Vec<_>>(),
                expected,
                "query {needle:?}, column {column:?}"
            );
        }
    }
    // Case-folding must not rewrite an alphabetic delimiter into cell data.
    let path = temp.path().join("letter-delimiter.csv");
    fs::write(&path, b"firstASecond\notherATHIRD\n").unwrap();
    let source = Source::open(
        &path,
        CsvOptions {
            delimiter: b'A',
            ..CsvOptions::default()
        },
    )
    .unwrap();
    let state = Arc::new(Mutex::new(SearchState::default()));
    run_search(
        source,
        Arc::new(RwLock::new(SparseIndex::new(32))),
        DeltaSnapshot::new(),
        SearchQuery {
            text: "second".into(),
            column: Some(1),
            case_sensitive: false,
        },
        100,
        control(),
        state.clone(),
    )
    .unwrap();
    assert_eq!(
        state
            .lock()
            .unwrap()
            .hits
            .iter()
            .map(|hit| hit.row)
            .collect::<Vec<_>>(),
        [0]
    );
}

#[test]
fn caps_preview_without_losing_total_match_count_or_filtered_export() {
    let (temp, source) = source(b"name\nmatch 1\nmatch 2\nmatch 3\n");
    let state = Arc::new(Mutex::new(SearchState::default()));
    run_search(
        source.clone(),
        Arc::new(RwLock::new(SparseIndex::new(32))),
        DeltaSnapshot::new(),
        query("match"),
        1,
        control(),
        state.clone(),
    )
    .unwrap();
    assert_eq!(state.lock().unwrap().hits.len(), 1);
    assert_eq!(state.lock().unwrap().progress.matches, 3);
    assert!(state.lock().unwrap().progress.truncated);
    let destination = temp.path().join("filtered.csv");
    run_export(
        source,
        DeltaSnapshot::new(),
        Some(query("match")),
        true,
        destination.clone(),
        control(),
        progress(),
    )
    .unwrap();
    assert_eq!(
        fs::read(destination).unwrap(),
        b"name\nmatch 1\nmatch 2\nmatch 3\n"
    );
}

#[test]
fn zero_result_budget_still_counts_matches() {
    let (_temp, source) = source(b"a\nb\nc");
    let state = Arc::new(Mutex::new(SearchState::default()));
    run_search(
        source,
        Arc::new(RwLock::new(SparseIndex::new(32))),
        DeltaSnapshot::new(),
        query(""),
        0,
        control(),
        state.clone(),
    )
    .unwrap();
    let state = state.lock().unwrap();
    assert_eq!(state.progress.matches, 3);
    assert!(state.progress.truncated);
    assert!(state.hits.is_empty());
}

#[test]
fn search_publishes_hits_and_index_while_scan_is_still_running() {
    let input =
        b"match,123456789012345678901234567890123456789012345678901234567890\n".repeat(100_000);
    let (_temp, source) = source(&input);
    let index = Arc::new(RwLock::new(SparseIndex::new(32)));
    let state = Arc::new(Mutex::new(SearchState::default()));
    let controller = Arc::new(JobControl::new(IoMode::Quiet));
    let worker_index = index.clone();
    let worker_state = state.clone();
    let worker_control = controller.clone();
    let handle = thread::spawn(move || {
        run_search(
            source,
            worker_index,
            DeltaSnapshot::new(),
            query("match"),
            100,
            worker_control,
            worker_state,
        )
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    let streaming = loop {
        {
            let shared = state.lock().unwrap();
            if !shared.hits.is_empty() || shared.progress.done {
                break !shared.hits.is_empty() && !shared.progress.done;
            }
        }
        if Instant::now() >= deadline {
            break false;
        }
        thread::sleep(Duration::from_millis(10));
    };
    controller.cancel();
    let _ = handle.join().unwrap();
    assert!(
        streaming,
        "results should be visible before the full scan completes"
    );
    assert!(index.read().unwrap().rows() > 0);
    assert!(state.lock().unwrap().hits.len() <= 100);
}

#[test]
fn unchanged_export_preserves_bom_mixed_newlines_and_missing_final_newline() {
    let original = b"\xef\xbb\xbfheader,x\r\n\"a\nb\",2\nlast,3";
    let (temp, source) = source(original);
    let destination = temp.path().join("exact.csv");
    run_export(
        source,
        DeltaSnapshot::new(),
        None,
        true,
        destination.clone(),
        control(),
        progress(),
    )
    .unwrap();
    assert_eq!(fs::read(destination).unwrap(), original);
}

#[test]
fn edited_export_quotes_delimiters_newlines_and_quotes_and_preserves_bom() {
    let (temp, source) = source(b"\xef\xbb\xbfheader,x\r\na,2\r\nlast,3");
    let mut delta = DeltaSnapshot::new();
    delta.insert((0, 0), Arc::from("new header"));
    delta.insert((1, 1), Arc::from("value,\"quoted\"\nnext"));
    let destination = temp.path().join("edited.csv");
    run_export(
        source.clone(),
        delta,
        None,
        true,
        destination.clone(),
        control(),
        progress(),
    )
    .unwrap();
    assert_eq!(
        fs::read(destination).unwrap(),
        b"\xef\xbb\xbfnew header,x\r\na,\"value,\"\"quoted\"\"\nnext\"\r\nlast,3"
    );
    assert_eq!(
        fs::read(&source.path).unwrap(),
        b"\xef\xbb\xbfheader,x\r\na,2\r\nlast,3"
    );
}

#[test]
fn filtered_export_fast_path_preserves_raw_case_and_mixed_csv_fallbacks() {
    let input = "\u{feff}Name,Value\r\nMiXeD,Other\r\nplain,MATCH\n\"Quoted,Match\",skip\r\nМОСКВА,mix\nlast,MaTcH";
    let (temp, source) = source(input.as_bytes());
    let mut delta = DeltaSnapshot::new();
    delta.insert((2, 0), Arc::from("edited,cell"));
    for (number, text, column, expected) in [
        (
            0,
            "match",
            Some(1),
            "\u{feff}Name,Value\r\n\"edited,cell\",MATCH\nlast,MaTcH",
        ),
        (
            1,
            "mix",
            None,
            "\u{feff}Name,Value\r\nMiXeD,Other\r\nМОСКВА,mix\n",
        ),
        (
            2,
            "quoted,match",
            None,
            "\u{feff}Name,Value\r\n\"Quoted,Match\",skip\r\n",
        ),
    ] {
        let destination = temp.path().join(format!("fast-filter-{number}.csv"));
        run_export(
            source.clone(),
            delta.clone(),
            Some(SearchQuery {
                text: text.into(),
                column,
                case_sensitive: false,
            }),
            true,
            destination.clone(),
            control(),
            progress(),
        )
        .unwrap();
        assert_eq!(fs::read(destination).unwrap(), expected.as_bytes());
    }
    assert_eq!(fs::read(&source.path).unwrap(), input.as_bytes());
}

#[test]
fn empty_edit_preserves_unterminated_final_single_cell_record() {
    let (temp, source) = source(b"a\nhello");
    let mut delta = DeltaSnapshot::new();
    delta.insert((1, 0), Arc::from(""));
    let destination = temp.path().join("empty-cell.csv");
    run_export(
        source,
        delta,
        None,
        false,
        destination.clone(),
        control(),
        progress(),
    )
    .unwrap();
    let reopened = Source::open(&destination, CsvOptions::default()).unwrap();
    let mut reader = reopened.reader();
    let first = reader.next_record(0).unwrap().unwrap();
    let last = reader.next_record(first.next_offset).unwrap().unwrap();
    assert_eq!(
        exeditor::csv::decode_record_at(&last.bytes, &reopened.options, false).unwrap(),
        [""]
    );
    assert!(reader.next_record(last.next_offset).unwrap().is_none());
}

#[test]
fn cancelling_active_export_removes_partial_output() {
    let input = b"name,value\n".repeat(200_000);
    let (temp, source) = source(&input);
    let destination = temp.path().join("cancelled-active.csv");
    let control = Arc::new(JobControl::new(IoMode::Quiet));
    let status = progress();
    let worker_control = control.clone();
    let worker_status = status.clone();
    let worker_destination = destination.clone();
    let worker = thread::spawn(move || {
        run_export(
            source,
            DeltaSnapshot::new(),
            None,
            false,
            worker_destination,
            worker_control,
            worker_status,
        )
    });
    let deadline = Instant::now() + Duration::from_secs(3);
    while status.lock().unwrap().bytes == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    control.cancel();
    assert!(worker.join().unwrap().is_err());
    assert!(!destination.exists());
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    assert!(status.lock().unwrap().done);
    assert!(status.lock().unwrap().error.is_some());
}

#[test]
fn filtered_export_bom_is_written_once_even_when_first_row_is_omitted() {
    let (temp, source) = source(b"\xef\xbb\xbfheader\r\nkeep\r\nskip\r\n");
    let destination = temp.path().join("filtered.csv");
    run_export(
        source,
        DeltaSnapshot::new(),
        Some(query("keep")),
        false,
        destination.clone(),
        control(),
        progress(),
    )
    .unwrap();
    assert_eq!(fs::read(destination).unwrap(), b"\xef\xbb\xbfkeep\r\n");
}

#[test]
fn filtered_export_preserves_literal_bom_character_when_later_row_becomes_first() {
    for original_bom in [false, true] {
        let mut input = Vec::new();
        if original_bom {
            input.extend_from_slice(b"\xef\xbb\xbf");
        }
        input.extend_from_slice(b"old\n\xef\xbb\xbfkeep\r\n");
        let (temp, source) = source(&input);
        let destination = temp.path().join("bom-data.csv");
        run_export(
            source,
            DeltaSnapshot::new(),
            Some(query("keep")),
            false,
            destination.clone(),
            control(),
            progress(),
        )
        .unwrap();
        let reopened = Source::open(&destination, CsvOptions::default()).unwrap();
        let mut reader = reopened.reader();
        let record = reader.next_record(0).unwrap().unwrap();
        assert_eq!(
            exeditor::csv::decode_record_at(&record.bytes, &reopened.options, true).unwrap(),
            ["\u{feff}keep"]
        );
        assert!(reader.next_record(record.next_offset).unwrap().is_none());
    }
}

#[test]
fn edited_export_preserves_literal_bom_character_in_first_cell() {
    let (temp, source) = source(b"old,value\n");
    let mut delta = DeltaSnapshot::new();
    delta.insert((0, 0), Arc::from("\u{feff}new"));
    let destination = temp.path().join("edited-bom-data.csv");
    run_export(
        source,
        delta,
        None,
        false,
        destination.clone(),
        control(),
        progress(),
    )
    .unwrap();
    assert_eq!(
        fs::read(&destination).unwrap(),
        "\"\u{feff}new\",value\n".as_bytes()
    );
    let reopened = Source::open(&destination, CsvOptions::default()).unwrap();
    let record = reopened.reader().next_record(0).unwrap().unwrap();
    assert_eq!(
        exeditor::csv::decode_record_at(&record.bytes, &reopened.options, true).unwrap(),
        ["\u{feff}new", "value"]
    );
}

#[test]
fn plain_search_rejects_invalid_unquoted_carriage_return_like_decoder() {
    let (_temp, source) = source(b"bad\rvalue\n");
    let state = Arc::new(Mutex::new(SearchState::default()));
    assert!(run_search(
        source,
        Arc::new(RwLock::new(SparseIndex::new(32))),
        DeltaSnapshot::new(),
        query("bad"),
        10,
        control(),
        state.clone()
    )
    .is_err());
    assert!(state.lock().unwrap().progress.done);
    assert!(state.lock().unwrap().progress.error.is_some());
}

#[test]
fn export_refuses_existing_file_and_source_and_removes_cancelled_temporary_file() {
    let (temp, source) = source(b"a,b\nc,d\n");
    let destination = temp.path().join("existing.csv");
    fs::write(&destination, b"keep me").unwrap();
    let status = progress();
    assert!(run_export(
        source.clone(),
        DeltaSnapshot::new(),
        None,
        false,
        destination.clone(),
        control(),
        status.clone()
    )
    .is_err());
    assert_eq!(fs::read(destination).unwrap(), b"keep me");
    assert!(status.lock().unwrap().done);
    assert!(status.lock().unwrap().error.is_some());
    assert!(run_export(
        source.clone(),
        DeltaSnapshot::new(),
        None,
        false,
        source.path.clone(),
        control(),
        progress()
    )
    .is_err());
    let cancelled = control();
    cancelled.cancel();
    let destination = temp.path().join("cancelled.csv");
    assert!(run_export(
        source,
        DeltaSnapshot::new(),
        None,
        false,
        destination.clone(),
        cancelled,
        progress()
    )
    .is_err());
    assert!(!destination.exists());
    assert!(fs::read_dir(temp.path()).unwrap().all(|entry| !entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .contains(".partial")));
}

#[cfg(unix)]
#[test]
fn export_refuses_symlink_and_hardlink_targets() {
    use std::os::unix::fs::symlink;
    let (temp, source) = source(b"original\n");
    let hardlink = temp.path().join("hard.csv");
    fs::hard_link(&source.path, &hardlink).unwrap();
    let dangling = temp.path().join("dangling.csv");
    symlink(temp.path().join("missing.csv"), &dangling).unwrap();
    for destination in [hardlink, dangling] {
        assert!(run_export(
            source.clone(),
            DeltaSnapshot::new(),
            None,
            false,
            destination,
            control(),
            progress()
        )
        .is_err());
    }
    assert_eq!(fs::read(&source.path).unwrap(), b"original\n");
}

#[test]
fn cancellation_interrupts_pause_and_rate_wait() {
    let controller = Arc::new(JobControl::new(IoMode::Quiet));
    controller.set_paused(true);
    let worker = controller.clone();
    let handle = thread::spawn(move || worker.checkpoint(1024 * 1024 * 1024));
    thread::sleep(Duration::from_millis(30));
    let started = Instant::now();
    controller.cancel();
    assert!(handle.join().unwrap().is_err());
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn invalid_edit_encoding_does_not_publish_destination_or_leave_temporary_file() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("input.csv");
    fs::write(&input, b"a,b\n").unwrap();
    let source = Source::open(
        &input,
        CsvOptions {
            encoding: Encoding::Windows1251,
            ..CsvOptions::default()
        },
    )
    .unwrap();
    let mut delta = DeltaSnapshot::new();
    delta.insert((0, 0), Arc::from("😀"));
    let destination = temp.path().join("invalid.csv");
    assert!(run_export(
        source,
        delta,
        None,
        false,
        destination.clone(),
        control(),
        progress()
    )
    .is_err());
    assert!(!destination.exists());
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
}
