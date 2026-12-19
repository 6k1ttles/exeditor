use exeditor::budget::BASE_BYTES;
use exeditor::cache::{build, prepare, Accelerator, BuildProgress, DiskPolicy, IoScheduler};
use exeditor::delta::{DeltaBuffer, DeltaSnapshot};
use exeditor::filter::{CompiledFilter, Condition, Operator};
use exeditor::index::SparseIndex;
use exeditor::jobs::{
    run_filtered_export, run_index, run_search, run_table_search, IoMode, JobControl, SearchOrigin,
    SearchState,
};
use exeditor::records::{RecordCursor, RecordSource};
use exeditor::sql::SqlDump;
use exeditor::storage::{CsvOptions, Encoding, Source, WINDOW_BYTES};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

fn fast() -> Arc<JobControl> {
    Arc::new(JobControl::new(IoMode::Fast))
}

fn filter(columns: &[usize], operator: Operator, value: &str) -> CompiledFilter {
    CompiledFilter::compile(vec![vec![Condition {
        columns: columns.to_vec(),
        operator,
        value: value.into(),
        case_sensitive: true,
    }]])
    .unwrap()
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
    let index = Arc::new(RwLock::new(SparseIndex::open(source)));
    if index.read().unwrap().needs_index_job() {
        run_index(source.clone(), index.clone(), fast(), Arc::default()).unwrap();
    }
    assert!(index.read().unwrap().complete());
    index
}

fn csv_search(
    source: &Arc<Source>,
    index: &Arc<RwLock<SparseIndex>>,
    plan: &CompiledFilter,
    delta: DeltaSnapshot,
) -> SearchState {
    let state = Arc::<Mutex<SearchState>>::default();
    run_search(
        source.clone(),
        index.clone(),
        delta,
        plan.clone(),
        32,
        fast(),
        state.clone(),
    )
    .unwrap();
    Arc::try_unwrap(state).ok().unwrap().into_inner().unwrap()
}

fn sql_search<S: RecordSource>(
    table: &Arc<S>,
    plan: &CompiledFilter,
    delta: DeltaSnapshot,
) -> SearchState {
    let state = Arc::<Mutex<SearchState>>::default();
    run_table_search(
        table.clone(),
        delta,
        plan.clone(),
        32,
        fast(),
        state.clone(),
    )
    .unwrap();
    Arc::try_unwrap(state).ok().unwrap().into_inner().unwrap()
}

fn check(state: &SearchState, rows: u64, bytes: u64, matches: &[(u64, u64)]) {
    assert!(state.progress.done);
    assert_eq!(state.progress.error, None);
    assert_eq!(
        (
            state.progress.rows,
            state.progress.bytes,
            state.progress.matches
        ),
        (rows, bytes, matches.len() as u64)
    );
    assert_eq!(state.bitmap.rows(), rows);
    for row in 0..rows {
        assert_eq!(
            state.bitmap.get(row),
            Some(matches.iter().any(|&(hit, _)| hit == row)),
            "row {row}"
        );
    }
    for (rank, &(row, _)) in matches.iter().enumerate() {
        assert_eq!(state.bitmap.select(rank as u64), Some(row));
    }
    assert_eq!(state.bitmap.select(matches.len() as u64), None);
    assert!(state
        .hits
        .iter()
        .map(|pos| (pos.row, pos.offset))
        .eq(matches.iter().copied().take(32)));
}

fn files_named(dir: &Path, suffix: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                found.extend(files_named(&entry.path(), suffix));
            } else if entry.file_name().to_string_lossy().ends_with(suffix) {
                found.push(entry.path());
            }
        }
    }
    found
}

#[test]
fn csv_first_mask_never_persists_delta_from_source_or_columns() {
    for use_columns in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input.csv");
        // Mixed terminators and predictable byte positions for the visible hits.
        let data = b"no,x\r\nyes,x\nyes,y";
        fs::write(&path, data).unwrap();
        let policy = DiskPolicy::default();
        let source = open(&path, Encoding::Utf8, &policy);
        let map = index(&source);
        if use_columns {
            build(
                source.clone(),
                3,
                &IoScheduler::default(),
                &fast(),
                &BuildProgress::default(),
            )
            .unwrap();
        }
        let plan = filter(&[0], Operator::Equals, "yes");
        let mut delta = DeltaBuffer::new(4096, 4096);
        delta.set(0, 0, "no", "yes".into()).unwrap();
        delta.set(1, 0, "yes", "no".into()).unwrap();
        delta.set(1, 1, "x", "independent".into()).unwrap();
        let first = csv_search(&source, &map, &plan, delta.snapshot());
        assert_eq!(
            first.origin,
            if use_columns {
                SearchOrigin::Columns
            } else {
                SearchOrigin::Source
            }
        );
        check(&first, 3, data.len() as u64, &[(0, 0), (2, 12)]);
        let masks = files_named(dir.path(), ".mask");
        assert_eq!(masks.len(), 1);
        let mask = fs::read(&masks[0]).unwrap();
        assert!(delta.undo());
        assert!(delta.undo());
        check(
            &csv_search(&source, &map, &plan, delta.snapshot()),
            3,
            data.len() as u64,
            &[(0, 0), (1, 6), (2, 12)],
        );
        assert!(delta.redo());
        check(
            &csv_search(&source, &map, &plan, delta.snapshot()),
            3,
            data.len() as u64,
            &[(0, 0), (2, 12)],
        );
        let output = dir.path().join("export.csv");
        run_filtered_export(
            source.clone(),
            delta.snapshot(),
            Some(plan.clone()),
            false,
            output.clone(),
            fast(),
            Arc::default(),
        )
        .unwrap();
        assert_eq!(fs::read(output).unwrap(), b"yes,x\r\nyes,y");
        drop((first, source));
        let reopened = open(&path, Encoding::Utf8, &policy);
        let clean = csv_search(&reopened, &index(&reopened), &plan, Default::default());
        assert_eq!(clean.origin, SearchOrigin::Mask);
        check(&clean, 3, data.len() as u64, &[(1, 6), (2, 12)]);
        assert_eq!(fs::read(&masks[0]).unwrap(), mask);
    }
}

