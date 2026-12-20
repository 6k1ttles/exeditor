//! Versioned generation reader. One manifest binds the table, row count,
//! final locator, immutable directory digest and exact pack length.

use super::column::{self, MAX_BLOCK};
use super::format::{self, Input, CHUNK, ROWS};
use super::Layout;
use crate::budget::{Reservation, MIB};
use crate::csv::MAX_FIELDS;
use crate::filter::{CompiledFilter, Projection};
use crate::jobs::JobControl;
use anyhow::{ensure, Context, Result};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread;

const MAX_LANES: usize = 8;

/// Lightweight pruning diagnostics reported by `Pack::scan`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ScanStats {
    pub total_groups: u32,
    pub pruned_groups: u32,
    pub trigrams_used: u8,
}

#[derive(Default)]
struct ColBlock {
    selected: u32,
    hash: [u8; 32],
    raw: Vec<u8>,
}

struct GroupTask {
    group: Group,
    candidates: u64,
    blocks: Vec<ColBlock>,
    used: usize,
}

impl GroupTask {
    fn new(group: Group) -> Self {
        Self {
            group,
            candidates: u64::MAX,
            blocks: Vec::new(),
            used: 0,
        }
    }

    fn slot(&mut self) -> &mut ColBlock {
        if self.used == self.blocks.len() {
            self.blocks.push(ColBlock::default());
        }
        let slot = &mut self.blocks[self.used];
        self.used += 1;
        slot
    }
}

struct WorkerScratch<'a> {
    plan: Projection<'a>,
    lz4: Vec<u8>,
    lower: Vec<u8>,
}

impl<'a> WorkerScratch<'a> {
    fn new(filter: &'a CompiledFilter) -> Self {
        Self {
            plan: Projection::new(filter, 0),
            lz4: Vec::new(),
            lower: Vec::new(),
        }
    }
}

fn process_group(
    task: &GroupTask,
    scratch: &mut WorkerScratch<'_>,
    control: &JobControl,
) -> Result<Option<Vec<u8>>> {
    if task.candidates == 0 {
        return Ok(Some(vec![0; task.group.count]));
    }
    scratch.plan.reset(task.group.count);
    scratch.plan.candidates = task.candidates;
    for col in &task.blocks[..task.used] {
        control.checkpoint(0)?;
        if blake3::hash(&col.raw).as_bytes() != &col.hash {
            return Ok(None);
        }
        if column::evaluate_with(
            &col.raw,
            task.group.count,
            col.selected,
            &mut scratch.plan,
            &mut scratch.lz4,
            &mut scratch.lower,
            || control.checkpoint(0),
        )
        .is_err()
        {
            // Propagate cancellation/pause errors instead of falling back to cold source.
            control.checkpoint(0)?;
            return Ok(None);
        }
    }
    control.checkpoint(0)?;
    Ok(Some(scratch.plan.to_flags()))
}

struct Lane {
    input: SyncSender<GroupTask>,
    output: Receiver<(GroupTask, Result<Option<Vec<u8>>>)>,
}

impl Lane {
    fn spawn<'scope, 'env>(
        scope: &'scope thread::Scope<'scope, 'env>,
        filter: &'scope CompiledFilter,
        control: &'scope JobControl,
    ) -> Result<Self> {
        let (input, tasks) = mpsc::sync_channel::<GroupTask>(1);
        let (results, output) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("pack-scan".into())
            .spawn_scoped(scope, move || {
                let mut scratch = WorkerScratch::new(filter);
                while let Ok(task) = tasks.recv() {
                    let result = process_group(&task, &mut scratch, control);
                    if results.send((task, result)).is_err() {
                        break;
                    }
                }
            })
            .context("Не удалось запустить поток поиска по columns.pack")?;
        Ok(Self { input, output })
    }
}

enum InFlight {
    Pruned(Group),
    Busy(usize),
}

