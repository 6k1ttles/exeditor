//! Optional, rebuildable caches for immutable file tables. Every generation
//! uses the same source identity as navigation plus a table-local discriminator.
//! Only the manifest publishes a completed set of column blocks.

mod build;
mod column;
mod disk;
mod format;
mod mask;
mod pack;
mod schedule;

pub use build::{build, BuildOutcome, BuildProgress};
pub use disk::DiskPolicy;
pub use schedule::{IoClaim, IoScheduler};

pub(crate) use disk::Paths;
pub(crate) use mask::{Draft, Mask};
pub(crate) use pack::{Group, Pack};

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
    paths: Paths,
}

impl<'a> Layout<'a> {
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