fn frame_bytes<S: RecordSource>(table: &Arc<S>) -> u64 {
    let mut cursor = table.cursor();
    let mut offset = 0;
    let mut bytes = 0;
    while let Some(record) = cursor.read_at(offset).unwrap() {
        bytes += record.bytes.len() as u64;
        offset = record.next_offset;
    }
    bytes
}

#[test]
fn first_sql_masks_store_unedited_rows_and_isolate_equal_display_names() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.sql");
    fs::write(&path, "CREATE TABLE a.t (v TEXT, n INT); CREATE TABLE \"a.t\" (v TEXT, n INT); INSERT INTO a.t (n,v) VALUES (0,'no'),(1,'yes'); INSERT INTO \"a.t\" VALUES ('yes',0),('no',1);").unwrap();
    let policy = DiskPolicy::default();
    let open_dump = || SqlDump::scan(open(&path, Encoding::Utf8, &policy), |_| Ok(())).unwrap();
    let dump = open_dump();
    let [a, b] = dump.tables() else {
        panic!("expected two SQL tables");
    };
    assert_eq!(a.name(), b.name());
    let a_bytes = frame_bytes(a);
    let b_bytes = frame_bytes(b);
    build(
        a.clone(),
        2,
        &IoScheduler::default(),
        &fast(),
        &BuildProgress::default(),
    )
    .unwrap();
    let mut delta = DeltaBuffer::new(4096, 4096);
    delta.set(0, 0, "no", "yes".into()).unwrap();
    delta.set(1, 0, "yes", "no".into()).unwrap();
    let plan = filter(&[0], Operator::Equals, "yes");
    let first = sql_search(a, &plan, delta.snapshot());
    assert_eq!(first.origin, SearchOrigin::Columns);
    check(&first, 2, a_bytes, &[(0, 0)]);
    let first_b = sql_search(b, &plan, Default::default());
    assert_eq!(first_b.origin, SearchOrigin::Source);
    check(&first_b, 2, b_bytes, &[(0, 0)]);
    assert_eq!(files_named(dir.path(), ".mask").len(), 2);
    drop((first, first_b, dump));
    let reopened = open_dump();
    for (table, bytes, expected) in [(0, a_bytes, [(1, 1)]), (1, b_bytes, [(0, 0)])] {
        let clean = sql_search(&reopened.tables()[table], &plan, Default::default());
        assert_eq!(clean.origin, SearchOrigin::Mask);
        check(&clean, 2, bytes, &expected);
    }
}

fn flip(path: &Path, at: usize) -> Vec<u8> {
    let original = fs::read(path).unwrap();
    let mut broken = original.clone();
    broken[at] ^= 0x40;
    fs::write(path, broken).unwrap();
    original
}

#[test]
fn corrupted_metadata_and_lz4_columns_fall_back_to_the_source() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("compressed.csv");
    let mut data = String::new();
    let expected_offset = (0..4097)
        .map(|row| {
            use std::fmt::Write;
            let offset = data.len();
            writeln!(data, "{}{row:04}", "a".repeat(72)).unwrap();
            offset
        })
        .last()
        .unwrap();
    fs::write(&path, &data).unwrap();
    let source = open(&path, Encoding::Utf8, &DiskPolicy::default());
    let map = index(&source);
    build(
        source.clone(),
        4097,
        &IoScheduler::default(),
        &fast(),
        &BuildProgress::default(),
    )
    .unwrap();
    let plan = filter(&[0], Operator::EndsWith, "4096");
    let manifest = &files_named(dir.path(), "manifest")[0];
    let groups = &files_named(dir.path(), "groups.dir")[0];
    let pack = &files_named(dir.path(), "columns.pack")[0];
    let packed = fs::read(pack).unwrap();
    assert_eq!(packed[4], 4, "expected an actual LZ4 column block");
    for (object, byte, origin) in [
        (manifest, 12, SearchOrigin::Source),
        (groups, 60, SearchOrigin::Source),
        (pack, 5 + 4097 * 4 + 1, SearchOrigin::Columns),
    ] {
        let saved = flip(object, byte);
        let state = csv_search(&source, &map, &plan, Default::default());
        assert_eq!(state.origin, origin);
        check(
            &state,
            4097,
            data.len() as u64,
            &[(4096, expected_offset as u64)],
        );
        fs::write(object, saved).unwrap();
        fs::remove_file(&files_named(dir.path(), ".mask")[0]).unwrap();
    }
    let budget = &source.policy().budget;
    let baseline = budget.used();
    let pressure = budget
        .reserve(BASE_BYTES - baseline - 160 * 1024 * 1024)
        .unwrap();
    let state = csv_search(&source, &map, &plan, Default::default());
    assert_eq!(state.origin, SearchOrigin::Source);
    check(
        &state,
        4097,
        data.len() as u64,
        &[(4096, expected_offset as u64)],
    );
    drop((state, pressure));
    assert_eq!(budget.used(), baseline);
}

