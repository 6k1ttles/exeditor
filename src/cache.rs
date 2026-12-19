//! Optional, rebuildable caches for immutable file tables. Every generation
//! uses the same source identity as navigation plus a table-local discriminator.
//! Only the manifest publishes a completed set of column blocks.

mod archive;
mod build;
mod column;
mod disk;
mod format;
mod mask;
mod pack;
mod prepare;
mod rows;
mod schedule;
mod search;
mod summary;
mod trigram;

pub use build::{build, BuildOutcome, BuildProgress};
pub use disk::DiskPolicy;
pub use prepare::{prepare, targets, Accelerator};
pub use rows::cursor;
pub use schedule::{IoClaim, IoScheduler};

pub(crate) use disk::Paths;
pub(crate) use mask::{Draft, Mask};
pub(crate) use pack::{Group, Pack};
pub(crate) use rows::Rows;
pub(crate) use search::SearchIndex;

use crate::records::RecordSource;
use crate::storage::Source;

/// SQL ordinals distinguish even names which render identically after quoting.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TableId {
    Csv,
    Sql(usize),
}

pub(crate) struct Layout<'a> {
    pub source: &'a Source,
    pub key: [u8; 32],
    pub(crate) paths: Paths,
}

impl<'a> Layout<'a> {
    /// Case-insensitive substring postings include Rust Unicode lowercase.
    /// A new Unicode database must not prune using the old mapping.
    fn search_key(&self) -> [u8; 32] {
        let (major, minor, patch) = char::UNICODE_VERSION;
        let mut hash = blake3::Hasher::new();
        hash.update(b"exeditor/search-grams-v1");
        hash.update(&self.key);
        hash.update(&[major, minor, patch]);
        *hash.finalize().as_bytes()
    }

    /// A portable volume has no usable key until a full digest is available.
    pub fn new(table: &'a impl RecordSource) -> Option<Self> {
        let (source, id) = table.cache_origin()?;
        let mut hash = blake3::Hasher::new();
        hash.update(source.cache_generation()?.as_bytes());
        match id {
            TableId::Csv => hash.update(b"csv-v1"),
            TableId::Sql(i) => hash.update(b"sql-v1").update(&(i as u64).to_le_bytes()),
        };
        let key = hash.finalize();
        let paths = Paths::new(source).child(key.to_hex().as_str());
        Some(Self {
            source,
            key: *key.as_bytes(),
            paths,
        })
    }
}
