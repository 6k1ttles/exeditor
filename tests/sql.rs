use exeditor::delta::DeltaBuffer;
use exeditor::jobs::{
    run_sql_export, run_table_search, IoMode, JobControl, SearchQuery, SearchState,
};
use exeditor::records::{RecordCursor, RecordSource, RowPosition};
use exeditor::sql::{SqlDump, SqlTable};
use exeditor::storage::{CsvOptions, Encoding, Source, WINDOW_BYTES};
use std::fs;
use std::sync::{Arc, Mutex};

fn encode(text: &str, encoding: Encoding) -> Vec<u8> {
    match encoding {
        Encoding::Utf8 => text.as_bytes().to_vec(),
        Encoding::Windows1251 => {
            let (bytes, _, replaced) = encoding_rs::WINDOWS_1251.encode(text);
            assert!(!replaced);
            bytes.into_owned()
        }
    }
}

fn read(table: &SqlTable, cursor: &mut impl RecordCursor, row: u64) -> Vec<String> {
    let record = cursor.read_at(row).unwrap().unwrap();
    assert_eq!((record.offset, record.next_offset), (row, row + 1));
    table.decode(record).unwrap()
}

#[test]
fn catalog_resolves_qualified_quoted_names_and_projects_alternating_inserts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dump.sql");
    let sql = r#"
        CREATE TABLE IF NOT EXISTS `сх.ема`.`ta``ble` (
            "ко""д" DECIMAL(10,2) NOT NULL,
            [те]]кст] TEXT,
            `note` TEXT DEFAULT ('x,y'),
            CONSTRAINT k PRIMARY KEY ("ко""д", [те]]кст]),
            CHECK ("ко""д" > -1)
        );
        CREATE TABLE IF NOT EXISTS `сх.ема`.`ta``ble` (ignored INT);
        CREATE TABLE other.`ta``ble` ([id] INT, "comment" TEXT);
        CREATE TABLE [empty] (id INT);
        INSERT /* before INTO */ INTO `сх.ема`.`ta``ble` ([те]]кст], "ко""д") VALUES
          ('О''Брайен, (); -- /* внутри */', +1.00),
          ('строка
          два', -0.1234567890123456789E+012);
        INSERT INTO other.`ta``ble` VALUES (1, 'NULL'), (2, NULL), (3, '');
        INSERT -- before INTO
          INTO `сх.ема`.`ta``ble` VALUES (.5, 'a\'b\\c', TRUE);
        INSERT INTO [без создания] ("а", `б`) VALUES (FALSE, N'Ёж');
        INSERT INTO inferred VALUES (17, 'raw');
        INSERT INTO other.`ta``ble` (id) VALUES (4);
        INSERT INTO "other.ta`ble" VALUES ('dot in a name');
    "#;
    for (encoding, bom) in [
        (Encoding::Utf8, false),
        (Encoding::Utf8, true),
        (Encoding::Windows1251, false),
    ] {
        let mut bytes = if bom {
            vec![0xef, 0xbb, 0xbf]
        } else {
            Vec::new()
        };
        bytes.extend(encode(sql, encoding));
        fs::write(&path, bytes).unwrap();
        let dump = SqlDump::open(&path, encoding).unwrap();
        type ExpectedTable<'a> = (&'a str, &'a [&'a str], &'a [&'a [&'a str]]);
        let expected: &[ExpectedTable<'_>] = &[
            (
                "сх.ема.ta`ble",
                &["ко\"д", "те]кст", "note"],
                &[
                    &["+1.00", "О'Брайен, (); -- /* внутри */", "NULL"],
                    &[
                        "-0.1234567890123456789E+012",
                        "строка\n          два",
                        "NULL",
                    ],
                    &[".5", "a'b\\c", "TRUE"],
                ],
            ),
            (
                "other.ta`ble",
                &["id", "comment"],
                &[&["1", "NULL"], &["2", "NULL"], &["3", ""], &["4", "NULL"]],
            ),
            ("empty", &["id"], &[]),
            ("без создания", &["а", "б"], &[&["FALSE", "Ёж"]]),
            ("inferred", &["Столбец 1", "Столбец 2"], &[&["17", "raw"]]),
            ("other.ta`ble", &["Столбец 1"], &[&["dot in a name"]]),
        ];
        assert_eq!(dump.tables().len(), expected.len());
        for (table, &(name, columns, rows)) in dump.tables().iter().zip(expected) {
            assert_eq!(table.name(), name);
            assert_eq!(table.columns(), columns);
            assert_eq!(table.row_count(), rows.len() as u64);
            let mut cursor = table.cursor();
            for (row, expected) in rows.iter().enumerate() {
                assert_eq!(read(table, &mut cursor, row as u64), *expected);
            }
            assert!(cursor.read_at(table.end_offset()).unwrap().is_none());
            assert!(cursor.read_at(table.end_offset() + 1).is_err());
        }
    }
}

