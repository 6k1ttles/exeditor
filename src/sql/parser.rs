//! Structural parser for table definitions and literal VALUES lists. Other
//! statements are skipped as tokens. No statement is sent to a database.

use super::index::{Index, Pool, ROWS_PER_RUN};
use super::lexer::{Lexer, Token};
use super::{SqlDump, SqlTable};
use crate::csv::MAX_FIELDS;
use crate::storage::Source;
use anyhow::{ensure, Context, Result};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

const MAX_TABLES: usize = 2048;
const CATALOG_BYTES: usize = 64 * 1024 * 1024;
const MAX_RUN_BYTES: u64 = 1024 * 1024;
pub(super) const NULL_LEN: u32 = u32::MAX;

/// Parse a single tuple from its opening parenthesis through its closing one.
/// The indexer discards values. A cursor requests length-prefixed field bytes,
/// preserving empty strings, embedded NULs, commas and newlines without escaping.
pub(super) fn tuple(
    input: &mut Lexer<'_>,
    max_bytes: usize,
    mut output: Option<&mut Vec<u8>>,
) -> Result<usize> {
    ensure!(input.symbol(b'('), "Ожидается начало записи VALUES");
    input.limit = input.start.saturating_add(max_bytes as u64);
    let mut count = 0;
    loop {
        ensure!(count < MAX_FIELDS, "В записи SQL больше {MAX_FIELDS} полей");
        input.next(output.is_some())?;
        if input.keyword(b"N") {
            input.next(output.is_some())?;
            ensure!(input.token == Token::String, "После N ожидается строка");
        }
        let null = input.keyword(b"NULL");
        ensure!(
            null || input.keyword(b"TRUE")
                || input.keyword(b"FALSE")
                || matches!(input.token, Token::String | Token::Number),
            "VALUES поддерживает строки, числа, TRUE, FALSE и NULL"
        );
        if let Some(frame) = output.as_mut() {
            if null {
                frame.extend_from_slice(&NULL_LEN.to_le_bytes());
            } else {
                let length = u32::try_from(input.text.len())?;
                frame.extend_from_slice(&length.to_le_bytes());
                frame.extend_from_slice(&input.text);
            }
        }
        count += 1;
        input.next(false)?;
        if input.symbol(b')') {
            input.limit = u64::MAX;
            return Ok(count);
        }
        ensure!(
            input.symbol(b','),
            "После значения SQL ожидается запятая или правая скобка"
        );
    }
}

struct Builder {
    name: String,
    columns: Vec<String>,
    layouts: Vec<Arc<[usize]>>,
    layout_ids: HashMap<Arc<[usize]>, u32>,
    index: Index,
}

impl Builder {
    /// Layout zero means declaration order. Reordered or partial column lists
    /// are interned once per table, even for one INSERT per source row.
    fn layout(&mut self, names: &[String], budget: &mut usize) -> Result<u32> {
        if names.is_empty() || names == self.columns {
            return Ok(0);
        }
        let mut order = Vec::with_capacity(names.len());
        let mut used = vec![false; self.columns.len()];
        for name in names {
            let column = self
                .columns
                .iter()
                .position(|c| c == name)
                .or_else(|| {
                    self.columns
                        .iter()
                        .position(|c| c.eq_ignore_ascii_case(name))
                })
                .with_context(|| format!("В таблице {} нет столбца {name}", self.name))?;
            ensure!(!used[column], "Столбец {name} указан дважды");
            used[column] = true;
            order.push(column);
        }
        if let Some(&id) = self.layout_ids.get(order.as_slice()) {
            return Ok(id);
        }
        charge(budget, 128 + order.len() * std::mem::size_of::<usize>())?;
        let id = u32::try_from(self.layouts.len() + 1)?;
        let order: Arc<[usize]> = order.into();
        self.layout_ids.insert(order.clone(), id);
        self.layouts.push(order);
        Ok(id)
    }
}

fn charge(available: &mut usize, bytes: usize) -> Result<()> {
    *available = available
        .checked_sub(bytes)
        .context("Превышен лимит метаданных таблиц SQL")?;
    Ok(())
}

#[derive(Default)]
struct Catalog {
    tables: Vec<Builder>,
    names: HashMap<Vec<String>, usize>,
    pool: Pool,
    budget: usize,
}