fn csv_reference(bytes: &[u8], encoding: Encoding) -> Vec<(u64, u64)> {
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(bytes);
    let mut record = csv::ByteRecord::new();
    let mut found = Vec::new();
    let mut row = 0;
    let mut offset = 0;
    while reader.read_byte_record(&mut record).unwrap() {
        if let Some(value) = record.get(1) {
            let value = match encoding {
                Encoding::Utf8 => std::str::from_utf8(value).unwrap(),
                Encoding::Windows1251 => {
                    // This fixture's only matching CP1251 prefix is Ёж.
                    if value.starts_with(&[0xa8, 0xe6]) {
                        "Ёж"
                    } else {
                        ""
                    }
                }
            };
            if value.starts_with("Ёж") {
                found.push((row, offset));
            }
        }
        let end = reader.position().byte() as usize;
        offset = (end
            + usize::from(end > 0 && bytes[end - 1] == b'\r' && bytes.get(end) == Some(&b'\n')))
            as u64;
        row += 1;
    }
    found
}

#[test]
fn csv_group_sizes_and_mmap_crossings_match_hdd_and_hot_masks() {
    let dir = tempfile::tempdir().unwrap();
    let ssd = dir.path().join("ssd");
    fs::create_dir(&ssd).unwrap();
    let policy = DiskPolicy {
        ssd: Some(ssd.clone()),
        ..Default::default()
    };
    let plan = filter(&[1], Operator::StartsWith, "Ёж");
    let source_cases = [0, 1, 65_535, 65_536, 65_537];
    for (i, rows) in source_cases.into_iter().enumerate() {
        let path = dir.path().join(format!("rows-{i}.csv"));
        let data = b"n,z\n".repeat(rows);
        fs::write(&path, &data).unwrap();
        let source = open(&path, Encoding::Utf8, &policy);
        let map = index(&source);
        let outcome = build(
            source.clone(),
            rows as u64,
            &IoScheduler::default(),
            &fast(),
            &BuildProgress::default(),
        )
        .unwrap();
        assert!(outcome.mirrored);
        let state = csv_search(&source, &map, &plan, Default::default());
        assert_eq!(state.origin, SearchOrigin::Columns);
        check(&state, rows as u64, data.len() as u64, &[]);
        let hot = csv_search(&source, &map, &plan, Default::default());
        assert_eq!(hot.origin, SearchOrigin::HotMask);
        check(&hot, rows as u64, data.len() as u64, &[]);
    }

    for encoding in [Encoding::Utf8, Encoding::Windows1251] {
        let path = dir.path().join(format!("{encoding:?}.csv"));
        let encode = |text: &str| match encoding {
            Encoding::Utf8 => text.as_bytes().to_vec(),
            Encoding::Windows1251 => {
                let (bytes, _, replaced) = encoding_rs::WINDOWS_1251.encode(text);
                assert!(!replaced);
                bytes.into_owned()
            }
        };
        let mut data = Vec::new();
        if encoding == Encoding::Utf8 {
            data.extend_from_slice(b"\xef\xbb\xbf");
        }
        data.extend_from_slice(b"id,value\r\nempty,\nmissing\n");
        data.extend(encode("long,\"Ёж"));
        data.resize(WINDOW_BYTES - 1, b'x');
        data.extend(encode("\"\"текст\r\nконец\",z\r\nlast,Ёж"));
        let expected = csv_reference(&data, encoding);
        assert_eq!(expected.len(), 2);
        fs::write(&path, &data).unwrap();
        let source = open(&path, encoding, &policy);
        let map = index(&source);
        let cold = csv_search(
            &source,
            &Arc::new(RwLock::new(SparseIndex::new(8))),
            &plan,
            Default::default(),
        );
        assert_eq!(cold.origin, SearchOrigin::Source);
        check(&cold, 5, data.len() as u64, &expected);
        build(
            source.clone(),
            5,
            &IoScheduler::default(),
            &fast(),
            &BuildProgress::default(),
        )
        .unwrap();
        let columns = csv_search(&source, &map, &plan, Default::default());
        assert_eq!(columns.origin, SearchOrigin::Columns);
        check(&columns, 5, data.len() as u64, &expected);
        let hot = csv_search(&source, &map, &plan, Default::default());
        assert_eq!(hot.origin, SearchOrigin::HotMask);
        check(&hot, 5, data.len() as u64, &expected);
        prepare_object(&source, 5, Accelerator::Rows);
        let record = filter(&[], Operator::RecordContains, "\"\"текст\r\nконец");
        let cached = csv_search(&source, &map, &record, Default::default());
        assert_eq!(cached.origin, SearchOrigin::Rows);
        check(&cached, 5, data.len() as u64, &expected[..1]);
    }
    assert!(files_named(&ssd, "columns.pack").is_empty());
}