pub(super) const MANIFEST: &[u8; 8] = b"EXCOLM\x01\n";
pub(super) const DIRECTORY: &[u8; 8] = b"EXCOLG\x01\n";
pub(super) const DIR_LIMIT: usize = 48 * MIB;
const DIR_HEADER: usize = 40;
const ENTRY: usize = 4 + 32;

/// Source locators use byte positions for CSV and tuple ordinals for SQL.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Group {
    pub first: u64,
    pub start: u64,
    pub end: u64,
    pub bytes: u64,
    pub count: usize,
}

impl Group {
    fn read<'a>(input: &mut Input<'a>) -> Result<(Self, &'a [u8])> {
        let group = Self {
            first: input.long()?,
            start: input.long()?,
            end: input.long()?,
            bytes: input.long()?,
            count: input.word()? as usize,
        };
        let width = input.word()? as usize;
        ensure!(
            (1..=ROWS).contains(&group.count) && (1..=MAX_FIELDS).contains(&width),
            "Размер группы"
        );
        Ok((group, input.take(width * ENTRY)?))
    }
}

pub(crate) struct Pack {
    _memory: Reservation,
    file: File,
    dir: Vec<u8>,
    pub(super) folder: String,
}

impl Pack {
    /// Validate every descriptor before returning any result. Payload hashes
    /// are checked lazily so unselected columns never require disk reads.
    pub fn open(
        layout: &Layout<'_>,
        rows: u64,
        end: u64,
        mut checkpoint: impl FnMut(usize) -> Result<()>,
    ) -> Result<Self> {
        let mut header = Vec::from(*MANIFEST);
        header.extend_from_slice(&layout.key);
        header.extend_from_slice(&rows.to_le_bytes());
        header.extend_from_slice(&end.to_le_bytes());
        for path in layout.paths.candidates("manifest") {
            if let Ok(bytes) = format::load(&path, 512, &header, &mut checkpoint) {
                let body = &bytes[header.len()..];
                if let Ok(pack) = Self::resolve(layout, body, rows, end, &mut checkpoint) {
                    return Ok(pack);
                }
            }
        }
        anyhow::bail!("Нет проверенного поколоночного кеша")
    }

    fn resolve(
        layout: &Layout<'_>,
        bytes: &[u8],
        rows: u64,
        end: u64,
        checkpoint: &mut impl FnMut(usize) -> Result<()>,
    ) -> Result<Self> {
        let mut input = Input(bytes);
        let size = input.long()?;
        let expected = input.take(32)?;
        let folder = input.string()?;
        input.done()?;
        ensure!(
            folder.len() == 20
                && folder.starts_with("gen-")
                && folder[4..].bytes().all(|c| c.is_ascii_alphanumeric()),
            "Имя поколения"
        );
        let file = File::open(layout.paths.primary.join(folder).join("columns.pack"))?;
        ensure!(file.metadata()?.len() == size, "Размер columns.pack");
        let memory = layout.source.policy().budget.reserve(128 * MIB)?;
        let mut prefix = Vec::from(*DIRECTORY);
        prefix.extend_from_slice(&layout.key);
        for path in layout.paths.candidates(&format!("{folder}/groups.dir")) {
            if let Ok(dir) = format::load(&path, DIR_LIMIT, &prefix, checkpoint) {
                if blake3::hash(&dir).as_bytes() == expected
                    && validate(&dir[DIR_HEADER..], rows, end, size).is_ok()
                {
                    return Ok(Self {
                        _memory: memory,
                        file,
                        dir,
                        folder: folder.to_owned(),
                    });
                }
            }
        }
        anyhow::bail!("Нет корректного groups.dir")
    }

