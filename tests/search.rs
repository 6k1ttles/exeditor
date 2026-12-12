use exeditor::delta::DeltaBuffer;
use exeditor::filter::{CompiledFilter, Condition, Operator};
use exeditor::index::SparseIndex;
use exeditor::jobs::{
    run_filtered_export, run_filtered_sql_export, run_search, run_table_search, IoMode, JobControl,
    SearchState,
};
use exeditor::sql::SqlDump;
use exeditor::storage::{CsvOptions, Encoding, Source, WINDOW_BYTES};
use std::fs;
use std::sync::{Arc, Mutex, RwLock};

fn term(columns: &[usize], operator: Operator, value: &str, case_sensitive: bool) -> Condition {
    Condition {
        columns: columns.to_vec(),
        operator,
        value: value.into(),
        case_sensitive,
    }
}

fn fast() -> Arc<JobControl> {
    Arc::new(JobControl::new(IoMode::Fast))
}

fn csv_source(path: &std::path::Path, encoding: Encoding) -> Arc<Source> {
    Source::open(
        path,
        CsvOptions {
            encoding,
            ..Default::default()
        },
    )
    .unwrap()
}

fn csv_rows(bytes: &[u8], encoding: Encoding) -> Vec<Vec<String>> {
    csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(bytes)
        .byte_records()
        .map(|record| {
            record
                .unwrap()
                .iter()
                .map(|value| match encoding {
                    Encoding::Utf8 => std::str::from_utf8(value).unwrap().to_owned(),
                    Encoding::Windows1251 => encoding_rs::WINDOWS_1251
                        .decode_without_bom_handling_and_without_replacement(value)
                        .unwrap()
                        .into_owned(),
                })
                .collect()
        })
        .collect()
}

// Test operands and cells fit in this fixed-point range, including integers
// beyond 2^53. The production implementation compares unscaled decimal digits.
fn fixed_point(text: &str) -> Option<i128> {
    let text = text.trim();
    let (mantissa, exponent) = match text.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().ok()?),
        None => (text, 0),
    };
    let decimals = mantissa
        .split_once('.')
        .map_or(0, |(_, fractional)| fractional.len());
    let coefficient = mantissa.replace('.', "").parse::<i128>().ok()?;
    let scale = u32::try_from(12_i32.checked_add(exponent)?.checked_sub(decimals as i32)?).ok()?;
    coefficient.checked_mul(10_i128.checked_pow(scale)?)
}

fn oracle_term(condition: &Condition, fields: &[String]) -> bool {
    let selected: Vec<_> = fields
        .iter()
        .enumerate()
        .filter(|(col, _)| condition.columns.is_empty() || condition.columns.contains(col))
        .map(|(_, field)| field)
        .collect();
    let fold = |text: &str| {
        if condition.case_sensitive {
            text.to_owned()
        } else {
            text.to_lowercase()
        }
    };
    let needle = fold(&condition.value);
    let regex = (condition.operator == Operator::Regex).then(|| {
        regex::RegexBuilder::new(&condition.value)
            .case_insensitive(!condition.case_sensitive)
            .build()
            .unwrap()
    });
    if condition.operator == Operator::NotEquals {
        return !selected.is_empty() && selected.iter().all(|field| fold(field) != needle);
    }
    selected.into_iter().any(|field| {
        let text = fold(field);
        match condition.operator {
            Operator::Contains => text.contains(&needle),
            Operator::Equals => text == needle,
            Operator::StartsWith => text.starts_with(&needle),
            Operator::EndsWith => text.ends_with(&needle),
            Operator::Regex => regex.as_ref().unwrap().is_match(field),
            Operator::NotEquals => unreachable!(),
            op => {
                let ordering = if let Some(number) = fixed_point(&needle) {
                    let Some(cell) = fixed_point(&text) else {
                        return false;
                    };
                    cell.cmp(&number)
                } else {
                    text.cmp(&needle)
                };
                match op {
                    Operator::Less => ordering.is_lt(),
                    Operator::LessOrEqual => ordering.is_le(),
                    Operator::Greater => ordering.is_gt(),
                    Operator::GreaterOrEqual => ordering.is_ge(),
                    _ => unreachable!(),
                }
            }
        }
    })
}