#[test]
fn sql_lexer_keeps_tokens_across_read_ahead_and_mmap_cuts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("boundary.sql");
    let prefix = b"CREATE TABLE t (v TEXT);\r\nINSERT INTO t VALUES (";
    let cases: &[(&[u8], &[u8], &str)] = &[
        (b"'x'", b"'y');", "x'y"),
        (b"'x\\", b"'y');", "x'y"),
        (b"'x\\", b"\\y');", "x\\y"),
        (b"'\xd0", b"\x96');", "Ж"),
        (b"/", b"* real */ 'ok');", "ok"),
        (b"/* real *", b"/ 'ok');", "ok"),
        (b"-", b"- real\r\n 'ok');", "ok"),
        (b"-- real\r", b"\n 'ok');", "ok"),
        (b"'x\r", b"\ny');", "x\r\ny"),
    ];
    let piece = 64 * 1024;
    let cursor_cut = piece + prefix.len() - 1;
    for cut in [piece, cursor_cut, WINDOW_BYTES] {
        for &(left, right, expected) in cases {
            let mut bytes = prefix.to_vec();
            bytes.resize(cut - left.len(), b' ');
            bytes.extend_from_slice(left);
            assert_eq!(bytes.len(), cut);
            bytes.extend_from_slice(right);
            let options = CsvOptions {
                max_record_bytes: WINDOW_BYTES + 1024,
                ..Default::default()
            };
            fs::write(&path, &bytes).unwrap();
            let mut checkpoints = Vec::new();
            let source = Source::open(&path, options).unwrap();
            let dump = SqlDump::scan(source, |at| {
                checkpoints.push(at);
                Ok(())
            })
            .unwrap();
            // Catalog refills start at zero. Cursor refills start at the tuple opener.
            assert!(checkpoints.contains(&((cut / piece * piece) as u64)));
            assert!(checkpoints.windows(2).all(|pair| pair[0] <= pair[1]));
            assert_eq!(checkpoints.last(), Some(&(bytes.len() as u64)));
            let table = &dump.tables()[0];
            assert_eq!(
                read(table, &mut table.cursor(), 0),
                [expected],
                "cut {cut}, {left:?}"
            );
        }
    }
}

#[test]
fn indexed_sql_matches_independent_reference_rows_in_sequential_and_random_order() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reference.sql");
    fs::write(&path, include_bytes!("fixtures/sql-reference.sql")).unwrap();
    let mut reference = csv::Reader::from_reader(&include_bytes!("fixtures/sql-reference.csv")[..]);
    let mut expected = [Vec::new(), Vec::new(), Vec::new()];
    for record in reference.records() {
        let record = record.unwrap();
        let table = record[0].parse::<usize>().unwrap();
        expected[table].push(record.iter().skip(1).map(str::to_owned).collect::<Vec<_>>());
    }
    let dump = SqlDump::open(&path, Encoding::Utf8).unwrap();
    assert_eq!(dump.tables().len(), expected.len());
    for (table, rows) in dump.tables().iter().zip(expected) {
        let mut sequential = table.cursor();
        let mut random = table.cursor();
        let nav = table.navigation();
        assert!(nav.complete());
        assert_eq!(table.columns(), ["id", "value", "note"]);
        assert_eq!(nav.rows(), rows.len() as u64);
        assert_eq!(nav.stride(), 1);
        for (row, fields) in rows.iter().enumerate() {
            let row = row as u64;
            assert_eq!(nav.anchor(row), (row, row));
            assert_eq!(&read(table, &mut sequential, row), fields);
        }
        if !rows.is_empty() {
            let last = rows.len() as u64 - 1;
            for row in [0, 255, 256, 257, last, 0] {
                let row = row.min(last);
                assert_eq!(read(table, &mut random, row), rows[row as usize]);
            }
        }
        assert!(random.read_at(table.end_offset()).unwrap().is_none());
    }
}

