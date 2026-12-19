use exeditor::cache::{build, BuildProgress, DiskPolicy, IoScheduler};
use exeditor::delta::{DeltaBuffer, DeltaSnapshot};
use exeditor::filter::{CompiledFilter, Condition, Operator};
use exeditor::index::SparseIndex;
use exeditor::jobs::{
    run_index, run_search, run_sorted_export, IoMode, JobControl, SearchState, SortedExport,
};
use exeditor::records::RecordSource;
use exeditor::sort::{Comparison, Direction, Empty, Order, SortKey, SortOrigin, SortSpec, View};
use exeditor::sql::SqlDump;
use exeditor::storage::{CsvOptions, Encoding, Source};
use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

type Cells = Vec<Option<String>>;

fn control() -> Arc<JobControl> {
    Arc::new(JobControl::new(IoMode::Fast))
}

fn open(path: &Path, encoding: Encoding, policy: &DiskPolicy) -> Arc<Source> {
    Source::open_with_policy(
        path,
        CsvOptions {
            encoding,
            ..Default::default()
        },
        policy.clone(),
    )
    .unwrap()
}

fn index(source: &Arc<Source>) -> Arc<RwLock<SparseIndex>> {
    let map = Arc::new(RwLock::new(SparseIndex::open(source)));
    if map.read().unwrap().needs_index_job() {
        run_index(source.clone(), map.clone(), control(), Arc::default()).unwrap();
    }
    map
}

fn order<S: RecordSource>(
    table: &Arc<S>,
    map: &RwLock<SparseIndex>,
    spec: &SortSpec,
    pages: bool,
) -> Arc<Order> {
    Order::prepare(
        table,
        map,
        spec.clone(),
        pages,
        &control(),
        &Mutex::default(),
    )
    .unwrap()
}

fn view<S: RecordSource>(
    base: &Arc<Order>,
    table: &Arc<S>,
    map: &RwLock<SparseIndex>,
) -> Arc<View> {
    View::project(
        base.clone(),
        table,
        map,
        &Default::default(),
        None,
        &control(),
    )
    .unwrap()
}

fn row_ids<S: RecordSource>(
    view: &View,
    table: &Arc<S>,
    map: &RwLock<SparseIndex>,
    range: std::ops::Range<u64>,
) -> Vec<u64> {
    let mut ids = Vec::new();
    view.visit(
        table,
        map,
        range,
        |_| Ok(()),
        |id, _| {
            ids.push(id);
            Ok(())
        },
    )
    .unwrap();
    ids
}

fn files(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                found.extend(files(&entry.path(), suffix));
            } else if entry.file_name().to_string_lossy().ends_with(suffix) {
                found.push(entry.path());
            }
        }
    }
    found
}

fn csv_reference(bytes: &[u8], encoding: Encoding) -> Vec<Cells> {
    csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(bytes)
        .byte_records()
        .map(|record| {
            record
                .unwrap()
                .iter()
                .map(|value| {
                    Some(match encoding {
                        Encoding::Utf8 => std::str::from_utf8(value).unwrap().to_owned(),
                        Encoding::Windows1251 => encoding_rs::WINDOWS_1251
                            .decode_without_bom_handling_and_without_replacement(value)
                            .unwrap()
                            .into_owned(),
                    })
                })
                .collect()
        })
        .collect()
}

// Test decimals fit an i128 scaled to 12 fractional places. This compares
// arithmetic values independently of the engine's encoded comparison keys.
fn fixed(text: &str) -> Option<i128> {
    let text = text.trim();
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().ok()?),
        None => (text, 0),
    };
    let fractional = mantissa.split_once('.').map_or(0, |(_, tail)| tail.len());
    let scale = u32::try_from(
        12_i32
            .checked_add(exponent)?
            .checked_sub(fractional as i32)?,
    )
    .ok()?;
    mantissa
        .replace('.', "")
        .parse::<i128>()
        .ok()?
        .checked_mul(10_i128.checked_pow(scale)?)
}