impl Catalog {
    fn add(&mut self, name: Vec<String>, columns: Vec<String>) -> Result<usize> {
        let id = self.tables.len();
        ensure!(id < MAX_TABLES, "В дампе больше {MAX_TABLES} таблиц");
        ensure!(
            !columns.is_empty(),
            "В таблице {} нет столбцов",
            name.join(".")
        );
        let unique: HashSet<_> = columns.iter().collect();
        ensure!(
            unique.len() == columns.len(),
            "Имена столбцов SQL повторяются"
        );
        let cost = 512
            + name.iter().map(|s| 64 + 2 * s.len()).sum::<usize>()
            + columns.iter().map(|s| 64 + s.len()).sum::<usize>();
        charge(&mut self.budget, cost)?;
        self.tables.push(Builder {
            name: name.join("."),
            columns,
            layouts: Vec::new(),
            layout_ids: HashMap::new(),
            index: Index::default(),
        });
        self.names.insert(name, id);
        Ok(id)
    }

    fn resolve(&self, name: &[String]) -> Result<Option<usize>> {
        if let Some(&id) = self.names.get(name) {
            return Ok(Some(id));
        }
        // A short name is safe only when it resolves to exactly one schema.
        let mut found = None;
        for (key, &id) in &self.names {
            let matches = if name.len() == 1 {
                key.last().is_some_and(|s| s.eq_ignore_ascii_case(&name[0]))
            } else {
                key.len() == name.len()
                    && key.iter().zip(name).all(|(a, b)| a.eq_ignore_ascii_case(b))
            };
            if matches {
                ensure!(
                    found.is_none(),
                    "Неоднозначное имя таблицы {}",
                    name.join(".")
                );
                found = Some(id);
            }
        }
        Ok(found)
    }

    fn create(&mut self, input: &mut Lexer<'_>) -> Result<()> {
        input.next(false)?;
        if input.keyword(b"TEMP") || input.keyword(b"TEMPORARY") {
            input.next(false)?;
        }
        if !input.keyword(b"TABLE") {
            return skip_statement(input);
        }
        input.next(false)?;
        let conditional = input.keyword(b"IF");
        if conditional {
            input.next(false)?;
            ensure!(input.keyword(b"NOT"), "Ожидается IF NOT EXISTS");
            input.next(false)?;
            ensure!(input.keyword(b"EXISTS"), "Ожидается IF NOT EXISTS");
            input.next(false)?;
        }
        let name = qualified_name(input)?;
        ensure!(input.symbol(b'('), "Ожидается список столбцов CREATE TABLE");
        let columns = declaration(input)?;
        if self.names.contains_key(&name) {
            ensure!(
                conditional,
                "Повторное объявление таблицы {}",
                name.join(".")
            );
        } else {
            self.add(name, columns)?;
        }
        // Ignore table options such as ENGINE, CHARSET and tablespaces.
        skip_statement(input)
    }

    fn insert(&mut self, input: &mut Lexer<'_>, source: &Source) -> Result<()> {
        input.next(false)?;
        if input.keyword(b"IGNORE") {
            input.next(false)?;
        }
        ensure!(input.keyword(b"INTO"), "Ожидается INSERT INTO");
        input.next(false)?;
        let name = qualified_name(input)?;
        let mut columns = Vec::new();
        if input.symbol(b'(') {
            loop {
                input.next(false)?;
                ensure!(columns.len() < MAX_FIELDS, "Слишком много столбцов INSERT");
                columns.push(input.identifier()?);
                input.next(false)?;
                if input.symbol(b')') {
                    break;
                }
                ensure!(input.symbol(b','), "Ожидается разделитель столбцов INSERT");
            }
            input.next(false)?;
        }
        ensure!(
            input.keyword(b"VALUES"),
            "Поддерживается только INSERT INTO … VALUES"
        );
        input.next(false)?;
        let mut offset = input.start;
        let width = tuple(input, source.options.max_record_bytes, None)?;
        let id = match self.resolve(&name)? {
            Some(id) => id,
            None => {
                let inferred = if columns.is_empty() {
                    (1..=width).map(|i| format!("Столбец {i}")).collect()
                } else {
                    columns.clone()
                };
                self.add(name, inferred)?
            }
        };
        let table = &mut self.tables[id];
        let layout = table.layout(&columns, &mut self.budget)?;
        let expected = if columns.is_empty() {
            table.columns.len()
        } else {
            columns.len()
        };
        ensure!(
            width == expected,
            "Таблица {}. Ожидалось полей {expected}, получено {width}",
            table.name
        );
        let mut run_start = offset;
        let mut in_run = 0;
        loop {
            if in_run == 0 || in_run == ROWS_PER_RUN || offset - run_start >= MAX_RUN_BYTES {
                table
                    .index
                    .anchor(offset, layout, &mut self.pool, &source.path)?;
                run_start = offset;
                in_run = 0;
            }
            table.index.rows += 1;
            in_run += 1;
            input.next(false)?;
            if statement_end(input) {
                return Ok(());
            }
            ensure!(
                input.symbol(b','),
                "После записи VALUES ожидается запятая или конец INSERT"
            );
            input.next(false)?;
            offset = input.start;
            let fields = tuple(input, source.options.max_record_bytes, None)?;
            ensure!(
                fields == expected,
                "Разное число полей в VALUES таблицы {}",
                table.name
            );
        }
    }