fn check_bitmap(state: &SearchState, expected: &[bool], cap: usize) {
    assert!(state.progress.done);
    assert_eq!(state.progress.error, None);
    assert_eq!(state.bitmap.rows(), expected.len() as u64);
    assert_eq!(state.progress.rows, expected.len() as u64);
    let mut hits = Vec::new();
    for (row, &matched) in expected.iter().enumerate() {
        let row = row as u64;
        assert_eq!(state.bitmap.get(row), Some(matched), "row {row}");
        if matched {
            assert_eq!(state.bitmap.select(hits.len() as u64), Some(row));
            hits.push(row);
        }
    }
    assert_eq!(state.bitmap.get(expected.len() as u64), None);
    assert_eq!(state.bitmap.select(hits.len() as u64), None);
    assert_eq!(state.bitmap.count(), hits.len() as u64);
    assert_eq!(state.progress.matches, hits.len() as u64);
    assert_eq!(state.progress.truncated, hits.len() > cap);
    assert!(state
        .hits
        .iter()
        .map(|hit| hit.row)
        .eq(hits.into_iter().take(cap)));
}

fn reference(expr: &[Vec<Condition>], rows: &[Vec<String>]) -> Vec<bool> {
    rows.iter()
        .map(|fields| {
            expr.iter()
                .any(|group| group.iter().all(|term| oracle_term(term, fields)))
        })
        .collect()
}

#[test]
fn csv_compound_search_matches_independent_cell_by_cell_oracle() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.csv");
    let process = |encoding, bom| {
        let mut text = if bom {
            "\u{feff}".to_owned()
        } else {
            String::new()
        };
        for boundary in [256 * 1024, WINDOW_BYTES] {
            text.push_str("edge,Ёж,\"aaaa");
            // Before these cuts all added text is ASCII except this label and the BOM.
            let bytes = if encoding == Encoding::Utf8 {
                text.len()
            } else {
                text.chars().count()
            };
            text.extend(std::iter::repeat_n('x', boundary - 1 - bytes));
            text.push_str("\"\"tail\r\nline\",9007199254740993\r\n");
        }
        text.push_str("a,ёж,no,9007199254740992\nb,КОТ,\"щёлк\nЛИС\",010\r\nc,other,\"Кот,кот\",+.05\nd,ёж,quoted,-2.5e+2\ne,ёж,no,NaN\nshort\ntwo,\r\nends,foo,bar,0");
        let bytes = match encoding {
            Encoding::Utf8 => text.into_bytes(),
            Encoding::Windows1251 => {
                let (bytes, _, replaced) = encoding_rs::WINDOWS_1251.encode(&text);
                assert!(!replaced);
                bytes.into_owned()
            }
        };
        assert_eq!(&bytes[256 * 1024 - 1..256 * 1024 + 1], b"\"\"");
        assert_eq!(&bytes[WINDOW_BYTES - 1..WINDOW_BYTES + 1], b"\"\"");
        fs::write(&path, &bytes).unwrap();
        let expected_rows = csv_rows(&bytes, encoding);
        let source = csv_source(&path, encoding);
        let map = Arc::new(RwLock::new(SparseIndex::new(8)));
        let expressions = [
            vec![
                vec![
                    term(&[2, 1, 1], Operator::StartsWith, "ёж", false),
                    term(&[3], Operator::Greater, "9007199254740992", true),
                ],
                vec![
                    term(&[1], Operator::Regex, "^кот$", false),
                    term(&[2], Operator::Regex, "(?si)^щёлк.*лис$", true),
                ],
            ],
            vec![vec![
                term(&[1, 3], Operator::NotEquals, "ёж", false),
                term(&[3], Operator::LessOrEqual, "+1e1", true),
            ]],
            vec![vec![term(&[3], Operator::Equals, "010", true)]],
            vec![vec![term(&[1], Operator::Equals, "", true)]],
            vec![vec![term(&[0, 3], Operator::EndsWith, "250", true)]],
            vec![vec![term(&[1], Operator::Contains, "", true)]],
            vec![vec![term(&[], Operator::Contains, "foo,bar", true)]],
            vec![vec![term(&[1, 2], Operator::Contains, "кот,кот", false)]],
        ];
        for (i, expression) in expressions.into_iter().enumerate() {
            let expected = reference(&expression, &expected_rows);
            let plan = CompiledFilter::compile(expression).unwrap();
            let state = Arc::<Mutex<SearchState>>::default();
            let cap = i % 3;
            run_search(
                source.clone(),
                map.clone(),
                Default::default(),
                plan,
                cap,
                fast(),
                state.clone(),
            )
            .unwrap();
            check_bitmap(&state.lock().unwrap(), &expected, cap);
        }
    };
    process(Encoding::Utf8, true);
    process(Encoding::Windows1251, false);
}

