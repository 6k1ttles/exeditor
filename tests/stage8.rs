//! Differential and regression tests for Stage 8 (Literal CSV, Length sort),
//! Unicode case-folding fast paths, parallel `Pack::scan`, pruning telemetry,
//! and interactive `IoMode::Balanced`.

use encoding_rs::WINDOWS_1251;
use exeditor::cache::{self, Accelerator, BuildProgress, IoScheduler};
use exeditor::csv::{decode_record, encode_record};
use exeditor::delta::DeltaBuffer;
use exeditor::filter::{CompiledFilter, Condition, Operator};
use exeditor::index::SparseIndex;
use exeditor::jobs::{self, IoMode, JobControl, SearchOrigin, SearchState, SortedExport};
use exeditor::records::{RecordCursor, RecordSource};
use exeditor::sort::{Comparison, Direction, Empty, Order, SortKey, SortSpec};
use exeditor::storage::{CsvDialect, CsvOptions, Encoding, Source};
use std::fs;
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

fn open_indexed(
    path: &std::path::Path,
    options: CsvOptions,
) -> (Arc<Source>, Arc<RwLock<SparseIndex>>) {
    let source = Source::open(path, options).unwrap();
    let index = Arc::new(RwLock::new(SparseIndex::open(&source)));
    if index.read().unwrap().needs_index_job() {
        jobs::run_index(
            source.clone(),
            index.clone(),
            Arc::new(JobControl::new(IoMode::Fast)),
            Arc::default(),
        )
        .unwrap();
    }
    (source, index)
}

fn build_cache(source: &Arc<Source>, rows: u64) {
    let sched = IoScheduler::default();
    let ctrl = Arc::new(JobControl::new(IoMode::Fast));
    let prog = Arc::new(BuildProgress::default());
    cache::build(source.clone(), rows, &sched, &ctrl, &prog).unwrap();
}

