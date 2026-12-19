//! HDD is authoritative. SSD objects are disposable copies, published only
//! under an exclusive, cross-process quota lock in a dedicated namespace.

use crate::budget::{Budget, MIB};
use crate::storage::Source;
use anyhow::{ensure, Context, Result};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Clone this policy for all open documents in one application. Both file
/// quotas and aggregate quotas count bytes, including incomplete objects.
#[derive(Clone, Debug)]
pub struct DiskPolicy {
    pub hdd: Option<PathBuf>,
    pub ssd: Option<PathBuf>,
    pub file_quota: u64,
    pub total_quota: u64,
    pub budget: Budget,
}

impl Default for DiskPolicy {
    fn default() -> Self {
        Self {
            hdd: None,
            ssd: None,
            file_quota: (768 * MIB) as u64,
            total_quota: (8192 * MIB) as u64,
            budget: Budget::default(),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Paths {
    pub primary: PathBuf,
    pub hot: Option<PathBuf>,
    quota: Option<Quota>,
}

#[derive(Clone, Debug)]
struct Quota {
    root: PathBuf,
    document: PathBuf,
    file_limit: u64,
    total_limit: u64,
}

impl Paths {
    pub fn new(source: &Source) -> Self {
        let policy = source.policy();
        let key = source.navigation_key().to_hex();
        let primary = policy
            .hdd
            .as_ref()
            .map_or_else(
                || source.path.with_file_name(".exeditor"),
                |path| path.join(".exeditor"),
            )
            .join(key.as_str());
        // All dialects and SQL tables of the same physical path share a quota.
        let id = blake3::hash(source.path.as_os_str().as_encoded_bytes()).to_hex();
        let quota = policy
            .ssd
            .as_ref()
            .filter(|_| policy.file_quota > 0 && policy.total_quota > 0)
            .map(|path| {
                let root = path.join(".exeditor-hot-v1");
                Quota {
                    document: root.join(id.as_str()),
                    root,
                    file_limit: policy.file_quota,
                    total_limit: policy.total_quota,
                }
            });
        let hot = quota.as_ref().map(|q| q.document.join(key.as_str()));
        Self {
            primary,
            hot,
            quota,
        }
    }

    pub fn child(&self, name: &str) -> Self {
        Self {
            primary: self.primary.join(name),
            hot: self.hot.as_ref().map(|p| p.join(name)),
            quota: self.quota.clone(),
        }
    }

    /// Try a validated hot copy first. A stale or damaged mirror never hides
    /// the HDD copy. The caller validates content, not just file existence.
    pub fn candidates(&self, name: &str) -> impl Iterator<Item = PathBuf> {
        self.hot
            .as_ref()
            .into_iter()
            .chain([&self.primary])
            .map(|root| root.join(name))
            .collect::<Vec<_>>()
            .into_iter()
    }

    /// Only selected metadata, masks and row orders cross tiers. Keep the old destination
    /// charged until the atomic rename, even when replacing a stale mirror.
    pub fn mirror(&self, name: &str, mut checkpoint: impl FnMut() -> Result<()>) -> Result<()> {
        let (Some(hot), Some(quota)) = (&self.hot, &self.quota) else {
            return Ok(());
        };
        let relative = Path::new(name);
        let leaf = relative.file_name().and_then(|s| s.to_str()).unwrap_or("");
        ensure!(
            matches!(leaf, "manifest" | "groups.dir" | "rows.nav" | "search.idx")
                || leaf.ends_with(".mask")
                || (name.starts_with("sort/") && leaf.ends_with(".order")),
            "Объект не предназначен для SSD"
        );
        checkpoint()?;
        let mut input = File::open(self.primary.join(relative))?;
        let len = input.metadata()?.len();
        ensure!(
            len <= quota.file_limit && len <= quota.total_limit,
            "Превышена квота SSD"
        );
        ensure!(
            quota.root.parent().is_some_and(Path::is_dir),
            "Папка SSD недоступна"
        );
        fs::create_dir_all(&quota.root)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(quota.root.join("quota.lock"))?;
        lock.try_lock().context("SSD занят")?;
        let target = hot.join(relative);
        // Every mirrored format ends in a BLAKE3 checksum. Avoid rewriting
        // an unchanged copy on every open. Readers still verify the full body.
        if len >= 32 {
            if let Ok(mut existing) = File::open(&target) {
                if existing.metadata()?.len() == len {
                    let mut a = [0; 32];
                    let mut b = [0; 32];
                    input.seek(SeekFrom::End(-32))?;
                    existing.seek(SeekFrom::End(-32))?;
                    input.read_exact(&mut a)?;
                    existing.read_exact(&mut b)?;
                    if a == b {
                        return Ok(());
                    }
                    input.rewind()?;
                }
            }
        }
        let mut total = 0;
        let mut file = 0;
        tally(
            &quota.root,
            &quota.document,
            0,
            &mut total,
            &mut file,
            &mut checkpoint,
        )?;
        ensure!(
            file <= quota.file_limit - len && total <= quota.total_limit - len,
            "Недостаточно места в квоте SSD"
        );
        let parent = target.parent().context("Нет каталога SSD")?;
        fs::create_dir_all(parent)?;
        let parent = parent.canonicalize()?;
        ensure!(
            parent.starts_with(quota.root.canonicalize()?),
            "Путь вне SSD-кеша"
        );
        let target = parent.join(leaf);
        let mut temp = tempfile::Builder::new()
            .suffix(".partial")
            .tempfile_in(&parent)?;
        let mut left = len;
        let mut buf = vec![0; 256 * 1024];
        while left > 0 {
            checkpoint()?;
            let n = left.min(buf.len() as u64) as usize;
            input.read_exact(&mut buf[..n])?;
            temp.write_all(&buf[..n])?;
            left -= n as u64;
        }
        temp.as_file().sync_data()?;
        checkpoint()?;
        temp.persist(target)?;
        Ok(())
    }
}

/// Fail closed on a directory loop, inaccessible entry or arithmetic overflow.
/// This also includes abandoned .partial files from interrupted processes.
fn tally(
    dir: &Path,
    document: &Path,
    depth: usize,
    total: &mut u64,
    file: &mut u64,
    checkpoint: &mut impl FnMut() -> Result<()>,
) -> Result<()> {
    ensure!(depth < 12, "Слишком глубокий каталог SSD");
    for entry in fs::read_dir(dir)? {
        checkpoint()?;
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            tally(&path, document, depth + 1, total, file, checkpoint)?;
        } else {
            ensure!(kind.is_file(), "Посторонняя ссылка в кеше SSD");
            let size = entry.metadata()?.len();
            *total = total.checked_add(size).context("Размер кеша SSD")?;
            if path.starts_with(document) {
                *file = file.checked_add(size).context("Размер кеша файла")?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::CsvOptions;

    #[test]
    fn quotas_count_abandoned_partial_files_and_contending_writers() {
        let dir = tempfile::tempdir().unwrap();
        let ssd = dir.path().join("ssd");
        fs::create_dir(&ssd).unwrap();
        let input = dir.path().join("input.csv");
        fs::write(&input, b"x\n").unwrap();
        let policy = DiskPolicy {
            ssd: Some(ssd),
            file_quota: 100,
            total_quota: 130,
            ..Default::default()
        };
        let source = Source::open_with_policy(&input, CsvOptions::default(), policy).unwrap();
        let paths = Paths::new(&source);
        let quota = paths.quota.as_ref().unwrap();
        let hot = paths.hot.as_ref().unwrap();
        fs::create_dir_all(&paths.primary).unwrap();
        fs::create_dir_all(hot).unwrap();
        let key = "rows.nav";
        fs::write(paths.primary.join(key), [9; 60]).unwrap();
        let local = hot.join("abandoned.partial");
        fs::write(&local, [0; 41]).unwrap();
        assert!(paths.mirror(key, || Ok(())).is_err());
        assert!(!hot.join(key).exists());
        fs::write(&local, [0; 40]).unwrap();
        let other = quota.root.join("another.partial");
        fs::write(&other, [0; 31]).unwrap();
        assert!(paths.mirror(key, || Ok(())).is_err());
        assert!(!hot.join(key).exists());
        fs::write(&other, [0; 30]).unwrap();
        let lock = File::options()
            .read(true)
            .write(true)
            .open(quota.root.join("quota.lock"))
            .unwrap();
        lock.try_lock().unwrap();
        assert!(paths
            .mirror(key, || Ok(()))
            .unwrap_err()
            .to_string()
            .contains("SSD занят"));
        drop(lock);
        paths.mirror(key, || Ok(())).unwrap();
        assert_eq!(fs::read(hot.join(key)).unwrap(), [9; 60]);
        assert_eq!(fs::read(paths.primary.join(key)).unwrap(), [9; 60]);
    }

    #[test]
    fn publishes_hdd_and_ssd_objects_in_long_windows_cache_paths() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.csv");
        fs::write(&input, b"x\n").unwrap();
        let hdd = dir.path().join("h".repeat(128));
        let ssd = dir.path().join("s".repeat(96));
        fs::create_dir(&ssd).unwrap();
        let policy = DiskPolicy {
            hdd: Some(hdd),
            ssd: Some(ssd),
            ..Default::default()
        };
        let source = Source::open_with_policy(&input, CsvOptions::default(), policy).unwrap();
        let paths = Paths::new(&source).child(&"g".repeat(64));
        let primary = crate::cache::format::publish(
            &paths,
            "manifest",
            b"verified contents",
            |_| Ok(()),
            || Ok(()),
        );
        if primary.is_err() {
            // Give the independent SSD publish attempt a source object.
            fs::write(paths.primary.join("manifest"), b"verified contents").unwrap();
        }
        let mirror = paths.mirror("manifest", || Ok(()));
        assert!(
            primary.is_ok() && mirror.is_ok(),
            "HDD: {primary:#?}\nSSD: {mirror:#?}"
        );
    }

    #[test]
    fn quota_lock_is_shared_with_an_independent_process() {
        use std::process::Command;
        use std::time::{Duration, Instant};

        const CHILD: &str = "EXEDITOR_TEST_CACHE_QUOTA_CHILD";
        const TEST: &str = "cache::disk::tests::quota_lock_is_shared_with_an_independent_process";
        let wait_for = |path: &Path| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !path.is_file() {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {}",
                    path.display()
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        if let Some(dir) = std::env::var_os(CHILD) {
            let dir = PathBuf::from(dir);
            let lock = File::options()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(dir.join(".exeditor-hot-v1/quota.lock"))
                .unwrap();
            lock.try_lock().unwrap();
            fs::write(dir.join("ready"), []).unwrap();
            wait_for(&dir.join("release"));
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join(".exeditor-hot-v1")).unwrap();
        let input = root.join("input.csv");
        fs::write(&input, b"a\n").unwrap();
        let policy = DiskPolicy {
            ssd: Some(root.into()),
            ..Default::default()
        };
        let source = Source::open_with_policy(&input, CsvOptions::default(), policy).unwrap();
        let paths = Paths::new(&source);
        fs::create_dir_all(&paths.primary).unwrap();
        fs::write(paths.primary.join("rows.nav"), b"navigation").unwrap();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--quiet"])
            .env(CHILD, root)
            .spawn()
            .unwrap();
        wait_for(&root.join("ready"));
        let busy = paths.mirror("rows.nav", || Ok(()));
        fs::write(root.join("release"), []).unwrap();
        assert!(child.wait().unwrap().success());
        assert!(busy.unwrap_err().to_string().contains("SSD занят"));
        paths.mirror("rows.nav", || Ok(())).unwrap();
    }
}