#[test]
fn sql_compound_search_matches_sqlite_rows_with_reordered_columns_and_nulls() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reference.sql");
    fs::write(&path, include_bytes!("fixtures/sql-reference.sql")).unwrap();
    let mut reference_rows = [Vec::new(), Vec::new(), Vec::new()];
    for csv in csv_rows(include_bytes!("fixtures/sql-reference.csv"), Encoding::Utf8)
        .into_iter()
        .skip(1)
    {
        reference_rows[csv[0].parse::<usize>().unwrap()].push(csv[1..].to_vec());
    }
    let expression = vec![
        vec![
            term(&[0], Operator::GreaterOrEqual, "2.55e2", true),
            term(&[1, 2], Operator::Contains, "ёж", false),
        ],
        vec![
            term(&[1], Operator::Equals, "NULL", true),
            term(&[2, 1], Operator::NotEquals, "Ёж", false),
        ],
        vec![term(&[1, 2], Operator::EndsWith, "other", false)],
    ];
    let plan = CompiledFilter::compile(expression.clone()).unwrap();
    let dump = SqlDump::open(&path, Encoding::Utf8).unwrap();
    for (table, rows) in dump.tables().iter().zip(reference_rows) {
        let state = Arc::<Mutex<SearchState>>::default();
        run_table_search(
            table.clone(),
            Default::default(),
            plan.clone(),
            7,
            fast(),
            state.clone(),
        )
        .unwrap();
        let state = state.lock().unwrap();
        check_bitmap(&state, &reference(&expression, &rows), 7);
        assert!(state.hits.iter().all(|hit| hit.row == hit.offset));
    }
}

#[test]
fn filtered_exports_use_latest_edits_after_undo_redo_and_cancelled_search() {
    let dir = tempfile::tempdir().unwrap();
    let csv_path = dir.path().join("initial.csv");
    let initial = b"\xef\xbb\xbfkey,status\r\n1,keep\r\n2,drop\n3,keep\r\n4,keep";
    fs::write(&csv_path, initial).unwrap();
    let sql_path = dir.path().join("initial.sql");
    fs::write(&sql_path, "CREATE TABLE t ([key] INT,status TEXT); INSERT INTO t VALUES (1,'keep'),(2,'drop'),(3,'keep'),(4,'keep'); INSERT INTO extra VALUES (100,'keep');").unwrap();
    let source = csv_source(&csv_path, Encoding::Utf8);
    let dump = SqlDump::open(&sql_path, Encoding::Utf8).unwrap();
    let expression = CompiledFilter::compile(vec![vec![
        term(&[0], Operator::GreaterOrEqual, "1", true),
        term(&[1], Operator::Regex, "^keep$", false),
    ]])
    .unwrap();
    let mut delta = DeltaBuffer::new(4096, 4096);
    delta.set(1, 1, "keep", "drop".into()).unwrap();
    delta.set(2, 1, "drop", "KEEP".into()).unwrap();
    let state = Arc::<Mutex<SearchState>>::default();
    let cancelled = fast();
    cancelled.cancel();
    assert!(run_search(
        source.clone(),
        Arc::new(RwLock::new(SparseIndex::new(8))),
        delta.snapshot(),
        expression.clone(),
        0,
        cancelled,
        state.clone()
    )
    .is_err());
    assert_eq!(state.lock().unwrap().bitmap.rows(), 0);
    assert!(delta.undo());
    assert!(delta.redo());
    let csv_out = dir.path().join("filtered-csv.csv");
    run_filtered_export(
        source,
        delta.snapshot(),
        Some(expression.clone()),
        true,
        csv_out.clone(),
        fast(),
        Arc::default(),
    )
    .unwrap();
    assert_eq!(
        fs::read(csv_out).unwrap(),
        b"\xef\xbb\xbfkey,status\r\n2,KEEP\n3,keep\r\n4,keep"
    );

    let table = dump.tables()[0].clone();
    let mut delta = DeltaBuffer::new(4096, 4096);
    delta.set(0, 1, "keep", "drop".into()).unwrap();
    delta.set(1, 1, "drop", "KEEP".into()).unwrap();
    assert!(delta.undo());
    assert!(delta.redo());
    let sql_out = dir.path().join("filtered-sql.csv");
    run_filtered_sql_export(
        table,
        delta.snapshot(),
        Some(expression),
        sql_out.clone(),
        fast(),
        Arc::default(),
    )
    .unwrap();
    assert_eq!(
        fs::read(sql_out).unwrap(),
        b"key,status\n2,KEEP\n3,keep\n4,keep\n"
    );
}