fn compare(a: Option<&str>, b: Option<&str>, key: SortKey) -> Ordering {
    let a = a.filter(|s| !s.is_empty());
    let b = b.filter(|s| !s.is_empty());
    let (Some(a), Some(b)) = (a, b) else {
        let empty_first = a.is_some().cmp(&b.is_some());
        return if key.empty == Empty::First {
            empty_first
        } else {
            empty_first.reverse()
        };
    };
    let text = || {
        if key.ignore_case {
            a.to_lowercase().cmp(&b.to_lowercase())
        } else {
            a.cmp(b)
        }
    };
    let ascending = match (key.comparison, fixed(a), fixed(b)) {
        (Comparison::Number, Some(a), Some(b)) => a.cmp(&b),
        (Comparison::Number, Some(_), None) => Ordering::Less,
        (Comparison::Number, None, Some(_)) => Ordering::Greater,
        _ => text(),
    };
    if key.direction == Direction::Desc {
        ascending.reverse()
    } else {
        ascending
    }
}

fn expected(
    rows: &[Cells],
    spec: &SortSpec,
    delta: &DeltaSnapshot,
    keep: impl Fn(&Cells) -> bool,
) -> Vec<u64> {
    let mut values = Vec::new();
    for (row, fields) in rows.iter().enumerate().skip(usize::from(spec.header)) {
        let mut fields = fields.clone();
        for (&(_, col), value) in delta.range((row as u64, 0)..=(row as u64, usize::MAX)) {
            fields[col] = Some(value.to_string());
        }
        if keep(&fields) {
            values.push((row as u64, fields));
        }
    }
    values.sort_by(|(ai, a), (bi, b)| {
        spec.keys
            .iter()
            .map(|&key| {
                compare(
                    a.get(key.column).and_then(Option::as_deref),
                    b.get(key.column).and_then(Option::as_deref),
                    key,
                )
            })
            .find(|ordering| !ordering.is_eq())
            .unwrap_or_else(|| ai.cmp(bi))
    });
    values.into_iter().map(|(row, _)| row).collect()
}

#[test]
fn csv_mixed_keys_match_vec_sort_with_unicode_numbers_empties_and_header() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = "name,key,note\r\nЁЖ,10,a\nёж,9,b\r\nЁж,-1.25,c\nёж,-1.2500,d\nёж,1.00,e\nёж,1e0,f\nёж,9007199254740993,g\nЁЖ,9007199254740992,h\nёж,-0,i\nёж,+.0,j\nёж,слово,k\nЁЖ,,l\nёж\nА,10,p\nа,10,q\nA\0,5,r\nA,5,s\nA\0Z,5,t\n,1,u\n,2,v";
    let suffix = "Мир,-2.5e+2,z\n";
    for encoding in [Encoding::Utf8, Encoding::Windows1251] {
        let dir_path = dir.path().join(format!("{encoding:?}.csv"));
        let text = bytes.to_owned() + "\n" + suffix;
        let data = match encoding {
            Encoding::Utf8 => ("\u{feff}".to_owned() + &text).into_bytes(),
            Encoding::Windows1251 => {
                let (encoded, _, errors) = encoding_rs::WINDOWS_1251.encode(&text);
                assert!(!errors);
                encoded.into_owned()
            }
        };
        fs::write(&dir_path, &data).unwrap();
        let source = open(&dir_path, encoding, &DiskPolicy::default());
        let nav = index(&source);
        let rows = csv_reference(&data, encoding);
        for ignore_case in [false, true] {
            let spec = SortSpec {
                header: true,
                keys: vec![
                    SortKey {
                        column: 0,
                        ignore_case,
                        empty: Empty::First,
                        ..Default::default()
                    },
                    SortKey {
                        column: 1,
                        direction: Direction::Desc,
                        comparison: Comparison::Number,
                        empty: Empty::Last,
                        ..Default::default()
                    },
                ],
            };
            let base = order(&source, &nav, &spec, true);
            assert_eq!(base.origin(), SortOrigin::External);
            assert!(base.has_pages());
            let view = view(&base, &source, &nav);
            assert_eq!(
                row_ids(&view, &source, &nav, 0..view.len()),
                expected(&rows, &spec, &Default::default(), |_| true)
            );
        }
    }
}