    fn parse(&mut self, input: &mut Lexer<'_>, source: &Source) -> Result<()> {
        loop {
            input.next(false)?;
            if input.token == Token::End {
                return Ok(());
            }
            if input.keyword(b"CREATE") {
                self.create(input)?;
            } else if input.keyword(b"INSERT") {
                self.insert(input, source)?;
            } else {
                skip_statement(input)?;
            }
        }
    }
}

fn statement_end(input: &Lexer<'_>) -> bool {
    input.symbol(b';') || input.token == Token::End || input.keyword(b"GO")
}

fn skip_statement(input: &mut Lexer<'_>) -> Result<()> {
    while !statement_end(input) {
        input.next(false)?;
    }
    Ok(())
}

/// Keep schema components separate so a quoted dot is part of an identifier.
fn qualified_name(input: &mut Lexer<'_>) -> Result<Vec<String>> {
    let mut parts = Vec::new();
    loop {
        ensure!(parts.len() < 4, "Слишком много частей имени SQL");
        parts.push(input.identifier()?);
        input.next(false)?;
        if !input.symbol(b'.') {
            return Ok(parts);
        }
        input.next(false)?;
    }
}

/// Inspect only the clause prefix. Leave the first unconsumed token for the
/// depth-aware declaration loop, including a comma or closing parenthesis.
fn table_constraint(input: &mut Lexer<'_>, depth: &mut usize) -> Result<bool> {
    if input.keyword(b"CONSTRAINT") {
        input.next(false)?;
        if !matches!(input.token, Token::Word | Token::Identifier) {
            return Ok(false);
        }
        // MySQL also accepts CONSTRAINT without a constraint name.
        if !["PRIMARY", "FOREIGN", "UNIQUE", "CHECK", "EXCLUDE"]
            .iter()
            .any(|word| input.keyword(word.as_bytes()))
        {
            input.next(false)?;
        }
    }

    if input.keyword(b"CHECK") {
        input.next(false)?;
        return Ok(input.symbol(b'('));
    }
    if input.keyword(b"EXCLUDE") {
        input.next(false)?;
        return Ok(input.symbol(b'(') || input.keyword(b"USING"));
    }
    if input.keyword(b"PRIMARY") || input.keyword(b"FOREIGN") {
        input.next(false)?;
        if !input.keyword(b"KEY") {
            return Ok(false);
        }
        input.next(false)?;
        return Ok(input.symbol(b'(')
            || input.keyword(b"USING")
            || input.keyword(b"CLUSTERED")
            || input.keyword(b"NONCLUSTERED"));
    }

    let modifier =
        input.keyword(b"UNIQUE") || input.keyword(b"FULLTEXT") || input.keyword(b"SPATIAL");
    if modifier {
        input.next(false)?;
    }
    if input.keyword(b"KEY") || input.keyword(b"INDEX") {
        input.next(false)?;
    } else if !modifier {
        return Ok(false);
    }
    if input.symbol(b'(') || input.keyword(b"USING") {
        return Ok(true);
    }
    if !matches!(input.token, Token::Word | Token::Identifier) {
        return Ok(false);
    }

    // KEY idx (col) and key DECIMAL(10, 2) have the same prefix shape.
    // The first argument distinguishes an indexed column from a type parameter.
    input.next(false)?;
    if !input.symbol(b'(') {
        return Ok(input.keyword(b"USING"));
    }
    *depth = 1;
    input.next(false)?;
    Ok(matches!(
        input.token,
        Token::Word | Token::Identifier | Token::Symbol(b'(')
    ))
}

/// Only a comma at depth zero begins a new declaration. Parenthesized
/// DECIMAL widths, default expressions and table constraints can contain commas.
fn declaration(input: &mut Lexer<'_>) -> Result<Vec<String>> {
    let mut columns = Vec::new();
    input.next(false)?;
    while !input.symbol(b')') {
        let name = input.identifier()?;
        let mut depth = 0;
        if !table_constraint(input, &mut depth)? {
            ensure!(
                columns.len() < MAX_FIELDS,
                "Слишком много столбцов CREATE TABLE"
            );
            columns.push(name);
        }
        loop {
            ensure!(
                input.token != Token::End && !input.symbol(b';'),
                "Незавершённый CREATE TABLE"
            );
            if input.symbol(b'(') {
                depth += 1;
            } else if input.symbol(b')') {
                if depth == 0 {
                    return Ok(columns);
                }
                depth -= 1;
            } else if depth == 0 && input.symbol(b',') {
                input.next(false)?;
                break;
            }
            input.next(false)?;
        }
    }
    Ok(columns)
}