#[test]
fn replaced_same_size_source_invalidates_columns_and_masks() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.csv");
    fs::write(&path, b"yes,a\nnoo,b\n").unwrap();
    let mtime = path.metadata().unwrap().modified().unwrap();
    let policy = DiskPolicy::default();
    let plan = filter(&[0], Operator::Equals, "yes");
    {
        let source = open(&path, Encoding::Utf8, &policy);
        let map = index(&source);
        build(
            source.clone(),
            2,
            &IoScheduler::default(),
            &fast(),
            &BuildProgress::default(),
        )
        .unwrap();
        check(
            &csv_search(&source, &map, &plan, Default::default()),
            2,
            12,
            &[(0, 0)],
        );
    }
    fs::rename(&path, dir.path().join("old.csv")).unwrap();
    fs::write(&path, b"noo,a\nyes,b\n").unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    let source = open(&path, Encoding::Utf8, &policy);
    let state = csv_search(&source, &index(&source), &plan, Default::default());
    assert_eq!(state.origin, SearchOrigin::Source);
    check(&state, 2, 12, &[(1, 6)]);
    assert_eq!(files_named(dir.path(), ".mask").len(), 2);
}

#[test]
fn unavailable_or_full_ssd_falls_back_to_the_hdd() {
    let dir = tempfile::tempdir().unwrap();
    for (name, quota) in [("missing", 4096), ("file", 4096), ("full", 1)] {
        let ssd = dir.path().join(name);
        if name == "file" {
            fs::write(&ssd, b"reserved").unwrap();
        }
        if name == "full" {
            fs::create_dir(&ssd).unwrap();
        }
        let hdd = dir.path().join(format!("hdd-{name}"));
        let policy = DiskPolicy {
            hdd: Some(hdd.clone()),
            ssd: Some(ssd.clone()),
            file_quota: quota,
            total_quota: quota,
            ..Default::default()
        };
        let path = dir.path().join(format!("{name}.csv"));
        fs::write(&path, b"yes,a\nnoo,b\n").unwrap();
        let source = open(&path, Encoding::Utf8, &policy);
        let map = index(&source);
        let built = build(
            source.clone(),
            2,
            &IoScheduler::default(),
            &fast(),
            &BuildProgress::default(),
        )
        .unwrap();
        assert!(!built.mirrored);
        let plan = filter(&[0], Operator::Equals, "yes");
        check(
            &csv_search(&source, &map, &plan, Default::default()),
            2,
            12,
            &[(0, 0)],
        );
        let next = csv_search(&source, &map, &plan, Default::default());
        assert_eq!(next.origin, SearchOrigin::Mask);
        check(&next, 2, 12, &[(0, 0)]);
        assert_eq!(files_named(&hdd, ".mask").len(), 1);
        assert!(files_named(&ssd, ".mask").is_empty());
    }
    let hdd = dir.path().join("read-only-hdd");
    fs::write(&hdd, b"reserved").unwrap();
    let path = dir.path().join("without-cache.csv");
    fs::write(&path, b"yes,a\nnoo,b\n").unwrap();
    let policy = DiskPolicy {
        hdd: Some(hdd),
        ..Default::default()
    };
    let source = open(&path, Encoding::Utf8, &policy);
    let map = index(&source);
    assert!(build(
        source.clone(),
        2,
        &IoScheduler::default(),
        &fast(),
        &BuildProgress::default()
    )
    .is_err());
    let state = csv_search(
        &source,
        &map,
        &filter(&[0], Operator::Equals, "yes"),
        Default::default(),
    );
    assert_eq!(state.origin, SearchOrigin::Source);
    check(&state, 2, 12, &[(0, 0)]);
}

#[test]
fn sql_pack_and_both_mask_tiers_match_sqlite_and_reject_corrupt_masks() {
    let dir = tempfile::tempdir().unwrap();
    let ssd = dir.path().join("hot");
    let hdd = dir.path().join("primary");
    fs::create_dir(&ssd).unwrap();
    let path = dir.path().join("reference.sql");
    fs::write(&path, include_bytes!("fixtures/sql-reference.sql")).unwrap();
    let policy = DiskPolicy {
        ssd: Some(ssd.clone()),
        hdd: Some(hdd.clone()),
        ..Default::default()
    };
    let dump = SqlDump::scan(open(&path, Encoding::Utf8, &policy), |_| Ok(())).unwrap();
    let plan = CompiledFilter::compile(vec![
        vec![
            Condition {
                columns: vec![0],
                operator: Operator::GreaterOrEqual,
                value: "2.56e2".into(),
                case_sensitive: true,
            },
            Condition {
                columns: vec![1, 2],
                operator: Operator::Regex,
                value: "^ёж$".into(),
                case_sensitive: false,
            },
        ],
        vec![Condition {
            columns: vec![2],
            operator: Operator::Equals,
            value: "NULL".into(),
            case_sensitive: true,
        }],
    ])
    .unwrap();
    let mut reference = [Vec::new(), Vec::new(), Vec::new()];
    let mut reference_counts = [0; 3];
    let mut reader = csv::Reader::from_reader(&include_bytes!("fixtures/sql-reference.csv")[..]);
    for row in reader.records() {
        let row = row.unwrap();
        let table = row[0].parse::<usize>().unwrap();
        let ordinal = reference_counts[table];
        reference_counts[table] += 1;
        let id = row[1].parse::<u64>().unwrap();
        if (id >= 256 && (row[2].eq("Ёж") || row[3].eq("Ёж"))) || row[3].eq("NULL") {
            reference[table].push((ordinal, ordinal));
        }
    }
    for (i, table) in dump.tables().iter().enumerate() {
        let current_hdd = files_named(&hdd, ".mask");
        let current_ssd = files_named(&ssd, ".mask");
        let rows = reference_counts[i];
        let bytes = frame_bytes(table);
        assert!(
            build(
                table.clone(),
                rows,
                &IoScheduler::default(),
                &fast(),
                &BuildProgress::default()
            )
            .unwrap()
            .mirrored
        );
        let packed = sql_search(table, &plan, Default::default());
        assert_eq!(packed.origin, SearchOrigin::Columns);
        check(&packed, rows, bytes, &reference[i]);
        let hot = sql_search(table, &plan, Default::default());
        assert_eq!(hot.origin, SearchOrigin::HotMask);
        check(&hot, rows, bytes, &reference[i]);
        let primary = files_named(&hdd, ".mask")
            .into_iter()
            .find(|p| !current_hdd.contains(p))
            .unwrap();
        let mirror = files_named(&ssd, ".mask")
            .into_iter()
            .find(|p| !current_ssd.contains(p))
            .unwrap();
        flip(&mirror, 0);
        let disk = sql_search(table, &plan, Default::default());
        assert_eq!(disk.origin, SearchOrigin::Mask);
        check(&disk, rows, bytes, &reference[i]);
        // Avoid relying on whether a valid HDD mask was promoted after the miss.
        fs::remove_file(mirror).unwrap();
        flip(&primary, 12);
        let columns = sql_search(table, &plan, Default::default());
        assert_eq!(columns.origin, SearchOrigin::Columns);
        check(&columns, rows, bytes, &reference[i]);
    }
}