#[test]
fn sql_missing_null_and_literal_null_are_sorted_and_tables_are_isolated() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dump.sql");
    fs::write(&path, "CREATE TABLE a.t (v TEXT, n TEXT); CREATE TABLE b.t (v TEXT, n TEXT); INSERT INTO a.t (n,v) VALUES ('9','Ёж'),('10','ёж'),('NULL',NULL),(NULL,'NULL'),('',''),('-1.5','ёж'); INSERT INTO a.t (n) VALUES ('2'); INSERT INTO b.t VALUES ('b',0),('a',1);").unwrap();
    let dump = SqlDump::open(&path, Encoding::Utf8).unwrap();
    let [a, b] = dump.tables() else {
        panic!("expected two SQL tables");
    };
    let rows = [
        [Some("Ёж"), Some("9")],
        [Some("ёж"), Some("10")],
        [None, Some("NULL")],
        [Some("NULL"), None],
        [Some(""), Some("")],
        [Some("ёж"), Some("-1.5")],
        [None, Some("2")],
    ]
    .into_iter()
    .map(|row| row.map(|s| s.map(str::to_owned)).to_vec())
    .collect::<Vec<_>>();
    let nav = RwLock::new(a.navigation());
    let next_nav = RwLock::new(b.navigation());
    let spec = SortSpec {
        header: false,
        keys: vec![
            SortKey {
                column: 0,
                ignore_case: true,
                empty: Empty::First,
                ..Default::default()
            },
            SortKey {
                column: 1,
                comparison: Comparison::Number,
                ..Default::default()
            },
        ],
    };
    let base = order(a, &nav, &spec, true);
    let sorted = view(&base, a, &nav);
    assert_eq!(
        row_ids(&sorted, a, &nav, 0..sorted.len()),
        expected(&rows, &spec, &Default::default(), |_| true)
    );
    assert!(View::project(base, b, &next_nav, &Default::default(), None, &control()).is_err());
    let other = order(b, &next_nav, &spec, true);
    let other_view = view(&other, b, &next_nav);
    assert_eq!(row_ids(&other_view, b, &next_nav, 0..2), [1, 0]);
    assert_eq!(files(dir.path(), ".order").len(), 2);
}