/// Publish the catalog only after EOF and a second source-generation check.
pub(super) fn scan(
    source: Arc<Source>,
    progress: impl FnMut(u64) -> Result<()>,
) -> Result<SqlDump> {
    scan_with_pool(source, progress, Pool::default())
}

fn scan_with_pool(
    source: Arc<Source>,
    mut progress: impl FnMut(u64) -> Result<()>,
    pool: Pool,
) -> Result<SqlDump> {
    source.validate()?;
    let mut catalog = Catalog {
        budget: CATALOG_BYTES,
        pool,
        ..Catalog::default()
    };
    let digest = {
        let mut input = Lexer::new(&source, Some(&mut progress));
        catalog
            .parse(&mut input, &source)
            .with_context(|| format!("Ошибка чтения SQL около байта {}", input.position()))?;
        input.content_digest()
    };
    ensure!(
        !catalog.tables.is_empty(),
        "В файле нет таблиц CREATE TABLE или INSERT INTO VALUES"
    );
    let scratch = catalog.pool.finish()?;
    progress(source.len)?;
    source.validate_generation()?;
    source.remember_digest(digest);
    let tables = catalog
        .tables
        .into_iter()
        .enumerate()
        .map(|(ordinal, table)| {
            Arc::new(SqlTable {
                ordinal,
                name: table.name,
                columns: table.columns,
                layouts: table.layouts,
                index: table.index,
                source: source.clone(),
                scratch: scratch.clone(),
            })
        })
        .collect();
    Ok(SqlDump { tables })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::records::{RecordCursor, RecordSource};
    use crate::storage::CsvOptions;
    use std::fs;
    use std::io::{BufWriter, Write};

    #[test]
    fn alternating_insert_pages_spill_and_survive_seeks_until_the_last_cursor_drops() {
        const PAGE_ROWS: u64 = 2048;
        const ROWS: u64 = 3 * PAGE_ROWS + 7;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dump.sql");
        {
            let mut out = BufWriter::new(fs::File::create(&path).unwrap());
            writeln!(
                out,
                "CREATE TABLE a (id INT, tag TEXT); CREATE TABLE b (id INT, tag TEXT);"
            )
            .unwrap();
            for row in 0..ROWS {
                writeln!(out, "INSERT INTO a (tag, id) VALUES ('a', {row}); INSERT INTO b VALUES ({row}, 'b');").unwrap();
            }
            out.flush().unwrap();
        }
        let source = Source::open(&path, CsvOptions::default()).unwrap();
        let dump =
            scan_with_pool(source.clone(), |_| Ok(()), Pool::with_resident_pages(1)).unwrap();
        let [a, b] = dump.tables() else {
            panic!("expected two tables");
        };
        let scratch = a.scratch.as_ref().expect("full pages must spill");
        assert!(Arc::ptr_eq(scratch, b.scratch.as_ref().unwrap()));
        assert_eq!(
            scratch.lock().unwrap().metadata().unwrap().len(),
            5 * PAGE_ROWS * 16
        );
        let weak = Arc::downgrade(scratch);
        let a = a.clone();
        let b = b.clone();
        drop(dump);
        let mut ac = a.cursor();
        let mut bc = b.cursor();
        for row in [
            0,
            255,
            256,
            257,
            PAGE_ROWS - 1,
            PAGE_ROWS,
            PAGE_ROWS + 1,
            2 * PAGE_ROWS,
            ROWS - 1,
            2 * PAGE_ROWS - 1,
            0,
            ROWS - 1,
        ] {
            for (table, record, tag) in [
                (&a, ac.read_at(row).unwrap().unwrap(), "a"),
                (&b, bc.read_at(row).unwrap().unwrap(), "b"),
            ] {
                assert_eq!((record.offset, record.next_offset), (row, row + 1));
                assert_eq!(
                    table.decode(record).unwrap(),
                    [row.to_string(), tag.to_owned()]
                );
            }
        }
        assert!(ac.read_at(ROWS).unwrap().is_none());
        assert!(bc.read_at(ROWS).unwrap().is_none());
        drop((ac, bc, a, b));
        assert!(weak.upgrade().is_none());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);

        let mut stop = None;
        let result = scan_with_pool(
            source,
            |at| {
                // Both initial pages have flushed by this offset. The dump still has rows to read.
                if at >= 256 * 1024 {
                    stop = Some(at);
                    anyhow::bail!("cancelled after spilling an index page");
                }
                Ok(())
            },
            Pool::with_resident_pages(1),
        );
        assert_eq!(stop, Some(256 * 1024));
        let error = result.err().expect("cancelled catalog was published");
        assert!(format!("{error:#}").contains("cancelled after spilling an index page"));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