fn prepare_object<S: RecordSource>(table: &Arc<S>, rows: u64, target: Accelerator) {
    let result = prepare(
        table.clone(),
        rows,
        target,
        &IoScheduler::default(),
        &fast(),
        &BuildProgress::default(),
    )
    .unwrap();
    assert!(!result.reused);
}

fn remove_test_masks(path: &Path) {
    for mask in files_named(path, ".mask") {
        fs::remove_file(mask).unwrap();
    }
}

fn rows_directory(bytes: &[u8]) -> usize {
    let footer = bytes.len() - 36;
    let len = u32::from_le_bytes(bytes[footer..footer + 4].try_into().unwrap()) as usize;
    footer - len
}

#[test]
fn record_query_matches_native_csv_and_export_through_rows_pack_and_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("records.csv");
    let mut data = b"\xef\xbb\xbfkind,value\r\nplain,drop\na,\"left,\r\nright\"\r\n".to_vec();
    let match_offset = b"\xef\xbb\xbfkind,value\r\nplain,drop\n".len() as u64;
    data.extend_from_slice(&b"padding,aaaaaaaaaaaaaaaaaaaaaaaa\n".repeat(1024));
    data.extend_from_slice("last,\u{feff}Москва".as_bytes());
    fs::write(&path, &data).unwrap();
    let source = open(&path, Encoding::Utf8, &DiskPolicy::default());
    let nav = index(&source);
    let rows = nav.read().unwrap().rows();
    let regex = r#"(?s)^a,"left,\r\nright"$"#;
    let plan = filter(&[], Operator::RecordRegex, regex);
    let raw_match = regex::Regex::new(regex).unwrap();
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .from_reader(data.as_slice());
    let mut cells = csv::ByteRecord::new();
    let mut reference = Vec::new();
    let mut start = 0;
    let mut row = 0;
    while reader.read_byte_record(&mut cells).unwrap() {
        let mut stop = reader.position().byte() as usize;
        if data.get(stop) == Some(&b'\n') && data.get(stop.wrapping_sub(1)) == Some(&b'\r') {
            stop += 1;
        }
        let span = &data[start..stop];
        let text = std::str::from_utf8(span)
            .unwrap()
            .trim_end_matches(['\r', '\n']);
        if raw_match.is_match(text) {
            assert_eq!(cells.get(1), Some(&b"left,\r\nright"[..]));
            reference.push((row, start as u64));
        }
        start = stop;
        row += 1;
    }
    assert_eq!(reference, [(2, match_offset)]);
    let fresh = Arc::new(RwLock::new(SparseIndex::new(8)));
    let cold = csv_search(&source, &fresh, &plan, Default::default());
    assert_eq!(cold.origin, SearchOrigin::Source);
    check(&cold, rows, data.len() as u64, &reference);
    prepare_object(&source, rows, Accelerator::Rows);
    let path = &files_named(dir.path(), "rows.pack")[0];
    let intact = fs::read(path).unwrap();
    let descriptor = rows_directory(&intact) + 56;
    let stored = u32::from_le_bytes(intact[descriptor + 36..descriptor + 40].try_into().unwrap());
    let raw = u32::from_le_bytes(intact[descriptor + 40..descriptor + 44].try_into().unwrap());
    assert!(stored < raw, "expected LZ4 for repeated records");

    for damage in 0..5 {
        let mut input = intact.clone();
        let expected_origin = match damage {
            0 => SearchOrigin::Rows,
            1 => {
                input[1] ^= 0x80;
                SearchOrigin::Rows
            }
            2 => {
                *input.last_mut().unwrap() ^= 1;
                SearchOrigin::Source
            }
            3 => {
                input[descriptor + 40..descriptor + 44].copy_from_slice(&u32::MAX.to_le_bytes());
                SearchOrigin::Source
            }
            4 => {
                // Reach the LZ4 decoder with a damaged, correctly checksummed block.
                let payload = &mut input[..stored as usize];
                payload.fill(0xff);
                let checksum = blake3::hash(payload);
                input[descriptor + 44..descriptor + 76].copy_from_slice(checksum.as_bytes());
                SearchOrigin::Rows
            }
            _ => unreachable!(),
        };
        if damage >= 3 {
            let footer = input.len() - 32;
            let checksum = blake3::hash(&input[descriptor - 56..footer]);
            input[footer..].copy_from_slice(checksum.as_bytes());
        }
        fs::write(path, input).unwrap();
        let state = csv_search(&source, &nav, &plan, Default::default());
        assert_eq!(state.origin, expected_origin, "damage variant {damage}");
        check(&state, rows, data.len() as u64, &reference);
        let output = dir.path().join(format!("filtered-{damage}.csv"));
        run_filtered_export(
            source.clone(),
            Default::default(),
            Some(plan.clone()),
            true,
            output.clone(),
            fast(),
            Arc::default(),
        )
        .unwrap();
        assert_eq!(
            fs::read(output).unwrap(),
            b"\xef\xbb\xbfkind,value\r\na,\"left,\r\nright\"\r\n"
        );
        remove_test_masks(dir.path());
    }
}