#[test]
fn filtered_incremental_edits_and_undo_redo_match_resorting_every_revision() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("edits.csv");
    let mut data = String::from("key,flag,note\n");
    for row in 1..=270 {
        use std::fmt::Write;
        writeln!(
            data,
            "{},{},{row}",
            row % 7,
            if row == 7 { "hidden" } else { "keep" }
        )
        .unwrap();
    }
    fs::write(&path, &data).unwrap();
    let source = open(&path, Encoding::Utf8, &DiskPolicy::default());
    let nav = index(&source);
    let original = csv_reference(data.as_bytes(), Encoding::Utf8);
    let spec = SortSpec {
        header: true,
        keys: vec![SortKey {
            comparison: Comparison::Number,
            ..Default::default()
        }],
    };
    let base = order(&source, &nav, &spec, true);
    let plan = CompiledFilter::compile(vec![vec![Condition {
        columns: vec![1],
        operator: Operator::Equals,
        value: "keep".into(),
        case_sensitive: true,
    }]])
    .unwrap();
    let state = Arc::<Mutex<SearchState>>::default();
    run_search(
        source.clone(),
        nav.clone(),
        Default::default(),
        plan,
        0,
        control(),
        state.clone(),
    )
    .unwrap();
    let mut delta = DeltaBuffer::new(8192, 8192);
    let mut sorted = View::project(
        base.clone(),
        &source,
        &nav,
        &delta.snapshot(),
        Some(&state),
        &control(),
    )
    .unwrap();
    let disk = files(dir.path(), ".order")[0].clone();
    let intact = fs::read(&disk).unwrap();
    let check = |sorted: &Arc<View>, delta: &DeltaBuffer| {
        let target = expected(&original, &spec, &delta.snapshot(), |r| {
            r[1].as_deref() == Some("keep")
        });
        let n = target.len() as u64;
        assert_eq!(sorted.len(), n);
        for range in [0..1, 127..129, n - 1..n, 0..n] {
            assert_eq!(
                row_ids(sorted, &source, &nav, range.clone()),
                target[range.start as usize..range.end as usize]
            );
        }
        assert!(Arc::ptr_eq(sorted.order(), &base));
        assert_eq!(fs::read(&disk).unwrap(), intact);
    };
    check(&sorted, &delta);
    let revise = |sorted: &Arc<View>, delta: &DeltaBuffer| {
        let (row, _) = delta.last_change().unwrap();
        let flag = delta
            .get(row, 1)
            .or(original[row as usize][1].as_deref())
            .unwrap();
        sorted
            .revise(
                &source,
                &nav,
                row,
                &delta.snapshot_row(row),
                Some(flag == "keep"),
                &control(),
            )
            .unwrap()
    };
    for (row, col, new) in [
        (15, 0, "-20"),
        (22, 0, "99"),
        (8, 0, "3"),
        (9, 0, "3"),
        (15, 0, "3"),
        (7, 1, "keep"),
        (14, 1, "hidden"),
        (8, 2, "new note"),
    ] {
        delta
            .set(
                row,
                col,
                original[row as usize][col].as_deref().unwrap(),
                new.into(),
            )
            .unwrap();
        sorted = revise(&sorted, &delta);
        check(&sorted, &delta);
    }
    for _ in 0..8 {
        assert!(delta.undo());
        sorted = revise(&sorted, &delta);
        check(&sorted, &delta);
    }
    for _ in 0..8 {
        assert!(delta.redo());
        sorted = revise(&sorted, &delta);
        check(&sorted, &delta);
    }
    let reopened = open(&path, Encoding::Utf8, &DiskPolicy::default());
    let reopened_nav = index(&reopened);
    let reopened_order = order(&reopened, &reopened_nav, &spec, true);
    assert_eq!(reopened_order.origin(), SortOrigin::Saved);
    let clean = view(&reopened_order, &reopened, &reopened_nav);
    assert_eq!(
        row_ids(&clean, &reopened, &reopened_nav, 0..clean.len()),
        expected(&original, &spec, &Default::default(), |_| true)
    );
}

#[test]
fn sorted_export_respects_edits_filter_and_native_escaping() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.csv");
    let data = b"\xef\xbb\xbfkey,status,note\r\n\"3\",keep,\"c\"\r\n2,drop,no\n4,keep,\"with\r\nnewline\"\n1,keep,\"last\"";
    fs::write(&path, data).unwrap();
    let source = open(&path, Encoding::Utf8, &DiskPolicy::default());
    let nav = index(&source);
    let spec = SortSpec {
        header: true,
        keys: vec![SortKey {
            comparison: Comparison::Number,
            ..Default::default()
        }],
    };
    let base = order(&source, &nav, &spec, true);
    let plan = CompiledFilter::compile(vec![vec![Condition {
        columns: vec![1],
        operator: Operator::Equals,
        value: "keep".into(),
        case_sensitive: true,
    }]])
    .unwrap();
    let mut delta = DeltaBuffer::new(4096, 4096);
    delta.set(2, 0, "2", "0".into()).unwrap();
    delta.set(2, 1, "drop", "keep".into()).unwrap();
    delta.set(3, 1, "keep", "drop".into()).unwrap();
    assert!(delta.undo());
    assert!(delta.redo());
    let filter_state = Arc::<Mutex<SearchState>>::default();
    run_search(
        source.clone(),
        nav.clone(),
        delta.snapshot(),
        plan.clone(),
        0,
        control(),
        filter_state.clone(),
    )
    .unwrap();
    let view = View::project(
        base.clone(),
        &source,
        &nav,
        &delta.snapshot(),
        Some(&filter_state),
        &control(),
    )
    .unwrap();
    assert_eq!(row_ids(&view, &source, &nav, 0..view.len()), [2, 4, 1]);
    let destination = dir.path().join("export.csv");
    run_sorted_export(
        SortedExport {
            table: source,
            index: nav,
            order: base,
            delta: delta.snapshot(),
            filter: Some(plan),
        },
        destination.clone(),
        control(),
        Arc::default(),
    )
    .unwrap();
    assert_eq!(
        fs::read(destination).unwrap(),
        b"\xef\xbb\xbfkey,status,note\r\n0,keep,no\n1,keep,\"last\"\n\"3\",keep,\"c\"\r\n"
    );
}