    /// Stream one verified dictionary projection. Unsupported text groups
    /// let the caller discard the partial buckets and choose external runs.
    pub fn symbols(
        &mut self,
        column: usize,
        tick: &dyn Fn(usize) -> Result<()>,
        mut visit: impl FnMut(Group, &[Option<&str>]) -> Result<()>,
    ) -> Result<()> {
        let mut dir = Input(&self.dir[DIR_HEADER..]);
        let mut offset = 0u64;
        while !dir.0.is_empty() {
            tick(0)?;
            let (group, columns) = Group::read(&mut dir)?;
            let entries = columns.as_chunks::<ENTRY>().0;
            if column >= entries.len() {
                visit(group, &vec![None; group.count])?;
            }
            for (i, entry) in entries.iter().enumerate() {
                let len = u32::from_le_bytes(entry[..4].try_into()?) as usize;
                if column == i {
                    self.file.seek(SeekFrom::Start(offset))?;
                    let mut data = vec![0; len];
                    for part in data.chunks_mut(CHUNK) {
                        self.file.read_exact(part)?;
                        tick(part.len())?;
                    }
                    ensure!(
                        blake3::hash(&data).as_bytes() == &entry[4..],
                        "Повреждён словарь"
                    );
                    visit(group, &column::symbols(&data, group.count)?)?;
                }
                offset += len as u64;
            }
        }
        Ok(())
    }

