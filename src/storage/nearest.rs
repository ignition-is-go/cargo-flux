//! Snapshots keyed by the git tree they were built from.
//!
//! A tree hash names exact source contents, so a run whose tree was already
//! built restores a snapshot with nothing left to compile, and a squash merge of
//! an up-to-date branch finds the snapshot that branch's run saved. Otherwise
//! the nearest ancestor commit with a snapshot is the best starting point.
//!
//! A pull request is usually checked out as a synthetic merge commit that
//! changes whenever its base moves, so its previous snapshot is not an ancestor.
//! A lane (a branch or pull request) therefore keeps a small pointer to the last
//! tree it saved, tried right after the exact tree.

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

use super::transfer;
use crate::cache::Store;
use crate::git::git_output;

pub struct Lineage {
    prefix: String,
    lane: Option<String>,
    tree: String,
}

impl Lineage {
    pub fn of_head(root: &Path, prefix: &str, lane: Option<&str>) -> Result<Self> {
        ensure!(!prefix.trim().is_empty(), "empty --nearest prefix");
        if let Some(lane) = lane {
            ensure!(!lane.trim().is_empty(), "empty --lane");
        }
        Ok(Self {
            prefix: prefix.trim_end_matches('/').to_owned(),
            lane: lane.map(str::to_owned),
            tree: git_output(root, ["rev-parse", "HEAD^{tree}"])?,
        })
    }

    pub fn key(&self) -> String {
        self.tree_key(&self.tree)
    }

    fn tree_key(&self, tree: &str) -> String {
        format!("{}/tree/{tree}", self.prefix)
    }

    fn lane_key(&self) -> Option<String> {
        self.lane
            .as_ref()
            .map(|lane| format!("{}/lane/{lane}", self.prefix))
    }

    /// Keys to try, nearest first: this tree, the lane's last saved tree, then
    /// the trees of up to `depth` ancestor commits, newest first.
    pub fn candidates(&self, root: &Path, store: &Store, depth: usize) -> Result<Vec<String>> {
        let mut trees = vec![self.tree.clone()];
        if let Some(tree) = self.read_lane(root, store)? {
            trees.push(tree);
        }
        if depth > 0 {
            let ancestors = git_output(
                root,
                [
                    "log",
                    "--format=%T",
                    &format!("--max-count={depth}"),
                    "HEAD^@",
                    "--",
                ],
            )
            // A root commit has no parents; there is nothing older to try.
            .unwrap_or_default();
            trees.extend(ancestors.lines().map(str::to_owned));
        }
        let mut keys = Vec::new();
        for tree in trees {
            let key = self.tree_key(&tree);
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        Ok(keys)
    }

    fn read_lane(&self, root: &Path, store: &Store) -> Result<Option<String>> {
        let Some(key) = self.lane_key() else {
            return Ok(None);
        };
        let file = tempfile::NamedTempFile::new()?;
        if !transfer(root, store, &key, false, file.path(), false, 0)? {
            return Ok(None);
        }
        let tree = fs::read_to_string(file.path())?.trim().to_owned();
        Ok(is_object_id(&tree).then_some(tree))
    }

    /// Point the lane at this tree, so its next run tries it even when the
    /// tree is no longer an ancestor.
    pub fn write_lane(&self, root: &Path, store: &Store) -> Result<()> {
        let Some(key) = self.lane_key() else {
            return Ok(());
        };
        let mut file = tempfile::NamedTempFile::new()?;
        std::io::Write::write_all(&mut file, self.tree.as_bytes())?;
        transfer(root, store, &key, true, file.path(), false, 0)?;
        Ok(())
    }

    /// Remember which key was restored, so a save of the same tree can be
    /// skipped: that snapshot is already stored.
    /// Remember which snapshot was restored and the state of `paths` right
    /// after, so a save can tell whether the run added anything.
    pub fn record_restore<P: AsRef<Path>>(
        &self,
        root: &Path,
        hit: Option<&str>,
        paths: &[P],
    ) -> Result<()> {
        let marker = self.marker(root);
        match hit {
            Some(hit) => {
                fs::create_dir_all(marker.parent().context("marker parent")?)?;
                fs::write(marker, format!("{hit}\n{}", contents_digest(root, paths)?))?;
            }
            None => match fs::remove_file(marker) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(error.into());
                }
                _ => (),
            },
        }
        Ok(())
    }

    /// True when this tree's snapshot was restored and `paths` have not
    /// changed since: saving would upload the same snapshot again. A run that
    /// built anything new, such as another profile, still saves.
    pub fn restored_unchanged<P: AsRef<Path>>(&self, root: &Path, paths: &[P]) -> Result<bool> {
        let Ok(marker) = fs::read_to_string(self.marker(root)) else {
            return Ok(false);
        };
        let Some((hit, digest)) = marker.split_once('\n') else {
            return Ok(false);
        };
        Ok(hit == self.key() && digest == contents_digest(root, paths)?)
    }

    fn marker(&self, root: &Path) -> PathBuf {
        root.join(".flux/storage/nearest")
            .join(format!("{:x}", Sha256::digest(self.prefix.as_bytes())))
    }
}

/// Digest of every file's path and size under `paths`. On an exactly restored
/// tree, anything Cargo newly builds (another profile, other features) is a
/// new unit with new paths. Modification times are left out because no-op
/// builds rewrite some outputs, such as uplifted `.d` files, unchanged.
/// Cargo's cache of `rustc -vV`; clippy and rustc each rewrite it with their
/// own output, so it changes without anything being built.
const RUSTC_INFO: &str = ".rustc_info.json";

fn contents_digest<P: AsRef<Path>>(root: &Path, paths: &[P]) -> Result<String> {
    let mut entries = Vec::new();
    let mut pending: Vec<PathBuf> = paths.iter().map(|path| root.join(path)).collect();
    while let Some(path) = pending.pop() {
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error).with_context(|| format!("stat {}", path.display())),
        };
        if metadata.is_dir() {
            for entry in fs::read_dir(&path)? {
                pending.push(entry?.path());
            }
        } else if path.file_name() != Some(RUSTC_INFO.as_ref()) {
            entries.push(format!("{}\0{}", path.display(), metadata.len()));
        }
    }
    entries.sort_unstable();
    let mut digest = Sha256::new();
    for entry in entries {
        digest.update(entry.as_bytes());
        digest.update(b"\n");
    }
    Ok(format!("{:x}", digest.finalize()))
}

fn is_object_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::is_object_id;

    #[test]
    fn lane_pointers_must_name_a_git_object() {
        assert!(is_object_id(&"a".repeat(40)));
        assert!(is_object_id(&"0".repeat(64)));
        assert!(!is_object_id(""));
        assert!(!is_object_id(&"g".repeat(40)));
        assert!(!is_object_id("../../etc/passwd"));
    }
}