fn flip(path: &Path, at: usize) -> Vec<u8> {
    let intact = fs::read(path).unwrap();
    let mut broken = intact.clone();
    broken[at] ^= 0x40;
    fs::write(path, broken).unwrap();
    intact
}

#[test]
fn order_and_pages_use_long_paths_and_fall_back_on_corrupt_or_missing_objects() {
    let dir = tempfile::tempdir().unwrap();
    let hdd = dir.path().join("h".repeat(128));
    let ssd = dir.path().join("s".repeat(108));
    fs::create_dir(&ssd).unwrap();
    let path = dir.path().join("data.csv");
    let data = (0..129u64)
        .map(|row| format!("{},row{row}\n", row % 5))
        .collect::<String>();
    fs::write(&path, data.as_bytes()).unwrap();
    let limited = DiskPolicy {
        hdd: Some(hdd.clone()),
        ssd: Some(ssd.clone()),
        file_quota: 1,
        total_quota: 1,
        ..Default::default()
    };
    let source = open(&path, Encoding::Utf8, &limited);
    let nav = index(&source);
    let spec = SortSpec {
        header: false,
        keys: vec![SortKey {
            comparison: Comparison::Number,
            ..Default::default()
        }],
    };
    let want = expected(
        &csv_reference(data.as_bytes(), Encoding::Utf8),
        &spec,
        &Default::default(),
        |_| true,
    );
    let base = order(&source, &nav, &spec, true);
    assert!(base.has_pages());
    assert!(!base.on_ssd());
    assert!(files(&ssd, ".order").is_empty());
    let page_path = &files(&hdd, ".pages")[0];
    let order_path = &files(&hdd, ".order")[0];
    let shown = view(&base, &source, &nav);
    let check = || assert_eq!(row_ids(&shown, &source, &nav, 0..129), want);
    check();
    let intact_pages = flip(page_path, 0);
    check();
    fs::remove_file(page_path).unwrap();
    check();
    fs::write(page_path, &intact_pages).unwrap();
    let intact_order = flip(order_path, 0);
    let error = shown
        .visit(
            &source,
            &nav,
            0..1,
            |_| Ok(()),
            |_, _| panic!("damaged order emitted a row"),
        )
        .unwrap_err();
    assert!(error.to_string().contains("Повреждён блок порядка"));
    fs::write(order_path, &intact_order).unwrap();
    flip(order_path, intact_order.len() - 1);
    let rebuilt = order(&source, &nav, &spec, true);
    assert_eq!(rebuilt.origin(), SortOrigin::External);
    drop(source);

    let policy = DiskPolicy {
        hdd: Some(hdd.clone()),
        ssd: Some(ssd.clone()),
        ..Default::default()
    };
    let source = open(&path, Encoding::Utf8, &policy);
    let nav = index(&source);
    let hot = order(&source, &nav, &spec, true);
    assert!(hot.on_ssd());
    assert!(files(&ssd, ".pages").is_empty());
    let hot_path = &files(&ssd, ".order")[0];
    let hot_view = view(&hot, &source, &nav);
    flip(hot_path, 0);
    assert_eq!(row_ids(&hot_view, &source, &nav, 127..129), want[127..]);
    fs::remove_file(hot_path).unwrap();
    assert_eq!(row_ids(&hot_view, &source, &nav, 0..129), want);
    let modified = data.replace("0,row0", "9,row0");
    let previous_time = path.metadata().unwrap().modified().unwrap();
    drop(source);
    fs::rename(&path, dir.path().join("old.csv")).unwrap();
    fs::write(&path, modified.as_bytes()).unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(previous_time)
        .unwrap();
    let changed = open(&path, Encoding::Utf8, &policy);
    let changed_nav = index(&changed);
    assert!(View::project(
        hot,
        &changed,
        &changed_nav,
        &Default::default(),
        None,
        &control()
    )
    .is_err());
    let rebuilt = order(&changed, &changed_nav, &spec, false);
    assert_eq!(rebuilt.origin(), SortOrigin::External);
    let display = view(&rebuilt, &changed, &changed_nav);
    assert_eq!(
        row_ids(&display, &changed, &changed_nav, 0..129),
        expected(
            &csv_reference(modified.as_bytes(), Encoding::Utf8),
            &spec,
            &Default::default(),
            |_| true
        )
    );
}

