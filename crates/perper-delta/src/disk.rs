//! Durability on a local disk (spec §5.2).
//!
//! An S3-compatible store confirms a request after the object is durable. A
//! local file system confirms a write that can still be lost with the power,
//! so files and the directories that name them are synced explicitly.

use std::collections::HashSet;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::error::{Error, Result};
use crate::storage::lock;

/// The directory of a local storage.
#[derive(Clone, Debug)]
pub(crate) struct Disk {
    /// The configured directory. It existed before this library.
    root: PathBuf,
    /// Directories below the root whose names are durable, their own and those
    /// of all directories above them.
    named: Arc<Mutex<HashSet<PathBuf>>>,
}

impl Disk {
    pub(crate) fn new(root: PathBuf) -> Self {
        Self {
            root,
            named: Arc::default(),
        }
    }

    /// Returns when the files, their names and the names of the directories
    /// above them survive a loss of power.
    pub(crate) async fn persist(&self, files: Vec<PathBuf>) -> Result<()> {
        let disk = self.clone();
        tokio::task::spawn_blocking(move || disk.sync(&files)).await?
    }

    fn sync(&self, files: &[PathBuf]) -> Result<()> {
        let mut directories = HashSet::new();
        for file in files {
            sync_path(file)?;
            directories.extend(file.parent());
        }
        for directory in directories {
            sync_path(directory)?;
            let unknown: Vec<&Path> = {
                let named = lock(&self.named);
                directory
                    .ancestors()
                    .take_while(|above| *above != self.root && !named.contains(*above))
                    .collect()
            };
            for parent in unknown.iter().filter_map(|inner| inner.parent()) {
                sync_path(parent)?;
            }
            // Only now, because a retry stops at the first known directory.
            lock(&self.named).extend(unknown.into_iter().map(Path::to_owned));
        }
        Ok(())
    }
}

/// Works for files and directories alike.
fn sync_path(path: &Path) -> Result<()> {
    File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(Error::local(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_new_name_up_to_the_root_is_synced_once() {
        let root = tempfile::tempdir().unwrap();
        let disk = Disk::new(root.path().to_owned());
        let make = |inside: &str| {
            let path = root.path().join(inside);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "x").unwrap();
            path
        };
        let named = || {
            let mut named: Vec<_> = lock(&disk.named)
                .iter()
                .map(|path| path.strip_prefix(root.path()).unwrap().to_owned())
                .collect();
            named.sort();
            named
        };
        disk.sync(&[make("a/b/1"), make("a/c/2"), make("3")])
            .unwrap();
        let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert_eq!(named(), paths(&["a", "a/b", "a/c"]));
        // A new directory next to known ones still gets its name synced.
        disk.sync(&[make("a/d/4")]).unwrap();
        assert_eq!(named(), paths(&["a", "a/b", "a/c", "a/d"]));

        let missing = disk.sync(&[root.path().join("a/none")]);
        assert!(matches!(missing, Err(Error::LocalFile { .. })));
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_sync_above_fails_every_retry_until_it_succeeds() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        let disk = Disk::new(root.path().to_owned());
        let above = root.path().join("a");
        std::fs::create_dir_all(above.join("b/c")).unwrap();
        let file = above.join("b/c/1");
        std::fs::write(&file, "x").unwrap();
        // Can be passed through, but not opened and so not synced.
        let allow = |mode| {
            std::fs::set_permissions(&above, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        allow(0o300);
        if File::open(&above).is_ok() {
            eprintln!("skipped: this user may open every directory");
            return;
        }
        for _ in 0..3 {
            let failed = disk.sync(std::slice::from_ref(&file));
            assert!(matches!(failed, Err(Error::LocalFile { path, .. }) if path == above));
            assert!(lock(&disk.named).is_empty());
        }
        allow(0o700);
        disk.sync(std::slice::from_ref(&file)).unwrap();
        assert_eq!(lock(&disk.named).len(), 3);
    }
}
