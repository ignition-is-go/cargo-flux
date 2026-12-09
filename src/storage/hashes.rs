//! Remembered content digests, so unchanged files are not rehashed.
//!
//! An entry is trusted only while the file's device, inode, length,
//! modification time and status-change time all match. The status-change time
//! cannot be set from user space, so a tool that writes a file and then puts
//! its old modification time back still invalidates the entry. Platforms
//! without that field never trust an entry and always hash.
//!
//! As with git's racily clean index entries, a file changed within `RACY` of
//! being recorded is not cached: a filesystem with coarse timestamps can give
//! a second write in that window the same stamp.
use super::*;

const FILE: &str = ".flux/storage/hashes-v1.json";
const RACY: i128 = 2_000_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Stamp {
    device: u64,
    inode: u64,
    length: u64,
    modified: i128,
    changed: i128,
}

impl Stamp {
    #[cfg(unix)]
    pub(super) fn of(path: &Path) -> Result<Option<Self>> {
        use std::os::unix::fs::MetadataExt;
        let metadata = fs::symlink_metadata(path)?;
        let nanos =
            |seconds: i64, nanos: i64| i128::from(seconds) * 1_000_000_000 + i128::from(nanos);
        Ok(Some(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            length: metadata.len(),
            modified: nanos(metadata.mtime(), metadata.mtime_nsec()),
            changed: nanos(metadata.ctime(), metadata.ctime_nsec()),
        }))
    }

    #[cfg(not(unix))]
    pub(super) fn of(_: &Path) -> Result<Option<Self>> {
        Ok(None)
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Hashes {
    entries: BTreeMap<PathBuf, (Stamp, String)>,
}

impl Hashes {
    /// A missing or unreadable cache is empty: it only ever saves work.
    pub(super) fn load(root: &Path) -> Self {
        fs::read(root.join(FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Digest of `root/path`, from the cache when its stamp still matches.
    pub(super) fn digest(&self, root: &Path, path: &Path) -> Result<(Option<Stamp>, String)> {
        let stamp = Stamp::of(&root.join(path))?;
        if let Some(stamp) = stamp
            && let Some((cached, digest)) = self.entries.get(path)
            && *cached == stamp
        {
            return Ok((Some(stamp), digest.clone()));
        }
        let digest = super::digest(&root.join(path))?;
        // A write while hashing would pair old bytes with a new stamp.
        let after = Stamp::of(&root.join(path))?;
        ensure!(after == stamp, "storage file changed while hashing");
        Ok((stamp, digest))
    }

    pub(super) fn record(&mut self, path: PathBuf, stamp: Option<Stamp>, digest: String) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |now| now.as_nanos() as i128);
        match stamp.filter(|stamp| stamp.modified.max(stamp.changed) + RACY <= now) {
            Some(stamp) => self.entries.insert(path, (stamp, digest)),
            None => self.entries.remove(&path),
        };
    }

    /// Forget entries under `paths` for files outside `keep`.
    pub(super) fn retain_only(&mut self, paths: &[PathBuf], keep: &BTreeSet<PathBuf>) {
        self.entries.retain(|path, _| {
            keep.contains(path) || !paths.iter().any(|root| path.starts_with(root))
        });
    }

    pub(super) fn store(&self, root: &Path) -> Result<()> {
        let file = root.join(FILE);
        let parent = file.parent().context("hash cache parent")?;
        fs::create_dir_all(parent)?;
        let mut pending = tempfile::NamedTempFile::new_in(parent)?;
        pending.write_all(&serde_json::to_vec(self)?)?;
        pending.persist(file)?;
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn files_changed_just_before_recording_are_rehashed() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = Path::new("file");
        fs::write(root.path().join(path), "contents")?;
        let mut hashes = Hashes::default();
        let stamp = Stamp::of(&root.path().join(path))?;
        hashes.record(path.to_owned(), stamp, "stale".into());
        assert_eq!(
            hashes.digest(root.path(), path)?.1,
            super::super::digest(&root.path().join(path))?
        );
        Ok(())
    }
}