#[test]
fn small_packed_records_remain_uncompressed_and_round_trip_without_final_newline() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plain.csv");
    let bytes = b"a,b\r\n\"c\",d";
    fs::write(&path, bytes).unwrap();
    let source = open(&path, Encoding::Utf8, &DiskPolicy::default());
    let nav = index(&source);
    prepare_object(&source, 2, Accelerator::Rows);
    let rows = fs::read(&files_named(dir.path(), "rows.pack")[0]).unwrap();
    let begin = rows_directory(&rows) + 56 + 36;
    assert_eq!(&rows[begin..begin + 4], &rows[begin + 4..begin + 8]);
    let plan = filter(&[], Operator::RecordContains, "\"c\",d");
    let result = csv_search(&source, &nav, &plan, Default::default());
    assert_eq!(result.origin, SearchOrigin::Rows);
    check(&result, 2, bytes.len() as u64, &[(1, 5)]);
}

#[test]
fn bloom_and_exact_not_agree_with_row_wise_regex_and_live_deltas() {
    const GROUP_ROWS: usize = 65_536;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bloom.csv");
    let mut data = String::new();
    let mut offsets = Vec::new();
    for row in 0..GROUP_ROWS + 4 {
        use std::fmt::Write;
        offsets.push(data.len() as u64);
        match row {
            1 => data.push_str("ERROR,id\n"),
            2 => data.push_str("timeout,id\n"),
            GROUP_ROWS => data.push_str("WARN only,id\n"),
            r if r == GROUP_ROWS + 1 => data.push_str("WARN later,id\n"),
            r if r == GROUP_ROWS + 2 => data.push_str("no,excluded\n"),
            r if r == GROUP_ROWS + 3 => data.push_str("23\n"),
            r if (3..200).contains(&r) => writeln!(data, "noise{r},id").unwrap(),
            _ => data.push_str("no,id\n"),
        }
    }
    fs::write(&path, &data).unwrap();
    let source = open(&path, Encoding::Utf8, &DiskPolicy::default());
    let nav = index(&source);
    let rows = offsets.len() as u64;
    let built = build(
        source.clone(),
        rows,
        &IoScheduler::default(),
        &fast(),
        &BuildProgress::default(),
    )
    .unwrap();
    assert!(built.summary_ready);
    let decoded = csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(data.as_bytes())
        .records()
        .map(Result::unwrap)
        .collect::<Vec<_>>();
    let matches = |expected: &dyn Fn(&csv::StringRecord) -> bool| -> Vec<(u64, u64)> {
        decoded
            .iter()
            .enumerate()
            .filter(|(_, row)| expected(row))
            .map(|(i, _)| (i as u64, offsets[i]))
            .collect()
    };
    for pattern in [
        "ERROR.*timeout",
        "ERROR|WARN",
        "^\\d+$",
        "ERROR.*timeout|^23$",
    ] {
        let plan = filter(&[0], Operator::Regex, pattern);
        let regex = regex::Regex::new(pattern).unwrap();
        let reference = matches(&|row| regex.is_match(&row[0]));
        let state = csv_search(&source, &nav, &plan, Default::default());
        assert_eq!(state.origin, SearchOrigin::Columns);
        check(&state, rows, data.len() as u64, &reference);
    }
    let plan = CompiledFilter::compile(vec![
        vec![
            Condition {
                columns: vec![0],
                operator: Operator::Contains,
                value: "WARN".into(),
                case_sensitive: true,
            },
            Condition {
                columns: vec![1],
                operator: Operator::NotEquals,
                value: "excluded".into(),
                case_sensitive: true,
            },
        ],
        vec![
            Condition {
                columns: vec![0],
                operator: Operator::Equals,
                value: "23".into(),
                case_sensitive: true,
            },
            Condition {
                columns: vec![1],
                operator: Operator::NotEquals,
                value: "excluded".into(),
                case_sensitive: true,
            },
        ],
    ])
    .unwrap();
    let mut delta = DeltaBuffer::new(4096, 4096);
    delta.set(0, 0, "no", "WARN introduced".into()).unwrap();
    delta
        .set(GROUP_ROWS as u64, 1, "id", "excluded".into())
        .unwrap();
    let affected = |selected: &[usize]| {
        selected
            .iter()
            .map(|&row| (row as u64, offsets[row]))
            .collect::<Vec<_>>()
    };
    let edited = csv_search(&source, &nav, &plan, delta.snapshot());
    assert_eq!(edited.origin, SearchOrigin::Columns);
    check(
        &edited,
        rows,
        data.len() as u64,
        &affected(&[0, GROUP_ROWS + 1]),
    );
    assert!(delta.undo());
    check(
        &csv_search(&source, &nav, &plan, delta.snapshot()),
        rows,
        data.len() as u64,
        &affected(&[0, GROUP_ROWS, GROUP_ROWS + 1]),
    );
    assert!(delta.redo());
    check(
        &csv_search(&source, &nav, &plan, delta.snapshot()),
        rows,
        data.len() as u64,
        &affected(&[0, GROUP_ROWS + 1]),
    );
    let reopened = open(&path, Encoding::Utf8, &DiskPolicy::default());
    let clean = csv_search(&reopened, &index(&reopened), &plan, Default::default());
    assert_eq!(clean.origin, SearchOrigin::Mask);
    check(
        &clean,
        rows,
        data.len() as u64,
        &affected(&[GROUP_ROWS, GROUP_ROWS + 1]),
    );
}

