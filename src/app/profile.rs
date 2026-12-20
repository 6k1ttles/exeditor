//! Local user profile stored separately from verified engine caches.
//! Never trust profile values for byte offsets or cache integrity checks.

use super::cache::CachePanel;
use eframe::egui::Align;
use exeditor::{
    jobs::IoMode,
    storage::{CsvDialect, Encoding},
};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

const MAX_PROFILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_RECENTS: usize = 25;
const MAX_SAVED_COLUMNS: usize = 4096;
const HEADER: &str = "EXPROFILE 1";

pub(super) const DEFAULT_PREVIEW_LIMIT: usize = 100;
pub(super) const MAX_PREVIEW_LIMIT: usize = 1000;

/// Per-column display preferences (affect rendering only, never data or exports).
#[derive(Clone, Copy, Debug)]
pub(super) struct ColumnPrefs {
    pub width: f32,
    pub align: Align,
    pub hidden: bool,
}

/// Remembered UI and import options for one source file.
#[derive(Clone, Debug)]
pub(super) struct RecentFile {
    pub path: PathBuf,
    pub delimiter: u8,
    pub encoding: Encoding,
    pub dialect: CsvDialect,
    pub header: bool,
    pub extra_columns: bool,
    pub preview_limit: usize,
    pub sql_table: Option<String>,
    pub columns: HashMap<usize, ColumnPrefs>,
}

impl RecentFile {
    pub fn new(path: PathBuf) -> Self {
        let delimiter = if path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("tsv"))
        {
            b'\t'
        } else {
            b','
        };
        Self {
            path,
            delimiter,
            encoding: Encoding::Utf8,
            dialect: CsvDialect::Standard,
            header: true,
            extra_columns: true,
            preview_limit: DEFAULT_PREVIEW_LIMIT,
            sql_table: None,
            columns: HashMap::new(),
        }
    }
}

/// Table row density persisted in the user profile.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum RowDensity {
    Compact = 0,
    #[default]
    Normal = 1,
    Large = 2,
}

impl RowDensity {
    pub fn height(self) -> f32 {
        match self {
            Self::Compact => 18.0,
            Self::Normal => 22.0,
            Self::Large => 28.0,
        }
    }

    pub fn font_size(self) -> f32 {
        match self {
            Self::Compact => 12.5,
            Self::Normal => 14.0,
            Self::Large => 15.5,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Compact => "Компактная (18)",
            Self::Normal => "Обычная (22)",
            Self::Large => "Крупная (28)",
        }
    }
}

/// Compact local profile persisted in the user's config directory.
#[derive(Clone, Debug)]
pub(super) struct UserProfile {
    pub hdd: String,
    pub ssd: String,
    pub ssd_file_quota_mib: u64,
    pub ssd_total_quota_mib: u64,
    pub io_mode: IoMode,
    pub default_delimiter: u8,
    pub default_encoding: Encoding,
    pub default_dialect: CsvDialect,
    pub default_header: bool,
    pub default_preview_limit: usize,
    pub skip_import_for_known: bool,
    pub show_cell_bar: bool,
    pub row_density: RowDensity,
    pub recents: Vec<RecentFile>,
}

impl Default for UserProfile {
    fn default() -> Self {
        Self {
            hdd: String::new(),
            ssd: String::new(),
            ssd_file_quota_mib: 768,
            ssd_total_quota_mib: 8192,
            io_mode: IoMode::Balanced,
            default_delimiter: b',',
            default_encoding: Encoding::Utf8,
            default_dialect: CsvDialect::Standard,
            default_header: true,
            default_preview_limit: DEFAULT_PREVIEW_LIMIT,
            skip_import_for_known: false,
            show_cell_bar: true,
            row_density: RowDensity::Normal,
            recents: Vec::new(),
        }
    }
}

fn profile_path() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        std::env::var_os("APPDATA")
            .map(|p| PathBuf::from(p).join("Exeditor").join("profile.txt"))
            .or_else(|| {
                std::env::var_os("USERPROFILE")
                    .map(|p| PathBuf::from(p).join(".exeditor-profile.txt"))
            })
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|p| {
            PathBuf::from(p)
                .join("Library")
                .join("Application Support")
                .join("Exeditor")
                .join("profile.txt")
        })
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(|p| PathBuf::from(p).join("exeditor").join("profile.txt"))
            .or_else(|| {
                std::env::var_os("HOME").map(|p| {
                    PathBuf::from(p)
                        .join(".config")
                        .join("exeditor")
                        .join("profile.txt")
                })
            })
    }
}