#[test]
fn literal_csv_handles_unpaired_quotes_both_encodings_bom_and_isolates_cache() {
    let dir = tempfile::tempdir().unwrap();
    let utf8_path = dir.path().join("dirty.csv");
    let raw_utf8 = "\u{FEFF}id,name\n1,24\" pipe\n2,\"ООО\n3,plain\n";
    fs::write(&utf8_path, raw_utf8.as_bytes()).unwrap();

    let lit_opts = CsvOptions {
        delimiter: b',',
        encoding: Encoding::Utf8,
        dialect: CsvDialect::Literal,
        ..Default::default()
    };
    let std_opts = CsvOptions {
        dialect: CsvDialect::Standard,
        ..lit_opts
    };
    let (lit_src, lit_idx) = open_indexed(&utf8_path, lit_opts.clone());
    assert_eq!(lit_idx.read().unwrap().rows(), 4);

    // Distinct cache keys keep Standard and Literal completely isolated on disk.
    let std_src = Source::open(&utf8_path, std_opts.clone()).unwrap();
    assert!(SparseIndex::open(&std_src).needs_index_job());
    let cache_root = dir.path().join(".exeditor");
    let lit_keys: Vec<_> = fs::read_dir(&cache_root)
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert_eq!(lit_keys.len(), 1);

    // Strict Standard scanner & decoder reject unpaired quote in row 1.
    let mut std_reader = std_src.cursor();
    let rec0_next = std_reader.read_at(0).unwrap().unwrap().next_offset;
    assert!(std_reader.read_at(rec0_next).is_err());

    // Literal preserves raw quotes and rejects edits containing delimiter, CR, or LF.
    let mut lit_reader = lit_src.cursor();
    let lit_rec0_next = lit_reader.read_at(0).unwrap().unwrap().next_offset;
    let rec1 = lit_reader.read_at(lit_rec0_next).unwrap().unwrap();
    assert!(decode_record(rec1.bytes, &std_opts).is_err());
    let fields1 = decode_record(rec1.bytes, &lit_opts).unwrap();
    assert_eq!(fields1, vec!["1", "24\" pipe"]);
    for bad in ["a,b", "a\nb", "a\rb"] {
        assert!(encode_record(&["1".into(), bad.into()], &lit_opts).is_err());
    }
    let ok = encode_record(&["1".into(), "24\" \"ООО\"".into()], &lit_opts).unwrap();
    assert_eq!(std::str::from_utf8(&ok).unwrap(), "1,24\" \"ООО\"");

    // Search + export preserve leading U+FEFF and literal quotes.
    let state = Arc::new(Mutex::new(SearchState::default()));
    let query = CompiledFilter::compile(vec![vec![Condition {
        columns: vec![1],
        operator: Operator::Contains,
        value: "ооо".into(),
        case_sensitive: false,
    }]])
    .unwrap();
    jobs::run_search(
        lit_src.clone(),
        lit_idx.clone(),
        Default::default(),
        query.clone(),
        0,
        Arc::new(JobControl::new(IoMode::Fast)),
        state.clone(),
    )
    .unwrap();
    assert_eq!(state.lock().unwrap().bitmap.count(), 1);
    assert_eq!(state.lock().unwrap().bitmap.select(0), Some(2));

    let out = dir.path().join("exported.csv");
    jobs::run_filtered_export(
        lit_src,
        DeltaBuffer::new(1024, 1024).snapshot(),
        Some(query),
        true,
        out.clone(),
        Arc::new(JobControl::new(IoMode::Fast)),
        Arc::default(),
    )
    .unwrap();
    let exported = fs::read_to_string(&out).unwrap();
    assert!(exported.starts_with('\u{FEFF}'));
    assert_eq!(exported.matches('\u{FEFF}').count(), 1);
    assert!(exported.contains("2,\"ООО"));

    // Windows-1251 Literal round-trip with unpaired quote.
    let cp_path = dir.path().join("cp1251.csv");
    let (cp_bytes, _, _) = WINDOWS_1251.encode("заголовок;значение\n1;\"ООО 24\"\n");
    fs::write(&cp_path, cp_bytes.as_ref()).unwrap();
    let cp_opts = CsvOptions {
        delimiter: b';',
        encoding: Encoding::Windows1251,
        dialect: CsvDialect::Literal,
        ..Default::default()
    };
    let (cp_src, cp_idx) = open_indexed(&cp_path, cp_opts.clone());
    assert_eq!(cp_idx.read().unwrap().rows(), 2);
    let mut c = cp_src.cursor();
    let h_next = c.read_at(0).unwrap().unwrap().next_offset;
    let r = c.read_at(h_next).unwrap().unwrap();
    assert_eq!(
        decode_record(r.bytes, &cp_opts).unwrap(),
        vec!["1", "\"ООО 24\""]
    );
}

#[test]
fn length_sort_counts_unicode_scalars_breaks_ties_by_rowid_and_isolates_order_key() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("len.csv");
    // Multi-byte Cyrillic "яя" (2 chars, 4 bytes) vs ASCII "abc" (3 chars, 3 bytes).
    fs::write(&path, "val\nabc\nяя\n\nяя\n1\n".as_bytes()).unwrap();
    let (source, index) = open_indexed(&path, CsvOptions::default());
    let rows = index.read().unwrap().rows();
    assert_eq!(rows, 6);

    let len_spec = SortSpec {
        keys: vec![SortKey {
            column: 0,
            direction: Direction::Asc,
            comparison: Comparison::Length,
            ignore_case: false,
            empty: Empty::Last,
        }],
        header: true,
    };
    let text_spec = SortSpec {
        keys: vec![SortKey {
            comparison: Comparison::Text,
            ..len_spec.keys[0]
        }],
        header: true,
    };
    let table = source.clone();
    let ctrl = JobControl::new(IoMode::Fast);
    let prog = Mutex::new(Default::default());
    let len_order = Order::prepare(&table, &index, len_spec, false, &ctrl, &prog).unwrap();
    let text_order = Order::prepare(&table, &index, text_spec, false, &ctrl, &prog).unwrap();
    assert_ne!(
        len_order.spec().keys[0].comparison,
        text_order.spec().keys[0].comparison
    );

    let out = dir.path().join("len_sorted.csv");
    jobs::run_sorted_export(
        SortedExport {
            table,
            index,
            order: len_order,
            delta: Default::default(),
            filter: None,
        },
        out.clone(),
        Arc::new(JobControl::new(IoMode::Fast)),
        Arc::default(),
    )
    .unwrap();
    let lines: Vec<String> = fs::read_to_string(out)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    // Row 5 ("1", len 1), rows 2 & 4 ("яя", len 2, RowId tie-breaker), row 1 ("abc", len 3), row 3 (empty last).
    assert_eq!(lines, vec!["val", "1", "яя", "яя", "abc", ""]);
}