#[test]
fn hdd_trigrams_keep_live_record_edits_and_reopen_cleanly_in_both_encodings() {
    const GROUP: usize = 65_536;
    for encoding in [Encoding::Utf8, Encoding::Windows1251] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trigrams.csv");
        let mut bytes = b"base,old\n".repeat(GROUP);
        let original_offset = bytes.len() as u64;
        let suffix = "маркер,цель\r\nпрочее,нет";
        if encoding == Encoding::Utf8 {
            bytes.extend_from_slice(suffix.as_bytes());
        } else {
            let (encoded, _, errors) = encoding_rs::WINDOWS_1251.encode(suffix);
            assert!(!errors);
            bytes.extend_from_slice(&encoded);
        }
        fs::write(&path, &bytes).unwrap();
        let source = open(&path, encoding, &DiskPolicy::default());
        let nav = index(&source);
        let rows = GROUP as u64 + 2;
        let plan = filter(&[], Operator::RecordContains, "маркер,цель");
        let cold = csv_search(
            &source,
            &Arc::new(RwLock::new(SparseIndex::new(8))),
            &plan,
            Default::default(),
        );
        check(
            &cold,
            rows,
            bytes.len() as u64,
            &[(GROUP as u64, original_offset)],
        );
        prepare_object(&source, rows, Accelerator::Rows);
        prepare_object(&source, rows, Accelerator::Record);
        prepare_object(&source, rows, Accelerator::Column(0));
        assert_eq!(files_named(dir.path(), ".tri").len(), 2);
        assert!(
            files_named(dir.path(), "search.idx").is_empty(),
            "the candidates for this test come from trigrams"
        );
        let mut delta = DeltaBuffer::new(4096, 4096);
        delta.set(0, 0, "base", "маркер".into()).unwrap();
        delta.set(0, 1, "old", "цель".into()).unwrap();
        delta.set(GROUP as u64, 1, "цель", "нет".into()).unwrap();
        let cached = csv_search(&source, &nav, &plan, delta.snapshot());
        assert_eq!(cached.origin, SearchOrigin::Rows);
        check(&cached, rows, bytes.len() as u64, &[(0, 0)]);
        assert!(delta.undo());
        check(
            &csv_search(&source, &nav, &plan, delta.snapshot()),
            rows,
            bytes.len() as u64,
            &[(0, 0), (GROUP as u64, original_offset)],
        );
        assert!(delta.redo());
        check(
            &csv_search(&source, &nav, &plan, delta.snapshot()),
            rows,
            bytes.len() as u64,
            &[(0, 0)],
        );
        let cell = filter(&[0], Operator::Contains, "маркер");
        check(
            &csv_search(&source, &nav, &cell, delta.snapshot()),
            rows,
            bytes.len() as u64,
            &[(0, 0), (GROUP as u64, original_offset)],
        );
        let reopened = open(&path, encoding, &DiskPolicy::default());
        let clean = csv_search(&reopened, &index(&reopened), &plan, Default::default());
        assert_eq!(clean.origin, SearchOrigin::Mask);
        check(
            &clean,
            rows,
            bytes.len() as u64,
            &[(GROUP as u64, original_offset)],
        );
        remove_test_masks(dir.path());
        let inverted = files_named(dir.path(), "record.tri").pop().unwrap();
        let header = fs::metadata(&inverted).unwrap().len() as usize - 1;
        flip(&inverted, header);
        let fallback = csv_search(&source, &nav, &plan, Default::default());
        assert_eq!(fallback.origin, SearchOrigin::Rows);
        check(
            &fallback,
            rows,
            bytes.len() as u64,
            &[(GROUP as u64, original_offset)],
        );
    }
}

