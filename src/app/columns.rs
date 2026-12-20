//! Geometry is in points. All public column numbers are original source indices.
use super::profile::ColumnPrefs;
use eframe::egui::Align;
use std::collections::{HashMap, HashSet};
use std::ops::Range;

/// Initial projection while the opening worker does not yet know the viewport.
pub(super) const INITIAL: usize = 48;
pub(super) const DEFAULT_WIDTH: f32 = 174.0;
pub(super) const MIN_WIDTH: f32 = 58.0;
pub(super) const PAD: usize = 2;

pub(super) struct Column {
    pub width: f32,
    pub align: Align,
    pub hidden: bool,
}

impl Default for Column {
    fn default() -> Self {
        Self {
            width: DEFAULT_WIDTH,
            align: Align::Min,
            hidden: false,
        }
    }
}

/// A page is a vertical band of up to 128 records. Within it, top is an exact
/// logical rank. Only differences of nearby ranks are converted to points.
pub(super) struct GridState {
    pub columns: Vec<Column>,
    pub visible: Vec<usize>,
    pub edges: Vec<f32>,
    pub selected_col: Option<usize>,
    pub top: u64,
    pub x: f32,
    pub wheel: f32,
    pub height: usize,
    pub projection: Vec<usize>,
    pub resize: Option<(usize, f32)>,
    pub show_columns: bool,
    /// Pure display cap when «Показывать дополнительные столбцы» is turned off.
    pub max_visible_cols: Option<usize>,
    pub session: u64,
}

impl Default for GridState {
    fn default() -> Self {
        Self {
            columns: Vec::new(),
            visible: Vec::new(),
            edges: vec![0.0],
            selected_col: None,
            top: 0,
            x: 0.0,
            wheel: 0.0,
            height: 24,
            projection: (0..INITIAL).collect(),
            resize: None,
            show_columns: false,
            max_visible_cols: None,
            session: 0,
        }
    }
}

impl GridState {
    /// Update the exact logical rank and decide whether the cached page still covers the viewport.
    pub fn page_for_rank(&mut self, rank: u64, available: u64, page_start: u64) -> Option<u64> {
        self.top = rank.min(available.saturating_sub(1));
        let height = self.height as u64;
        let end = self.top.saturating_add(height).min(available);
        let page = super::PAGE_ROWS as u64;
        if self.top < page_start || end > page_start.saturating_add(page) {
            let slack = page.saturating_sub(height);
            Some(self.top.saturating_sub(slack / 2))
        } else {
            None
        }
    }

    /// A shorter record never removes columns found on a previous page.
    pub fn observe(&mut self, count: usize) {
        if count > self.columns.len() {
            self.columns.resize_with(count, Column::default);
            self.rebuild();
        }
    }

    /// Apply display-only column visibility/widths/alignments from Screen 1 or profile.
    pub fn apply_prefs(&mut self, prefs: &HashMap<usize, ColumnPrefs>, hidden: &HashSet<usize>) {
        let needed = prefs
            .keys()
            .chain(hidden.iter())
            .copied()
            .max()
            .map_or(0, |m| m + 1);
        if needed > self.columns.len() {
            self.columns.resize_with(needed, Column::default);
        }
        for (&idx, pref) in prefs {
            if let Some(col) = self.columns.get_mut(idx) {
                col.width = pref.width.clamp(MIN_WIDTH, 2400.0);
                col.align = pref.align;
                col.hidden = pref.hidden;
            }
        }
        for (idx, col) in self.columns.iter_mut().enumerate() {
            col.hidden = hidden.contains(&idx);
        }
        self.rebuild();
    }

    /// Snapshot non-default display preferences for persistence in the local profile.
    pub fn export_prefs(&self) -> HashMap<usize, ColumnPrefs> {
        let mut out = HashMap::new();
        for (idx, col) in self.columns.iter().enumerate() {
            if col.hidden || col.align != Align::Min || (col.width - DEFAULT_WIDTH).abs() > 0.5 {
                out.insert(
                    idx,
                    ColumnPrefs {
                        width: col.width,
                        align: col.align,
                        hidden: col.hidden,
                    },
                );
            }
        }
        out
    }

    pub fn rebuild(&mut self) {
        self.visible.clear();
        self.edges.truncate(1);
        let mut width = 0.0;
        for (index, col) in self.columns.iter().enumerate() {
            let capped = self.max_visible_cols.is_some_and(|cap| index >= cap);
            if !col.hidden && !capped {
                self.visible.push(index);
                width += col.width;
                self.edges.push(width);
            }
        }
        if self.selected_col.is_some_and(|id| {
            self.columns[id].hidden || self.max_visible_cols.is_some_and(|cap| id >= cap)
        }) {
            self.selected_col = None;
        }
        self.x = self.x.min((width - MIN_WIDTH).max(0.0));
    }