#[test]
fn fast_unicode_case_folding_matches_std_lowercase_exactly() {
    let samples = [
        "АБВГДЕЁЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯ",
        "абвгдеёжзийклмнопрстуфхцчшщъыьэюя",
        "Пичугин Сергей Владиславович",
        "Москва, ул. Ёлочная, д. 24\"",
        "Straße GROSS ß",
        "ΟΣ ΟΣΣ ΣΑΜΟΣ σος",
        "İstanbul İ",
        "plain_ascii_12345",
        "",
    ];
    let needles = [
        "абв",
        "ёжз",
        "ё",
        "Ё",
        "пичугин",
        "МОСКВА",
        "straße",
        "gross",
        "ß",
        "ος",
        "σ",
        "ς",
        "Σ",
        "i\u{0307}",
        "12345",
        "",
    ];
    for op in [
        Operator::Contains,
        Operator::Equals,
        Operator::StartsWith,
        Operator::EndsWith,
    ] {
        for needle in needles {
            let filter = CompiledFilter::compile(vec![vec![Condition {
                columns: vec![0],
                operator: op,
                value: needle.into(),
                case_sensitive: false,
            }]])
            .unwrap();
            let n_low = needle.to_lowercase();
            for sample in samples {
                let s_low = sample.to_lowercase();
                let expected = match op {
                    Operator::Contains => s_low.contains(&n_low),
                    Operator::Equals => s_low == n_low,
                    Operator::StartsWith => s_low.starts_with(&n_low),
                    Operator::EndsWith => s_low.ends_with(&n_low),
                    _ => unreachable!(),
                };
                assert_eq!(
                    filter.matches(&[sample.into()]),
                    expected,
                    "op={op:?} needle={needle:?} sample={sample:?}"
                );
            }
        }
    }
}