fn hex_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len() * 2);
    for byte in text.as_bytes() {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn hex_decode(hex: &str) -> Option<String> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let bytes = hex.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for chunk in bytes.as_chunks::<2>().0 {
        let hi = hex_nibble(chunk[0])?;
        let lo = hex_nibble(chunk[1])?;
        out.push((hi << 4) | lo);
    }
    String::from_utf8(out).ok()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn normalize_key(path: &Path) -> String {
    let raw = path
        .canonicalize()
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned();
    #[cfg(windows)]
    {
        raw.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        raw
    }
}

fn valid_delimiter(byte: u8) -> bool {
    byte != 0 && byte < 128 && !matches!(byte, b'"' | b'\r' | b'\n')
}

fn align_to_u8(align: Align) -> u8 {
    match align {
        Align::Min => 0,
        Align::Center => 1,
        Align::Max => 2,
    }
}

fn u8_to_align(tag: u8) -> Align {
    match tag {
        1 => Align::Center,
        2 => Align::Max,
        _ => Align::Min,
    }
}

impl UserProfile {
    /// Load profile on startup; malformed or missing files cleanly yield defaults.
    pub fn load() -> Self {
        let Some(path) = profile_path() else {
            return Self::default();
        };
        let Ok(meta) = fs::metadata(&path) else {
            return Self::default();
        };
        if !meta.is_file() || meta.len() > MAX_PROFILE_BYTES {
            return Self::default();
        }
        let Ok(text) = fs::read_to_string(&path) else {
            return Self::default();
        };
        Self::parse(&text)
    }

    fn parse(text: &str) -> Self {
        let mut lines = text.lines();
        if lines.next().map(str::trim) != Some(HEADER) {
            return Self::default();
        }
        let mut profile = Self::default();
        let mut current: Option<RecentFile> = None;

        let flush = |profile: &mut Self, current: &mut Option<RecentFile>| {
            if let Some(entry) = current.take() {
                if !entry.path.as_os_str().is_empty() && profile.recents.len() < MAX_RECENTS {
                    profile.recents.push(entry);
                }
            }
        };

        for line in lines {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if line == "[recent]" {
                flush(&mut profile, &mut current);
                current = Some(RecentFile::new(PathBuf::new()));
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            if let Some(entry) = current.as_mut() {
                match key {
                    "path" => {
                        if let Some(decoded) = hex_decode(value) {
                            entry.path = PathBuf::from(decoded);
                        }
                    }
                    "delimiter" => {
                        if let Ok(byte) = value.parse::<u8>() {
                            if valid_delimiter(byte) {
                                entry.delimiter = byte;
                            }
                        }
                    }
                    "encoding" => {
                        entry.encoding = match value {
                            "1" => Encoding::Windows1251,
                            _ => Encoding::Utf8,
                        };
                    }
                    "dialect" => {
                        entry.dialect = match value {
                            "1" => CsvDialect::Literal,
                            _ => CsvDialect::Standard,
                        };
                    }
                    "header" => entry.header = value != "0",
                    "extra_columns" => entry.extra_columns = value != "0",
                    "preview_limit" => {
                        if let Ok(limit) = value.parse::<usize>() {
                            entry.preview_limit = limit.clamp(1, MAX_PREVIEW_LIMIT);
                        }
                    }
                    "sql_table" => {
                        entry.sql_table = hex_decode(value).filter(|s| !s.is_empty());
                    }
                    "col" if entry.columns.len() < MAX_SAVED_COLUMNS => {
                        let mut parts = value.split(':');
                        if let (Some(idx), Some(w), Some(a), Some(h)) =
                            (parts.next(), parts.next(), parts.next(), parts.next())
                        {
                            if let (Ok(idx), Ok(width), Ok(align), Ok(hidden)) = (
                                idx.parse::<usize>(),
                                w.parse::<f32>(),
                                a.parse::<u8>(),
                                h.parse::<u8>(),
                            ) {
                                if idx < MAX_SAVED_COLUMNS && width.is_finite() {
                                    entry.columns.insert(
                                        idx,
                                        ColumnPrefs {
                                            width: width.clamp(58.0, 2400.0),
                                            align: u8_to_align(align),
                                            hidden: hidden != 0,
                                        },
                                    );
                                }
                            }
                        }
                    }
                    _ => {}
                }
            } else {
                match key {
                    "hdd" => {
                        if let Some(decoded) = hex_decode(value) {
                            profile.hdd = decoded;
                        }
                    }
                    "ssd" => {
                        if let Some(decoded) = hex_decode(value) {
                            profile.ssd = decoded;
                        }
                    }
                    "ssd_file_quota_mib" => {
                        if let Ok(v) = value.parse::<u64>() {
                            profile.ssd_file_quota_mib = v.min(1_048_576);
                        }
                    }
                    "ssd_total_quota_mib" => {
                        if let Ok(v) = value.parse::<u64>() {
                            profile.ssd_total_quota_mib = v.min(1_048_576);
                        }
                    }
                    "io_mode" => {
                        profile.io_mode = match value {
                            "0" => IoMode::Quiet,
                            "2" => IoMode::Fast,
                            _ => IoMode::Balanced,
                        };
                    }
                    "default_delimiter" => {
                        if let Ok(byte) = value.parse::<u8>() {
                            if valid_delimiter(byte) {
                                profile.default_delimiter = byte;
                            }
                        }
                    }
                    "default_encoding" => {
                        profile.default_encoding = match value {
                            "1" => Encoding::Windows1251,
                            _ => Encoding::Utf8,
                        };
                    }
                    "default_dialect" => {
                        profile.default_dialect = match value {
                            "1" => CsvDialect::Literal,
                            _ => CsvDialect::Standard,
                        };
                    }
                    "default_header" => profile.default_header = value != "0",
                    "default_preview_limit" => {
                        if let Ok(limit) = value.parse::<usize>() {
                            profile.default_preview_limit = limit.clamp(1, MAX_PREVIEW_LIMIT);
                        }
                    }
                    "skip_import_for_known" => profile.skip_import_for_known = value == "1",
                    "show_cell_bar" => profile.show_cell_bar = value != "0",
                    "row_density" => {
                        profile.row_density = match value {
                            "0" => RowDensity::Compact,
                            "2" => RowDensity::Large,
                            _ => RowDensity::Normal,
                        };
                    }
                    _ => {}
                }
            }
        }
        flush(&mut profile, &mut current);
        profile
    }

    fn serialize(&self) -> String {
        use std::fmt::Write;
        let mut out = String::new();
        let _ = writeln!(out, "{HEADER}");
        let _ = writeln!(out, "hdd={}", hex_encode(&self.hdd));
        let _ = writeln!(out, "ssd={}", hex_encode(&self.ssd));
        let _ = writeln!(out, "ssd_file_quota_mib={}", self.ssd_file_quota_mib);
        let _ = writeln!(out, "ssd_total_quota_mib={}", self.ssd_total_quota_mib);
        let _ = writeln!(out, "io_mode={}", self.io_mode as u8);
        let _ = writeln!(out, "default_delimiter={}", self.default_delimiter);
        let _ = writeln!(out, "default_encoding={}", self.default_encoding as u8);
        let _ = writeln!(out, "default_dialect={}", self.default_dialect as u8);
        let _ = writeln!(out, "default_header={}", u8::from(self.default_header));
        let _ = writeln!(
            out,
            "default_preview_limit={}",
            self.default_preview_limit.clamp(1, MAX_PREVIEW_LIMIT)
        );
        let _ = writeln!(
            out,
            "skip_import_for_known={}",
            u8::from(self.skip_import_for_known)
        );
        let _ = writeln!(out, "show_cell_bar={}", u8::from(self.show_cell_bar));
        let _ = writeln!(out, "row_density={}", self.row_density as u8);
        for entry in self.recents.iter().take(MAX_RECENTS) {
            let _ = writeln!(out, "[recent]");
            let _ = writeln!(out, "path={}", hex_encode(&entry.path.to_string_lossy()));
            let _ = writeln!(out, "delimiter={}", entry.delimiter);
            let _ = writeln!(out, "encoding={}", entry.encoding as u8);
            let _ = writeln!(out, "dialect={}", entry.dialect as u8);
            let _ = writeln!(out, "header={}", u8::from(entry.header));
            let _ = writeln!(out, "extra_columns={}", u8::from(entry.extra_columns));
            let _ = writeln!(
                out,
                "preview_limit={}",
                entry.preview_limit.clamp(1, MAX_PREVIEW_LIMIT)
            );
            if let Some(table) = &entry.sql_table {
                let _ = writeln!(out, "sql_table={}", hex_encode(table));
            }
            let mut cols: Vec<_> = entry.columns.iter().collect();
            cols.sort_unstable_by_key(|(&idx, _)| idx);
            for (&idx, prefs) in cols.into_iter().take(MAX_SAVED_COLUMNS) {
                let _ = writeln!(
                    out,
                    "col={idx}:{:.1}:{}:{}",
                    prefs.width.clamp(58.0, 2400.0),
                    align_to_u8(prefs.align),
                    u8::from(prefs.hidden)
                );
            }
        }
        out
    }

    /// Persist atomically on a best-effort basis; errors never disrupt editing.
    pub fn save(&self) {
        let Some(path) = profile_path() else {
            return;
        };
        let Some(parent) = path.parent() else {
            return;
        };
        if fs::create_dir_all(parent).is_err() {
            return;
        }
        let data = self.serialize();
        if data.len() as u64 > MAX_PROFILE_BYTES {
            return;
        }
        let Ok(mut temp) = tempfile::Builder::new()
            .prefix(".exeditor-profile-")
            .suffix(".tmp")
            .tempfile_in(parent)
        else {
            return;
        };
        if temp.write_all(data.as_bytes()).is_ok() {
            let _ = temp.as_file().sync_data();
            let _ = temp.persist(&path);
        }
    }

    pub fn find(&self, path: &Path) -> Option<&RecentFile> {
        let target = normalize_key(path);
        self.recents
            .iter()
            .find(|entry| normalize_key(&entry.path) == target)
    }

    pub fn upsert_recent(&mut self, mut entry: RecentFile) {
        if let Ok(canonical) = entry.path.canonicalize() {
            entry.path = canonical;
        }
        let target = normalize_key(&entry.path);
        self.recents
            .retain(|existing| normalize_key(&existing.path) != target);
        self.recents.insert(0, entry);
        self.recents.truncate(MAX_RECENTS);
    }

    pub fn apply_to_cache(&self, cache: &mut CachePanel) {
        cache.set_profile_settings(
            self.hdd.clone(),
            self.ssd.clone(),
            self.ssd_file_quota_mib,
            self.ssd_total_quota_mib,
        );
    }

    pub fn capture_cache(&mut self, cache: &CachePanel) {
        let (hdd, ssd, file_mib, total_mib) = cache.profile_settings();
        self.hdd = hdd;
        self.ssd = ssd;
        self.ssd_file_quota_mib = file_mib;
        self.ssd_total_quota_mib = total_mib;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_round_trips_global_defaults_and_recents() {
        let mut profile = UserProfile {
            hdd: r"D:\cache".into(),
            ssd: r"E:\hot".into(),
            ssd_file_quota_mib: 512,
            ssd_total_quota_mib: 4096,
            io_mode: IoMode::Fast,
            default_delimiter: b';',
            default_encoding: Encoding::Windows1251,
            default_dialect: CsvDialect::Literal,
            default_header: false,
            default_preview_limit: 250,
            skip_import_for_known: true,
            show_cell_bar: false,
            row_density: RowDensity::Compact,
            recents: Vec::new(),
        };
        let mut recent = RecentFile::new(PathBuf::from("data/sample.csv"));
        recent.dialect = CsvDialect::Literal;
        recent.encoding = Encoding::Windows1251;
        recent.columns.insert(
            0,
            ColumnPrefs {
                width: 240.5,
                align: Align::Max,
                hidden: true,
            },
        );
        profile.recents.push(recent);
        let parsed = UserProfile::parse(&profile.serialize());
        assert_eq!(parsed.hdd, profile.hdd);
        assert_eq!(parsed.ssd, profile.ssd);
        assert_eq!(parsed.ssd_file_quota_mib, 512);
        assert_eq!(parsed.ssd_total_quota_mib, 4096);
        assert_eq!(parsed.io_mode, IoMode::Fast);
        assert_eq!(parsed.default_delimiter, b';');
        assert_eq!(parsed.default_encoding, Encoding::Windows1251);
        assert_eq!(parsed.default_dialect, CsvDialect::Literal);
        assert!(!parsed.default_header);
        assert_eq!(parsed.default_preview_limit, 250);
        assert!(parsed.skip_import_for_known);
        assert!(!parsed.show_cell_bar);
        assert_eq!(parsed.row_density, RowDensity::Compact);
        assert_eq!(parsed.recents.len(), 1);
        assert!(parsed.recents[0].columns[&0].hidden);
        assert_eq!(parsed.recents[0].columns[&0].align, Align::Max);
    }
}