    pub fn content_width(&self) -> f32 {
        self.edges[self.visible.len()]
    }

    pub fn first(&self) -> usize {
        self.edges
            .partition_point(|&x| x <= self.x)
            .saturating_sub(1)
    }

    /// The painter visits only the viewport and two neighbours on each side.
    pub fn range(&self, width: f32) -> Range<usize> {
        let end = self.edges.partition_point(|&x| x < self.x + width);
        self.first().saturating_sub(PAD)..(end + PAD).min(self.visible.len())
    }

    /// Keep a bounded stripe wide enough even if every visible column shrinks
    /// to its minimum. Dragging a header therefore needs no page request.
    pub fn ensure_projection(&mut self, width: f32) -> bool {
        if self.visible.is_empty() || self.resize.is_some() {
            return false;
        }
        let first = self.first();
        let start = first.saturating_sub(PAD);
        let span = (width / MIN_WIDTH).ceil() as usize + 1 + PAD;
        let end = (first + span).min(self.visible.len());
        let needed = &self.visible[start..end];
        if needed
            .iter()
            .all(|id| self.projection.binary_search(id).is_ok())
        {
            return false;
        }
        let slack = span / 2;
        let from = start.saturating_sub(slack);
        let until = (end + slack).min(self.visible.len());
        self.projection.clear();
        self.projection
            .extend_from_slice(&self.visible[from..until]);
        true
    }

    pub fn resize_column(&mut self, id: usize, width: f32) {
        let first = self.first();
        let local = self.x - self.edges[first];
        self.columns[id].width = width.clamp(MIN_WIDTH, 2400.0);
        self.rebuild();
        if let Some(&column) = self.visible.get(first) {
            self.x = self.edges[first] + local.min(self.columns[column].width - 1.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projected_viewport_uses_original_ids_at_both_ends_after_hiding_and_resize() {
        for count in [200, 4096] {
            let mut grid = GridState::default();
            grid.observe(count);
            grid.selected_col = Some(2);
            for id in (2..count).step_by(5) {
                grid.columns[id].hidden = true;
            }
            grid.rebuild();
            assert_eq!(grid.selected_col, None);
            let ids = (0..count).filter(|id| id % 5 != 2).collect::<Vec<_>>();
            assert_eq!(grid.visible, ids);
            let width = 581.0;
            for x in [
                0.0,
                174.0,
                grid.content_width() / 2.0,
                grid.content_width() - width,
                0.0,
            ] {
                grid.x = x;
                grid.ensure_projection(width);
                let intersecting = (0..ids.len())
                    .filter(|&p| grid.edges[p] < x + width && grid.edges[p + 1] > x)
                    .collect::<Vec<_>>();
                let start = intersecting[0].saturating_sub(PAD);
                let end = (intersecting.last().unwrap() + 1 + PAD).min(ids.len());
                assert_eq!(grid.range(width), start..end);
                assert!(ids[start..end]
                    .iter()
                    .all(|id| grid.projection.contains(id)));
                assert!(grid.projection.len() <= INITIAL);
                let stripe = grid.projection.clone();
                let first = grid.first();
                let id = grid.visible[first];
                grid.resize = Some((id, DEFAULT_WIDTH));
                grid.resize_column(id, -100.0);
                assert_eq!(grid.columns[id].width, MIN_WIDTH);
                assert_eq!(grid.first(), first);
                assert!(!grid.ensure_projection(width));
                grid.resize_column(id, 5000.0);
                assert_eq!(grid.columns[id].width, 2400.0);
                grid.resize_column(id, DEFAULT_WIDTH);
                grid.resize = None;
                assert!(!grid.ensure_projection(width));
                assert_eq!(grid.projection, stripe);
            }
            for col in &mut grid.columns {
                col.hidden = true;
            }
            grid.rebuild();
            assert_eq!(grid.range(width), 0..0);
            assert_eq!(grid.x, 0.0);
            assert!(!grid.ensure_projection(width));
            grid.columns[count - 1].hidden = false;
            grid.rebuild();
            grid.observe(1);
            assert_eq!(grid.visible, [count - 1]);
            assert_eq!(grid.columns.len(), count);
            grid.ensure_projection(width);
            assert_eq!(grid.projection, [count - 1]);
        }
    }
}