#[test]
fn dictionary_cardinality_and_empty_header_edges_match_the_reference() {
    let dir = tempfile::tempdir().unwrap();
    let policy = DiskPolicy::default();
    let spec = SortSpec {
        header: false,
        keys: vec![SortKey {
            direction: Direction::Desc,
            ..Default::default()
        }],
    };
    for (count, origin) in [(96, SortOrigin::Dictionary), (97, SortOrigin::External)] {
        let path = dir.path().join(format!("keys-{count}.csv"));
        let data = (0..256 * count)
            .map(|row| format!("key{:04}\n", row % count))
            .collect::<String>();
        fs::write(&path, &data).unwrap();
        let source = open(&path, Encoding::Utf8, &policy);
        let nav = index(&source);
        let n = nav.read().unwrap().rows();
        build(
            source.clone(),
            n,
            &IoScheduler::default(),
            &control(),
            &BuildProgress::default(),
        )
        .unwrap();
        let base = order(&source, &nav, &spec, count == 96);
        assert_eq!(base.origin(), origin);
        let shown = view(&base, &source, &nav);
        assert_eq!(
            row_ids(&shown, &source, &nav, 0..n),
            expected(
                &csv_reference(data.as_bytes(), Encoding::Utf8),
                &spec,
                &Default::default(),
                |_| true
            )
        );
    }
    for n in [0, 1, 127, 128, 129, 65_535, 65_536, 65_537] {
        let path = dir.path().join(format!("rows-{n}.csv"));
        let data = b"z\n".repeat(n);
        fs::write(&path, &data).unwrap();
        let source = open(&path, Encoding::Utf8, &policy);
        let nav = index(&source);
        for header in [false, true] {
            let spec = SortSpec {
                header,
                ..spec.clone()
            };
            let base = order(&source, &nav, &spec, n <= 129);
            let shown = view(&base, &source, &nav);
            let skip = u64::from(header && n != 0);
            assert_eq!(shown.len(), n as u64 - skip);
            assert!(row_ids(&shown, &source, &nav, 0..shown.len())
                .into_iter()
                .eq(skip..n as u64));
        }
    }
}