    /// Sequential reader feeding up to `MAX_LANES` scoped workers, with strict
    /// FIFO group publication. Reuses block and worker scratch buffers without
    /// multiplying the static `Pack` reservation.
    pub fn scan(
        &mut self,
        filter: &CompiledFilter,
        control: &JobControl,
        index: &mut super::SearchIndex,
        mut visit: impl FnMut(Group, Option<Vec<u8>>) -> Result<()>,
    ) -> Result<ScanStats> {
        let mut stats = ScanStats {
            trigrams_used: index.inverted_count(),
            ..Default::default()
        };
        let mut dir = Input(&self.dir[DIR_HEADER..]);
        let mut groups = Vec::new();
        let mut base_offset = 0u64;
        while !dir.0.is_empty() {
            let (group, columns) = Group::read(&mut dir)?;
            let mut next_offset = base_offset;
            for entry in columns.as_chunks::<ENTRY>().0 {
                next_offset += u32::from_le_bytes(entry[..4].try_into()?) as u64;
            }
            groups.push((group, base_offset, columns));
            base_offset = next_offset;
        }
        if groups.is_empty() {
            return Ok(stats);
        }
        let selector = Projection::new(filter, 0);
        let max_cols = groups
            .iter()
            .map(|(_, _, cols)| cols.len() / ENTRY)
            .max()
            .unwrap_or(0);
        let selected_masks: Vec<u32> = (0..max_cols).map(|i| selector.selected(i)).collect();
        let mut position = Some(0u64);
        let mut fill_task = |file: &mut File,
                             task: &mut GroupTask,
                             group: Group,
                             mut offset: u64,
                             columns: &[u8],
                             index: &mut super::SearchIndex|
         -> Result<()> {
            control.checkpoint(0)?;
            let candidates = index.candidates(filter, group, control)?;
            stats.total_groups = stats.total_groups.saturating_add(1);
            task.group = group;
            task.candidates = candidates;
            task.used = 0;
            if candidates == 0 {
                stats.pruned_groups = stats.pruned_groups.saturating_add(1);
                return Ok(());
            }
            for (i, entry) in columns.as_chunks::<ENTRY>().0.iter().enumerate() {
                let len = u32::from_le_bytes(entry[..4].try_into()?) as usize;
                let selected = selected_masks[i];
                if selected != 0 {
                    control.checkpoint(0)?;
                    if position != Some(offset) {
                        file.seek(SeekFrom::Start(offset))?;
                    }
                    let slot = task.slot();
                    slot.selected = selected;
                    slot.hash.copy_from_slice(&entry[4..]);
                    slot.raw.clear();
                    slot.raw.resize(len, 0);
                    for chunk in slot.raw.chunks_mut(CHUNK) {
                        file.read_exact(chunk)?;
                        control.checkpoint(chunk.len())?;
                    }
                    position = Some(offset + len as u64);
                }
                offset += len as u64;
            }
            Ok(())
        };

        let lane_count = thread::available_parallelism()
            .map_or(1, usize::from)
            .saturating_sub(1)
            .clamp(1, MAX_LANES)
            .min(groups.len());
        if lane_count == 1 {
            let mut task = GroupTask::new(groups[0].0);
            let mut scratch = WorkerScratch::new(filter);
            for (group, offset, columns) in groups {
                fill_task(&mut self.file, &mut task, group, offset, columns, index)?;
                let flags = process_group(&task, &mut scratch, control)?;
                visit(group, flags)?;
            }
            return Ok(stats);
        }

        let file = &mut self.file;
        let result: Result<()> = thread::scope(|scope| {
            let mut lanes = Vec::with_capacity(lane_count);
            let mut tasks = Vec::with_capacity(lane_count);
            let mut free = Vec::with_capacity(lane_count);
            for id in 0..lane_count {
                lanes.push(Lane::spawn(scope, filter, control)?);
                tasks.push(Some(GroupTask::new(groups[0].0)));
                free.push(id);
            }
            let mut pending = VecDeque::with_capacity(groups.len().min(lane_count * 2));
            let mut next_idx = 0usize;
            loop {
                while let Some(lane_id) = free.pop() {
                    if next_idx >= groups.len() {
                        free.push(lane_id);
                        break;
                    }
                    let (group, offset, columns) = groups[next_idx];
                    next_idx += 1;
                    let mut task = tasks[lane_id].take().expect("free lane has reusable task");
                    fill_task(file, &mut task, group, offset, columns, index)?;
                    if task.candidates == 0 {
                        tasks[lane_id] = Some(task);
                        free.push(lane_id);
                        if pending.is_empty() {
                            visit(group, Some(vec![0; group.count]))?;
                        } else {
                            pending.push_back(InFlight::Pruned(group));
                        }
                    } else {
                        lanes[lane_id].input.send(task).map_err(|_| {
                            anyhow::anyhow!("Поток поиска по columns.pack остановлен")
                        })?;
                        pending.push_back(InFlight::Busy(lane_id));
                    }
                }
                match pending.pop_front() {
                    Some(InFlight::Pruned(group)) => {
                        visit(group, Some(vec![0; group.count]))?;
                    }
                    Some(InFlight::Busy(lane_id)) => {
                        let (task, res) = lanes[lane_id]
                            .output
                            .recv()
                            .context("Поток поиска по columns.pack остановлен")?;
                        let group = task.group;
                        tasks[lane_id] = Some(task);
                        free.push(lane_id);
                        visit(group, res?)?;
                    }
                    None => break,
                }
            }
            Ok(())
        });
        result?;
        Ok(stats)
    }
}

fn validate(bytes: &[u8], rows: u64, end: u64, size: u64) -> Result<()> {
    let mut input = Input(bytes);
    let (mut row, mut locator, mut offset) = (0, 0, 0u64);
    while !input.0.is_empty() {
        let (group, columns) = Group::read(&mut input)?;
        ensure!(
            group.first == row
                && group.start == locator
                && group.end > locator
                && group.end <= end
                && group.count as u64 <= rows - row,
            "Разрыв групп"
        );
        row += group.count as u64;
        locator = group.end;
        for entry in columns.as_chunks::<ENTRY>().0 {
            let len = u32::from_le_bytes(entry[..4].try_into()?) as usize;
            ensure!((5..=MAX_BLOCK).contains(&len), "Длина блока");
            offset = offset.checked_add(len as u64).context("Длина кеша")?;
        }
    }
    ensure!(
        row == rows && locator == end && offset == size,
        "Неполный кеш"
    );
    Ok(())
}