#[test]
fn parallel_pack_scan_matches_oracle_reports_pruning_cancels_and_recovers_on_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("multi.csv");
    // Build > 8 MiB across multiple cache groups (TARGET = 8 MiB in cache::format).
    let mut text = String::with_capacity(10 * 1024 * 1024);
    text.push_str("name,city\n");
    let mut expected_rows = Vec::new();
    for (row_id, i) in (1u64..).zip(0..140_000usize) {
        let name = if i == 500 || i == 130_000 {
            expected_rows.push(row_id);
            "УникальныйЁж Σос Straße"
        } else {
            "ОбычнаяСтрокаДляЗаполненияГруппы"
        };
        text.push_str(name);
        text.push_str(",Москва-Центр-Тест-01234567890123456789\n");
    }
    fs::write(&path, text.as_bytes()).unwrap();
    let (source, index) = open_indexed(&path, CsvOptions::default());
    let rows = index.read().unwrap().rows();
    build_cache(&source, rows);

    // Prepare trigram index for column 0.
    let sched = IoScheduler::default();
    let ctrl = Arc::new(JobControl::new(IoMode::Fast));
    let prog = Arc::new(BuildProgress::default());
    cache::prepare(
        source.clone(),
        rows,
        Accelerator::Column(0),
        &sched,
        &ctrl,
        &prog,
    )
    .unwrap();

    // Case-insensitive Cyrillic/Greek/German query through parallel Pack::scan + trigrams.
    let query = CompiledFilter::compile(vec![vec![Condition {
        columns: vec![0],
        operator: Operator::Contains,
        value: "уникальныйёж".into(),
        case_sensitive: false,
    }]])
    .unwrap();
    let state = Arc::new(Mutex::new(SearchState::default()));
    jobs::run_search(
        source.clone(),
        index.clone(),
        Default::default(),
        query.clone(),
        0,
        Arc::new(JobControl::new(IoMode::Fast)),
        state.clone(),
    )
    .unwrap();
    {
        let st = state.lock().unwrap();
        assert_eq!(st.origin, SearchOrigin::Columns);
        assert!(st.total_groups >= 2);
        assert!(st.trigrams_used >= 1);
        assert!(st.pruned_groups >= 1 || st.total_groups == 2);
        let got: Vec<u64> = (0..st.bitmap.count())
            .map(|r| st.bitmap.select(r).unwrap())
            .collect();
        assert_eq!(got, expected_rows);
    }

    // Case-sensitive fast path (single_positive_contains whole-block skip).
    let query_cs = CompiledFilter::compile(vec![vec![Condition {
        columns: vec![0],
        operator: Operator::Contains,
        value: "УникальныйЁж".into(),
        case_sensitive: true,
    }]])
    .unwrap();
    let st_cs = Arc::new(Mutex::new(SearchState::default()));
    jobs::run_search(
        source.clone(),
        index.clone(),
        Default::default(),
        query_cs,
        0,
        Arc::new(JobControl::new(IoMode::Fast)),
        st_cs.clone(),
    )
    .unwrap();
    assert_eq!(st_cs.lock().unwrap().origin, SearchOrigin::Columns);
    assert_eq!(st_cs.lock().unwrap().bitmap.count(), 2);

    // Pause and cancel during search must exit promptly without deadlock.
    let cancel_ctrl = Arc::new(JobControl::new(IoMode::Fast));
    cancel_ctrl.set_paused(true);
    let cancel_state = Arc::new(Mutex::new(SearchState::default()));
    let worker = thread::spawn({
        let (s, i, c, st) = (
            source.clone(),
            index.clone(),
            cancel_ctrl.clone(),
            cancel_state.clone(),
        );
        let q = CompiledFilter::compile(vec![vec![Condition {
            columns: vec![0],
            operator: Operator::Contains,
            value: "отсутствует_нигде".into(),
            case_sensitive: false,
        }]])
        .unwrap();
        move || jobs::run_search(s, i, Default::default(), q, 0, c, st)
    });
    thread::sleep(Duration::from_millis(25));
    cancel_ctrl.cancel();
    assert!(worker.join().unwrap().is_err());

    // Corrupt columns.pack bytes -> Pack::scan must fall back to original source and still match!
    fn find_pack(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for entry in fs::read_dir(dir).unwrap().flatten() {
            let p = entry.path();
            if entry.file_type().unwrap().is_dir() {
                find_pack(&p, out);
            } else if p.file_name().and_then(|n| n.to_str()) == Some("columns.pack") {
                out.push(p);
            }
        }
    }
    let mut packs = Vec::new();
    find_pack(&dir.path().join(".exeditor"), &mut packs);
    assert!(!packs.is_empty());
    for pack_path in packs {
        let mut data = fs::read(&pack_path).unwrap();
        if !data.is_empty() {
            let mid = data.len() / 2;
            data[mid] ^= 0xFF;
            fs::write(&pack_path, data).unwrap();
        }
    }
    let query_fb = CompiledFilter::compile(vec![vec![Condition {
        columns: vec![0],
        operator: Operator::Contains,
        value: "straße".into(),
        case_sensitive: false,
    }]])
    .unwrap();
    let st_fb = Arc::new(Mutex::new(SearchState::default()));
    jobs::run_search(
        source,
        index,
        Default::default(),
        query_fb,
        0,
        Arc::new(JobControl::new(IoMode::Fast)),
        st_fb.clone(),
    )
    .unwrap();
    let st_guard = st_fb.lock().unwrap();
    let got_fb: Vec<u64> = (0..st_guard.bitmap.count())
        .map(|r| st_guard.bitmap.select(r).unwrap())
        .collect();
    drop(st_guard);
    assert_eq!(got_fb, expected_rows);
}

#[test]
fn interactive_balanced_mode_does_not_sleep_while_background_throttles() {
    let interactive = JobControl::new(IoMode::Balanced);
    interactive.set_interactive(true);
    let t0 = Instant::now();
    interactive.checkpoint(20 * 1024 * 1024).unwrap();
    assert!(t0.elapsed() < Duration::from_millis(100));

    let background = JobControl::new(IoMode::Balanced);
    let t1 = Instant::now();
    background.checkpoint(8 * 1024 * 1024).unwrap();
    assert!(t1.elapsed() >= Duration::from_millis(150));
}
