//! Stable file-table ordering. The persistent permutation contains original
//! RowIds only. Filters and edits are view state and never enter its key.

mod dictionary;
mod key;
mod order;
mod pages;
mod read;
mod runs;
mod view;

pub use key::{Comparison, Direction, Empty, SortKey, SortSpec, MAX_KEYS};
pub use order::{Order, SortOrigin};
pub use view::View;

use self::order::Target;
use crate::budget::MIB;
use crate::cache::{Layout, TableId};
use crate::index::SparseIndex;
use crate::jobs::{JobControl, JobProgress};
use crate::records::RecordSource;
use crate::storage::Source;
use anyhow::{ensure, Context, Result};
use std::io::Read;
use std::sync::{Arc, Mutex, RwLock};

type Tick<'a> = &'a dyn Fn(usize) -> Result<()>;

struct Work<'a> {
    target: &'a Target<'a>,
    dir: &'a std::path::Path,
    tick: Tick<'a>,
    progress: &'a Mutex<JobProgress>,
    pages: bool,
    large: bool,
}

impl Work<'_> {
    fn report(&self, completed: u64, merging: bool) {
        let total = self.target.rows;
        let mut status = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        status.rows = if merging { total } else { completed };
        status.matches = if merging {
            completed.min(total - self.target.skip)
        } else {
            0
        };
    }
}

fn table_rows(index: &RwLock<SparseIndex>) -> Result<u64> {
    let index = index.read().unwrap_or_else(|e| e.into_inner());
    ensure!(
        index.complete() && !index.needs_index_job(),
        "Сначала завершите индексацию"
    );
    Ok(index.rows())
}

/// A caller can supply a complete transient navigation map even on a
/// volume without native change tokens. Verify that file before publishing
/// a persistent order. The ordinary GUI index already supplied this digest.
fn verify_portable(source: &Source, tick: Tick<'_>) -> Result<()> {
    if source.cache_generation().is_some() {
        return Ok(());
    }
    source.validate()?;
    let _memory = source.policy().budget.reserve(MIB)?;
    let mut file = std::fs::File::open(&source.path)?;
    let mut buffer = vec![0; MIB];
    let mut digest = blake3::Hasher::new();
    loop {
        tick(0)?;
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        digest.update(&buffer[..n]);
        tick(n)?;
    }
    source.validate()?;
    ensure!(digest.count() == source.len, "Неполная проверка исходника");
    source.remember_digest(Some(digest.finalize()));
    Ok(())
}

impl Order {
    /// Build or reopen the immutable base permutation. A request for HDD
    /// pages includes native payloads in the runs to avoid one random read
    /// per sorted row. No SQL statements or edits are written to pages.
    pub fn prepare<S: RecordSource>(
        table: &Arc<S>,
        index: &RwLock<SparseIndex>,
        mut spec: SortSpec,
        pages: bool,
        control: &JobControl,
        progress: &Mutex<JobProgress>,
    ) -> Result<Arc<Self>> {
        let tick = |bytes| control.checkpoint(bytes);
        tick(0)?;
        spec.validate()?;
        let rows = table_rows(index)?;
        let (source, _) = table.cache_origin().context("Нет файлового источника")?;
        verify_portable(source, &tick)?;
        let layout = Layout::new(table.as_ref()).context("Нужна проверенная версия файла")?;
        if matches!(table.cache_origin(), Some((_, TableId::Sql(_)))) {
            spec.header = false;
            ensure!(rows == table.end_offset(), "Другая таблица SQL");
        }
        source.validate_generation()?;
        let target = Target::new(layout, spec, rows)?;
        let paths = &target.layout.paths;
        let load = |origin| -> Result<Arc<Order>> {
            let mut order = target.load(origin, &tick)?;
            if !order.on_ssd() && paths.hot.is_some() {
                let _ = paths.mirror(&target.name, || tick(0));
                tick(0)?;
                if let Ok(promoted) = target.load(origin, &tick) {
                    order = promoted;
                }
            }
            tick(0)?;
            source.validate_generation()?;
            Ok(Arc::new(order))
        };
        if let Ok(order) = load(SortOrigin::Saved) {
            if !pages || order.has_pages() {
                let mut status = progress.lock().unwrap_or_else(|e| e.into_inner());
                status.rows = rows;
                status.matches = order.len();
                return Ok(order);
            }
        }
        tick(0)?;
        let budget = &source.policy().budget;
        // Remain admissible while a parked 384 MiB column writer exists.
        let (_heavy, large) = match budget.heavy(512 * MIB) {
            Ok(ticket) => (ticket, true),
            Err(_) => (budget.heavy(248 * MIB)?, false),
        };
        let _scratch = budget.reserve(112 * MIB)?;
        let folder = paths.primary.join("sort");
        std::fs::create_dir_all(&folder)?;
        let scratch = tempfile::Builder::new()
            .prefix("runs-")
            .tempdir_in(folder.canonicalize()?)?;
        let work = Work {
            target: &target,
            dir: scratch.path(),
            tick: &tick,
            progress,
            pages,
            large,
        };
        let lists = if target.spec.keys.len() == 1 {
            dictionary::distribute(table, &work).ok()
        } else {
            None
        };
        tick(0)?;
        let (output, origin) = match lists {
            Some(output) => (output, SortOrigin::Dictionary),
            None => (runs::external(table, &work)?, SortOrigin::External),
        };
        output.publish(&target, &tick)?;
        work.report(rows, true);
        load(origin)
    }

    fn validate(&self, table: &impl RecordSource, index: &RwLock<SparseIndex>) -> Result<()> {
        let layout = Layout::new(table).context("Нет версии файла")?;
        layout.source.validate_generation()?;
        ensure!(
            table_rows(index)? == self.rows
                && self.spec.identity(&layout.key, self.rows) == self.key,
            "Порядок принадлежит другой таблице"
        );
        Ok(())
    }
}
