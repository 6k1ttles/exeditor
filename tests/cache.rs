use exeditor::budget::BASE_BYTES;
use exeditor::cache::{build, BuildProgress, DiskPolicy, IoScheduler};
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