#[test]
fn cancelling_an_admitted_sort_releases_ram_and_temporary_files() {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cancel.csv");
    fs::write(&path, b"1,a\n".repeat(8193)).unwrap();
    let policy = DiskPolicy::default();
    let source = open(&path, Encoding::Utf8, &policy);
    let nav = index(&source);
    let progress = Arc::<Mutex<exeditor::jobs::JobProgress>>::default();
    let guard = progress.lock().unwrap();
    let before = policy.budget.used();
    let control = control();
    let timeout = Duration::from_secs(5);
    let (done, finished) = mpsc::channel();
    let worker = std::thread::spawn({
        let (source, nav, control, progress) = (
            source.clone(),
            nav.clone(),
            control.clone(),
            progress.clone(),
        );
        move || {
            let spec = SortSpec {
                header: false,
                keys: vec![SortKey::default()],
            };
            let result = Order::prepare(&source, &nav, spec, true, &control, &progress);
            done.send(result).ok().unwrap();
        }
    });
    let deadline = Instant::now() + timeout;
    while policy.budget.used() == before {
        assert!(Instant::now() < deadline, "worker never reserved memory");
        std::thread::sleep(Duration::from_millis(1));
    }
    control.set_paused(true);
    drop(guard);
    let mut page = source.reader();
    let first = page.next_record(0).unwrap().unwrap();
    assert_eq!(first.bytes, b"1,a");
    assert!(matches!(
        finished.recv_timeout(Duration::from_millis(75)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    control.cancel();
    let error = finished.recv_timeout(timeout).unwrap().err().unwrap();
    assert!(error.to_string().contains("отменена"));
    worker.join().unwrap();
    assert_eq!(policy.budget.used(), before);
    for suffix in [".order", ".pages", ".partial"] {
        assert!(files(dir.path(), suffix).is_empty());
    }
    fn no_runs(path: &Path) {
        for entry in fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                assert!(!entry.file_name().to_string_lossy().starts_with("runs-"));
                no_runs(&entry.path());
            }
        }
    }
    no_runs(dir.path());
}

#[test]
fn sorted_export_preserves_a_literal_bom_and_supplies_the_missing_separator() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("original.csv");
    fs::write(&path, "z,2\r\n\u{feff}a,1").unwrap();
    let source = open(&path, Encoding::Utf8, &DiskPolicy::default());
    let index = index(&source);
    let spec = SortSpec {
        header: false,
        keys: vec![SortKey {
            column: 1,
            comparison: Comparison::Number,
            ..Default::default()
        }],
    };
    let order = order(&source, &index, &spec, false);
    let destination = dir.path().join("output.csv");
    run_sorted_export(
        SortedExport {
            table: source,
            index,
            order,
            delta: Default::default(),
            filter: None,
        },
        destination.clone(),
        control(),
        Arc::default(),
    )
    .unwrap();
    let result = fs::read(destination).unwrap();
    assert_eq!(result, "\u{feff}\u{feff}a,1\nz,2\r\n".as_bytes());
    assert_eq!(
        csv_reference(&result, Encoding::Utf8)[0][0].as_deref(),
        Some("\u{feff}a")
    );
}

#[test]
fn wide_keys_across_mmap_keep_the_same_payload_with_and_without_pages() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wide.csv");
    let mut bytes = b"A,small\n\"n".to_vec();
    bytes.resize(4 * 1024 * 1024 + 128, b'x');
    bytes.extend_from_slice(b"b\",first\r\n\"n");
    bytes.resize(exeditor::storage::WINDOW_BYTES + 128, b'x');
    bytes.extend_from_slice(b"a\",last");
    fs::write(&path, &bytes).unwrap();
    let source = open(&path, Encoding::Utf8, &DiskPolicy::default());
    let nav = index(&source);
    let rows = csv_reference(&bytes, Encoding::Utf8);
    let spec = SortSpec {
        header: false,
        keys: vec![SortKey::default()],
    };
    let base = order(&source, &nav, &spec, true);
    let sorted = view(&base, &source, &nav);
    let ids = expected(&rows, &spec, &Default::default(), |_| true);
    let check = || {
        let mut observed = Vec::new();
        sorted
            .visit(
                &source,
                &nav,
                0..3,
                |_| Ok(()),
                |row, frame| {
                    let decoded = source.decode(frame)?;
                    assert!(decoded
                        .iter()
                        .map(|s| Some(s.as_str()))
                        .eq(rows[row as usize].iter().map(Option::as_deref)));
                    observed.push(row);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(observed, ids);
    };
    check();
    fs::remove_file(&files(dir.path(), ".pages")[0]).unwrap();
    check();
    let empty = Arc::<Mutex<SearchState>>::default();
    let plan = CompiledFilter::compile(vec![vec![Condition {
        columns: vec![1],
        operator: Operator::Equals,
        value: "absent".into(),
        case_sensitive: true,
    }]])
    .unwrap();
    run_search(
        source.clone(),
        nav.clone(),
        Default::default(),
        plan,
        0,
        control(),
        empty.clone(),
    )
    .unwrap();
    let no_rows = View::project(
        base,
        &source,
        &nav,
        &Default::default(),
        Some(&empty),
        &control(),
    )
    .unwrap();
    assert!(no_rows.is_empty());
    assert!(row_ids(&no_rows, &source, &nav, 0..0).is_empty());
}

#[test]
fn dictionary_handles_long_runs_and_missing_values_without_losing_row_ids() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("runs.csv");
    let data = [
        b"yes,a\r\n".repeat(512),
        b"yes\n".repeat(512),
        b"yes,b\n".repeat(512),
        b"yes,\n".repeat(512),
    ]
    .concat();
    fs::write(&path, &data).unwrap();
    let source = open(&path, Encoding::Utf8, &DiskPolicy::default());
    let nav = index(&source);
    build(
        source.clone(),
        2048,
        &IoScheduler::default(),
        &control(),
        &BuildProgress::default(),
    )
    .unwrap();
    let spec = SortSpec {
        header: false,
        keys: vec![SortKey {
            column: 1,
            empty: Empty::First,
            ..Default::default()
        }],
    };
    let base = order(&source, &nav, &spec, false);
    assert_eq!(base.origin(), SortOrigin::Dictionary);
    let shown = view(&base, &source, &nav);
    let expect = expected(
        &csv_reference(&data, Encoding::Utf8),
        &spec,
        &Default::default(),
        |_| true,
    );
    assert_eq!(row_ids(&shown, &source, &nav, 0..2048), expect);
}