#[test]
fn edited_sql_search_and_export_use_active_table_snapshot_and_full_filter() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dump.sql");
    let sql = "CREATE TABLE a ([id] INT, [заметка] TEXT);\n\
               CREATE TABLE b ([id] INT, [заметка] TEXT);\n\
               INSERT INTO a VALUES (0,'Найдено'), (1,'мимо'), (2,'НАЙДЕНО'), (3,'нет');\n\
               INSERT INTO b VALUES (0,'Найдено');\n\
               INSERT INTO a VALUES (4,'найдено');";
    for encoding in [Encoding::Utf8, Encoding::Windows1251] {
        fs::write(&path, encode(sql, encoding)).unwrap();
        let dump = SqlDump::open(&path, encoding).unwrap();
        let table = dump.tables()[0].clone();
        let mut delta = DeltaBuffer::new(4096, 4096);
        delta.set(0, 1, "Найдено", "скрыто".into()).unwrap();
        delta
            .set(1, 1, "мимо", "найДЕНО, \"в строке\"\r\nда".into())
            .unwrap();
        let snapshot = delta.snapshot();
        assert!(delta.undo());
        let query = SearchQuery {
            text: "найдено".into(),
            column: Some(1),
            case_sensitive: false,
        };
        let control = || Arc::new(JobControl::new(IoMode::Fast));
        for (column, cap, hits) in [
            (Some(1), 0, &[][..]),
            (None, 1, &[1][..]),
            (Some(1), 5, &[1, 2, 4][..]),
        ] {
            let state = Arc::<Mutex<SearchState>>::default();
            run_table_search(
                table.clone(),
                snapshot.clone(),
                SearchQuery {
                    column,
                    ..query.clone()
                },
                cap,
                control(),
                state.clone(),
            )
            .unwrap();
            let state = state.lock().unwrap();
            assert_eq!(state.progress.matches, 3);
            assert_eq!(state.progress.rows, 5);
            assert!(state.progress.done);
            assert_eq!(state.progress.truncated, cap < 3);
            assert!(state
                .hits
                .iter()
                .copied()
                .eq(hits.iter().map(|&row| RowPosition { row, offset: row })));
        }
        let other = &dump.tables()[1];
        assert_eq!(read(other, &mut other.cursor(), 0), ["0", "Найдено"]);
        let output = dir.path().join(format!("filtered-{encoding:?}.csv"));
        run_sql_export(
            table.clone(),
            snapshot.clone(),
            Some(query.clone()),
            output.clone(),
            control(),
            Arc::default(),
        )
        .unwrap();
        let file = fs::read(&output).unwrap();
        let mut exported = csv::ReaderBuilder::new()
            .has_headers(false)
            .from_reader(file.as_slice());
        let rows = exported
            .byte_records()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let expected = [
            ["id", "заметка"],
            ["1", "найДЕНО, \"в строке\"\r\nда"],
            ["2", "НАЙДЕНО"],
            ["4", "найдено"],
        ];
        assert_eq!(rows.len(), expected.len());
        for (row, expected) in rows.iter().zip(expected) {
            assert!(row.iter().eq(expected.map(|field| encode(field, encoding))));
        }
        let refused = run_sql_export(
            table.clone(),
            snapshot.clone(),
            None,
            output.clone(),
            control(),
            Arc::default(),
        );
        assert!(refused.unwrap_err().to_string().contains("уже существует"));
        assert_eq!(fs::read(&output).unwrap(), file);
        let cancelled = control();
        cancelled.cancel();
        let missing = dir.path().join("cancelled.csv");
        let result = run_sql_export(
            table,
            snapshot,
            Some(query),
            missing.clone(),
            cancelled,
            Arc::default(),
        );
        assert!(result.unwrap_err().to_string().contains("отменена"));
        assert!(!missing.exists());
        assert!(fs::read_dir(dir.path()).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .ends_with(".partial")));
    }
}

#[test]
fn rejects_malformed_sql_and_enforces_exact_field_and_tuple_limits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("invalid.sql");
    for (sql, error) in [
        (
            "INSERT INTO t VALUES ('unterminated);",
            "Незакрытая кавычка SQL",
        ),
        ("CREATE TABLE t (a INT); /*", "Незакрытый комментарий SQL"),
        (
            "CREATE TABLE t (a INT, b INT); INSERT INTO t VALUES (1);",
            "Ожидалось полей 2",
        ),
        ("INSERT INTO t VALUES (1), (2, 3);", "Разное число полей"),
        (
            "CREATE TABLE a.t (a INT); CREATE TABLE b.t (a INT); INSERT INTO t VALUES (1);",
            "Неоднозначное имя",
        ),
    ] {
        fs::write(&path, sql).unwrap();
        let result = SqlDump::open(&path, Encoding::Utf8);
        let actual = format!(
            "{:#}",
            result.err().expect("catalog accepted malformed SQL")
        );
        assert!(actual.contains(error), "{actual}");
    }
    for (values, limit, error) in [
        ("('1234')".into(), 8, None),
        ("('12345')".into(), 8, Some("лимит размера")),
        (format!("({}0)", "0,".repeat(4095)), 16384, None),
        (
            format!("({}0)", "0,".repeat(4096)),
            16384,
            Some("больше 4096 полей"),
        ),
    ] {
        fs::write(&path, format!("INSERT INTO t VALUES {values};")).unwrap();
        let source = Source::open(
            &path,
            CsvOptions {
                max_record_bytes: limit,
                ..Default::default()
            },
        )
        .unwrap();
        let result = SqlDump::scan(source, |_| Ok(()));
        if let Some(expected) = error {
            let actual = format!(
                "{:#}",
                result.err().expect("catalog accepted oversized tuple")
            );
            assert!(actual.contains(expected), "{actual}");
        } else {
            let dump = result.unwrap();
            let table = &dump.tables()[0];
            let expected = if limit == 8 {
                vec!["1234"]
            } else {
                vec!["0"; 4096]
            };
            assert_eq!(read(table, &mut table.cursor(), 0), expected);
        }
    }
}

#[test]
fn create_table_keeps_unquoted_key_column() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("key.sql");
    fs::write(&path, b"CREATE TABLE t (key INT, value TEXT);\n").unwrap();
    let dump = SqlDump::open(&path, Encoding::Utf8).unwrap();
    assert_eq!(dump.tables()[0].columns(), ["key", "value"]);
}