#[test]
fn packed_sql_records_and_export_match_sqlite_projected_as_csv() {
    use exeditor::jobs::run_filtered_sql_export;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reference.sql");
    fs::write(&path, include_bytes!("fixtures/sql-reference.sql")).unwrap();
    let dump = SqlDump::open(&path, Encoding::Utf8).unwrap();
    let pattern = r"(?s)^\d+,.*(?:Ёж|--).*";
    let regex = regex::Regex::new(pattern).unwrap();
    let plan = filter(&[], Operator::RecordRegex, pattern);
    let mut reference = [Vec::new(), Vec::new(), Vec::new()];
    let mut expected = [Vec::new(), Vec::new(), Vec::new()];
    let mut reader = csv::Reader::from_reader(&include_bytes!("fixtures/sql-reference.csv")[..]);
    for row in reader.records() {
        let row = row.unwrap();
        let table = row[0].parse::<usize>().unwrap();
        let cells = row.iter().skip(1).map(str::to_owned).collect::<Vec<_>>();
        let mut writer = csv::Writer::from_writer(Vec::new());
        writer.write_record(&cells).unwrap();
        let raw = writer.into_inner().unwrap();
        if regex.is_match(std::str::from_utf8(&raw).unwrap().trim_end_matches('\n')) {
            let row = reference[table].len() as u64;
            expected[table].push((row, row));
        }
        reference[table].push(cells);
    }
    for (i, table) in dump.tables().iter().enumerate() {
        let rows = reference[i].len() as u64;
        let bytes = frame_bytes(table);
        let cold = sql_search(table, &plan, Default::default());
        assert_eq!(cold.origin, SearchOrigin::Source);
        check(&cold, rows, bytes, &expected[i]);
        remove_test_masks(dir.path());
        build(
            table.clone(),
            rows,
            &IoScheduler::default(),
            &fast(),
            &BuildProgress::default(),
        )
        .unwrap();
        prepare_object(table, rows, Accelerator::Rows);
        let packed = sql_search(table, &plan, Default::default());
        assert_eq!(packed.origin, SearchOrigin::Rows);
        check(&packed, rows, bytes, &expected[i]);
        let output = dir.path().join(format!("sql-{i}.csv"));
        run_filtered_sql_export(
            table.clone(),
            Default::default(),
            Some(plan.clone()),
            output.clone(),
            fast(),
            Arc::default(),
        )
        .unwrap();
        let mut csv = csv::Reader::from_path(output).unwrap();
        assert!(csv.headers().unwrap().iter().eq(["id", "value", "note"]));
        for (export, &(row, _)) in csv.records().zip(&expected[i]) {
            assert!(export
                .unwrap()
                .iter()
                .eq(reference[i][row as usize].iter().map(String::as_str)));
        }
        // Compare count separately so either missing or extra records fail.
        let out = dir.path().join(format!("sql-{i}.csv"));
        assert_eq!(
            csv::Reader::from_path(out).unwrap().records().count(),
            expected[i].len()
        );
    }
}

#[test]
fn summary_survives_hot_tier_quota_failure_and_damage() {
    let dir = tempfile::tempdir().unwrap();
    for (name, budget) in [("full", 1), ("absent", 1 << 20), ("available", 1 << 20)] {
        let hdd = dir.path().join(format!("hdd-{name}"));
        let ssd = dir.path().join(format!("ssd-{name}"));
        if name != "absent" {
            fs::create_dir(&ssd).unwrap();
        }
        let path = dir.path().join(format!("{name}.csv"));
        let input = b"rare,a\nother,b\n";
        fs::write(&path, input).unwrap();
        let policy = DiskPolicy {
            hdd: Some(hdd.clone()),
            ssd: Some(ssd.clone()),
            file_quota: budget,
            total_quota: budget,
            ..Default::default()
        };
        let source = open(&path, Encoding::Utf8, &policy);
        let nav = index(&source);
        let result = build(
            source.clone(),
            2,
            &IoScheduler::default(),
            &fast(),
            &BuildProgress::default(),
        )
        .unwrap();
        assert!(result.summary_ready);
        assert_eq!(files_named(&hdd, "search.idx").len(), 1);
        let hot = files_named(&ssd, "search.idx");
        assert_eq!(hot.len(), usize::from(name == "available"));
        if let Some(hot) = hot.first() {
            flip(hot, 0);
        }
        let plan = filter(&[], Operator::RecordContains, "rare,a");
        check(
            &csv_search(&source, &nav, &plan, Default::default()),
            2,
            input.len() as u64,
            &[(0, 0)],
        );
        remove_test_masks(dir.path());
        flip(&files_named(&hdd, "search.idx")[0], 0);
        check(
            &csv_search(&source, &nav, &plan, Default::default()),
            2,
            input.len() as u64,
            &[(0, 0)],
        );
    }
}

#[test]
fn incompressible_records_use_the_raw_format_even_above_the_sampling_minimum() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("random.csv");
    let alphabet =
        b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789!@#$%^&*()+-=[]{}<>?";
    let mut random = 0x726f_7773_u32;
    let mut data = Vec::new();
    for _ in 0..1025 {
        for _ in 0..79 {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            data.push(alphabet[random as usize % alphabet.len()]);
        }
        data.push(b'\n');
    }
    fs::write(&path, &data).unwrap();
    let source = open(&path, Encoding::Utf8, &DiskPolicy::default());
    let nav = index(&source);
    prepare_object(&source, 1025, Accelerator::Rows);
    let packed = fs::read(&files_named(dir.path(), "rows.pack")[0]).unwrap();
    let at = rows_directory(&packed) + 56 + 36;
    assert_eq!(&packed[at..at + 4], &packed[at + 4..at + 8]);
    let mut cursor = exeditor::cache::cursor(&source, true, || Ok(())).unwrap();
    for row in [1024, 1023, 0] {
        let start = row * 80;
        let record = cursor.read_at(start as u64).unwrap().unwrap();
        assert_eq!(record.bytes, &data[start..start + 79]);
        assert_eq!(record.next_offset, (start + 80) as u64);
    }
    let needle = std::str::from_utf8(&data[1024 * 80..1024 * 80 + 12]).unwrap();
    let found = csv_search(
        &source,
        &nav,
        &filter(&[], Operator::RecordContains, needle),
        Default::default(),
    );
    check(&found, 1025, data.len() as u64, &[(1024, 1024 * 80)]);
}