#[test]
fn cancelled_sorted_export_removes_the_partially_written_file_and_returns_ram() {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.csv");
    let destination = dir.path().join("cancelled.csv");
    let line = b"1,unchanged payload for sorted export\n";
    fs::write(&path, line.repeat(55_000)).unwrap();
    let policy = DiskPolicy::default();
    let source = open(&path, Encoding::Utf8, &policy);
    let index = index(&source);
    let spec = SortSpec {
        header: false,
        keys: vec![SortKey::default()],
    };
    let order = order(&source, &index, &spec, false);
    let before = policy.budget.used();
    let worker_control = Arc::new(JobControl::new(IoMode::Quiet));
    let timeout = Duration::from_secs(5);
    let (done, finished) = mpsc::channel();
    let worker = std::thread::spawn({
        let (table, index, order, destination, worker_control) = (
            source.clone(),
            index.clone(),
            order.clone(),
            destination.clone(),
            worker_control.clone(),
        );
        move || {
            let result = run_sorted_export(
                SortedExport {
                    table,
                    index,
                    order,
                    delta: Default::default(),
                    filter: None,
                },
                destination,
                worker_control,
                Arc::default(),
            );
            done.send(result).ok().unwrap();
        }
    });
    let deadline = Instant::now() + timeout;
    let wrote = loop {
        if files(dir.path(), ".partial")
            .iter()
            .any(|file| file.metadata().is_ok_and(|m| m.len() > 0))
        {
            break true;
        }
        if Instant::now() >= deadline || worker.is_finished() {
            break false;
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    worker_control.cancel();
    let result = finished.recv_timeout(timeout).unwrap();
    worker.join().unwrap();
    assert!(wrote, "export did not reach a partial write: {result:?}");
    assert!(result.unwrap_err().to_string().contains("отменена"));
    assert!(!destination.exists());
    assert!(files(dir.path(), ".partial").is_empty());
    assert_eq!(policy.budget.used(), before);
}

#[test]
fn unavailable_hdd_leaves_input_and_navigation_usable_and_releases_ram() {
    use exeditor::records::RecordCursor;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.csv");
    let occupied = dir.path().join("cache-root");
    fs::write(&path, b"2,b\n1,a\n").unwrap();
    fs::write(&occupied, b"reserved").unwrap();
    let policy = DiskPolicy {
        hdd: Some(occupied.clone()),
        ..Default::default()
    };
    let source = open(&path, Encoding::Utf8, &policy);
    let index = index(&source);
    let before = policy.budget.used();
    let spec = SortSpec {
        header: false,
        keys: vec![SortKey::default()],
    };
    assert!(Order::prepare(&source, &index, spec, true, &control(), &Mutex::default()).is_err());
    assert_eq!(policy.budget.used(), before);
    assert_eq!(index.read().unwrap().rows(), 2);
    assert_eq!(source.reader().read_at(4).unwrap().unwrap().bytes, b"1,a");
    assert_eq!(fs::read(occupied).unwrap(), b"reserved");
}
