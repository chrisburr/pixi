//! Keeps the build and host prefixes of a reused source build directory equal
//! to the packages they were installed with.
//!
//! The build directory of a source package is reused between builds to keep
//! them incremental, and so are its build and host prefixes. A build writes
//! into these prefixes, most notably by installing the package into
//! `$PREFIX`, and the installer only knows about the files of the packages it
//! installed. Without cleaning up, the next build of the package would see the
//! files of the previous build in its host prefix (and package any of them its
//! own install no longer writes).
//!
//! The prefixes are snapshotted after they are installed and compared with
//! the snapshot after the build. What the build added is recorded next to the
//! prefixes and removed before the next build, so that the prefixes stay
//! available for inspecting a failed build. If the build changed or removed
//! anything that was installed, or did not finish, the prefixes are recreated
//! instead. So are prefixes without a record: they were last used by a pixi
//! version that did not track the changes of its builds.

use std::{
    collections::HashMap,
    fs::Metadata,
    io,
    path::{Path, PathBuf},
    time::SystemTime,
};

use serde::{Deserialize, Serialize};

/// Name of the file, in the build directory, that records the changes a build
/// made to its prefixes.
const PREFIX_CHANGES_FILE: &str = "prefix-changes.json";

/// The state of an entry of a prefix, as far as it is needed to tell whether
/// a build changed it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum EntryState {
    Directory,
    File {
        len: u64,
        modified: Option<SystemTime>,
    },
    Symlink {
        target: PathBuf,
    },
    Other,
}

impl EntryState {
    fn read(path: &Path, metadata: &Metadata) -> io::Result<Self> {
        let file_type = metadata.file_type();
        Ok(if file_type.is_symlink() {
            EntryState::Symlink {
                target: fs_err::read_link(path)?,
            }
        } else if file_type.is_dir() {
            EntryState::Directory
        } else if file_type.is_file() {
            EntryState::File {
                len: metadata.len(),
                modified: metadata.modified().ok(),
            }
        } else {
            EntryState::Other
        })
    }
}

/// The entries of a prefix, by their path relative to the prefix.
#[derive(Debug)]
pub struct PrefixSnapshot {
    root: PathBuf,
    entries: HashMap<PathBuf, EntryState>,
}

impl PrefixSnapshot {
    /// Records every entry below `root`, without following symlinks.
    pub fn capture(root: &Path) -> io::Result<Self> {
        let mut entries = HashMap::new();
        let mut pending = vec![PathBuf::new()];
        while let Some(relative) = pending.pop() {
            for entry in fs_err::read_dir(root.join(&relative))? {
                let entry = entry?;
                let path = entry.path();
                let state = EntryState::read(&path, &fs_err::symlink_metadata(&path)?)?;
                let relative = relative.join(entry.file_name());
                if state == EntryState::Directory {
                    pending.push(relative.clone());
                }
                entries.insert(relative, state);
            }
        }
        Ok(Self {
            root: root.to_path_buf(),
            entries,
        })
    }

    /// Compares the prefix with the snapshot. Returns the paths that were
    /// added, without the contents of added directories, or `None` if an
    /// entry of the snapshot was changed or removed.
    pub fn added_paths(&self) -> io::Result<Option<Vec<PathBuf>>> {
        let mut added = Vec::new();
        let mut seen = 0;
        let mut pending = vec![PathBuf::new()];
        while let Some(relative) = pending.pop() {
            for entry in fs_err::read_dir(self.root.join(&relative))? {
                let entry = entry?;
                let relative = relative.join(entry.file_name());
                let Some(expected) = self.entries.get(&relative) else {
                    added.push(relative);
                    continue;
                };
                let path = entry.path();
                let state = EntryState::read(&path, &fs_err::symlink_metadata(&path)?)?;
                if &state != expected {
                    return Ok(None);
                }
                seen += 1;
                if state == EntryState::Directory {
                    pending.push(relative);
                }
            }
        }
        if seen != self.entries.len() {
            return Ok(None);
        }
        added.sort();
        Ok(Some(added))
    }
}

/// What the last build did to the prefixes of a build directory, as recorded
/// in [`PREFIX_CHANGES_FILE`]. Without that file, the prefixes are either
/// being installed, or were last used by a build that did not record its
/// changes, and their content is unknown if they exist.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case", tag = "state")]
enum PrefixChanges {
    /// A build is running, did not finish, or changed what was installed: the
    /// content of the prefixes is unknown.
    Unknown,
    /// The build only added these paths, relative to their prefix.
    Added { prefixes: Vec<AddedPaths> },
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct AddedPaths {
    prefix: PathBuf,
    paths: Vec<PathBuf>,
}

/// The prefixes of a build directory whose changes are tracked across
/// builds.
pub struct TrackedPrefixes {
    changes_file: PathBuf,
    prefixes: Vec<PathBuf>,
}

impl TrackedPrefixes {
    /// Tracks `prefixes`, recording their changes in `build_directory`.
    pub fn new(build_directory: &Path, prefixes: Vec<PathBuf>) -> Self {
        Self {
            changes_file: build_directory.join(PREFIX_CHANGES_FILE),
            prefixes,
        }
    }

    /// Undoes what the previous build did to the prefixes, so that installing
    /// the packages into them again results in exactly these packages.
    ///
    /// Removes the paths the previous build added, or the prefixes entirely if
    /// what it did is unknown. Prefixes without a record were last used by a
    /// build that did not track its changes (a pixi version without this
    /// tracking), so their content is unknown as well.
    pub fn reset(&self) -> io::Result<()> {
        let changes = match fs_err::read_to_string(&self.changes_file) {
            Ok(content) => serde_json::from_str(&content).unwrap_or(PrefixChanges::Unknown),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if !self.any_prefix_exists()? {
                    // A new build directory, nothing to undo.
                    return Ok(());
                }
                PrefixChanges::Unknown
            }
            Err(err) => return Err(err),
        };
        let undone = match &changes {
            PrefixChanges::Added { prefixes } => match self.remove_added(prefixes) {
                Ok(()) => true,
                Err(err) => {
                    tracing::debug!("failed to remove the files of the previous build: {err}");
                    false
                }
            },
            PrefixChanges::Unknown => false,
        };
        if !undone {
            for prefix in &self.prefixes {
                tracing::debug!(
                    "removing {}, the previous build left it in an unknown state",
                    prefix.display()
                );
                remove_path(prefix)?;
            }
        }
        match fs_err::remove_file(&self.changes_file) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    fn any_prefix_exists(&self) -> io::Result<bool> {
        for prefix in &self.prefixes {
            match fs_err::symlink_metadata(prefix) {
                Ok(_) => return Ok(true),
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        Ok(false)
    }

    fn remove_added(&self, added: &[AddedPaths]) -> io::Result<()> {
        // The prefixes are the ones recorded, or the paths are not ours.
        if added.len() != self.prefixes.len()
            || added
                .iter()
                .zip(&self.prefixes)
                .any(|(added, prefix)| &added.prefix != prefix)
        {
            return Err(io::Error::other("the prefixes changed"));
        }
        for AddedPaths { prefix, paths } in added {
            for path in paths {
                if path.is_absolute()
                    || path
                        .components()
                        .any(|component| !matches!(component, std::path::Component::Normal(_)))
                {
                    return Err(io::Error::other(format!(
                        "invalid path '{}'",
                        path.display()
                    )));
                }
                remove_path(&prefix.join(path))?;
            }
        }
        Ok(())
    }

    /// Snapshots the freshly installed prefixes before a build writes into
    /// them, and marks their content as unknown until
    /// [`Self::record_changes`] records what the build did.
    ///
    /// Returns `None` if the prefixes could not be snapshotted; they are then
    /// recreated for the next build.
    pub fn snapshot(&self) -> io::Result<Option<Vec<PrefixSnapshot>>> {
        self.write(&PrefixChanges::Unknown)?;
        let snapshots = self
            .prefixes
            .iter()
            .map(|prefix| PrefixSnapshot::capture(prefix))
            .collect::<io::Result<Vec<_>>>();
        match snapshots {
            Ok(snapshots) => Ok(Some(snapshots)),
            Err(err) => {
                tracing::debug!("failed to snapshot the build prefixes: {err}");
                Ok(None)
            }
        }
    }

    /// Records what the build did to the prefixes since `snapshots` were
    /// taken, for [`Self::reset`] to undo before the next build. Leaves the
    /// content of the prefixes unknown if the build changed what was
    /// installed.
    pub fn record_changes(&self, snapshots: &[PrefixSnapshot]) -> io::Result<()> {
        let mut prefixes = Vec::with_capacity(snapshots.len());
        for snapshot in snapshots {
            match snapshot.added_paths()? {
                Some(paths) => prefixes.push(AddedPaths {
                    prefix: snapshot.root.clone(),
                    paths,
                }),
                None => {
                    tracing::debug!(
                        "the build changed the packages installed in {}, it will be recreated",
                        snapshot.root.display()
                    );
                    return Ok(());
                }
            }
        }
        self.write(&PrefixChanges::Added { prefixes })
    }

    fn write(&self, changes: &PrefixChanges) -> io::Result<()> {
        let content = serde_json::to_string(changes).map_err(io::Error::other)?;
        // Written to a temporary file first, a torn write must not be taken
        // for a valid record.
        let temporary = self.changes_file.with_extension("json.tmp");
        fs_err::write(&temporary, content)?;
        fs_err::rename(&temporary, &self.changes_file)
    }
}

/// Removes a file, symlink or directory tree. Succeeds if it does not exist.
fn remove_path(path: &Path) -> io::Result<()> {
    let result = match fs_err::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => fs_err::remove_dir_all(path),
        Ok(_) => fs_err::remove_file(path),
        Err(err) => Err(err),
    };
    match result {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        _tmp: tempfile::TempDir,
        build_directory: PathBuf,
        host: PathBuf,
        build: PathBuf,
    }

    impl Fixture {
        /// A build directory with prefixes holding an "installed" package.
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let build_directory = tmp.path().to_path_buf();
            let host = build_directory.join("host");
            let build = build_directory.join("bld");
            for prefix in [&host, &build] {
                fs_err::create_dir_all(prefix.join("conda-meta")).unwrap();
                fs_err::create_dir_all(prefix.join("lib")).unwrap();
                fs_err::write(prefix.join("conda-meta/dep-1-0.json"), "{}").unwrap();
                fs_err::write(prefix.join("lib/libdep.so"), "dep").unwrap();
            }
            Self {
                _tmp: tmp,
                build_directory,
                host,
                build,
            }
        }

        fn prefixes(&self) -> TrackedPrefixes {
            TrackedPrefixes::new(
                &self.build_directory,
                vec![self.build.clone(), self.host.clone()],
            )
        }

        fn changes(&self) -> Option<PrefixChanges> {
            fs_err::read_to_string(self.build_directory.join(PREFIX_CHANGES_FILE))
                .ok()
                .map(|content| serde_json::from_str(&content).unwrap())
        }
    }

    /// What a build installing the package into `$PREFIX` leaves behind.
    fn install_package(prefix: &Path) {
        fs_err::create_dir_all(prefix.join("include/pkg")).unwrap();
        fs_err::write(prefix.join("include/pkg/pkg.h"), "pkg").unwrap();
        fs_err::write(prefix.join("lib/libpkg.so"), "pkg").unwrap();
    }

    #[test]
    fn files_added_by_a_build_are_removed_before_the_next_build() {
        let fixture = Fixture::new();
        let prefixes = fixture.prefixes();

        let snapshots = prefixes.snapshot().unwrap().unwrap();
        install_package(&fixture.host);
        prefixes.record_changes(&snapshots).unwrap();

        // Kept until the next build, to inspect the build.
        assert!(fixture.host.join("lib/libpkg.so").exists());
        assert_eq!(
            fixture.changes(),
            Some(PrefixChanges::Added {
                prefixes: vec![
                    AddedPaths {
                        prefix: fixture.build.clone(),
                        paths: vec![],
                    },
                    AddedPaths {
                        prefix: fixture.host.clone(),
                        paths: vec![PathBuf::from("include"), PathBuf::from("lib/libpkg.so")],
                    },
                ],
            })
        );

        prefixes.reset().unwrap();
        assert!(!fixture.host.join("include").exists());
        assert!(!fixture.host.join("lib/libpkg.so").exists());
        // The installed package is kept.
        assert!(fixture.host.join("lib/libdep.so").exists());
        assert!(fixture.host.join("conda-meta/dep-1-0.json").exists());
        assert!(fixture.build.join("lib/libdep.so").exists());
        assert_eq!(fixture.changes(), None);
    }

    #[test]
    fn prefixes_are_recreated_if_a_build_changed_an_installed_file() {
        let fixture = Fixture::new();
        let prefixes = fixture.prefixes();

        let snapshots = prefixes.snapshot().unwrap().unwrap();
        install_package(&fixture.host);
        fs_err::write(fixture.build.join("lib/libdep.so"), "overwritten").unwrap();
        prefixes.record_changes(&snapshots).unwrap();
        assert_eq!(fixture.changes(), Some(PrefixChanges::Unknown));

        prefixes.reset().unwrap();
        assert!(!fixture.host.exists());
        assert!(!fixture.build.exists());
        assert_eq!(fixture.changes(), None);
    }

    #[test]
    fn prefixes_are_recreated_if_a_build_removed_an_installed_file() {
        let fixture = Fixture::new();
        let prefixes = fixture.prefixes();

        let snapshots = prefixes.snapshot().unwrap().unwrap();
        fs_err::remove_file(fixture.host.join("lib/libdep.so")).unwrap();
        prefixes.record_changes(&snapshots).unwrap();
        assert_eq!(fixture.changes(), Some(PrefixChanges::Unknown));

        prefixes.reset().unwrap();
        assert!(!fixture.host.exists());
    }

    #[test]
    fn prefixes_are_recreated_after_an_interrupted_build() {
        let fixture = Fixture::new();
        let prefixes = fixture.prefixes();

        // The build never got to record its changes.
        prefixes.snapshot().unwrap().unwrap();
        install_package(&fixture.host);

        prefixes.reset().unwrap();
        assert!(!fixture.host.exists());
        assert!(!fixture.build.exists());
    }

    #[test]
    fn prefixes_without_recorded_changes_are_recreated() {
        // A build directory of a pixi version that did not track the
        // changes: its prefixes may hold the files of earlier builds.
        let fixture = Fixture::new();
        install_package(&fixture.host);
        fixture.prefixes().reset().unwrap();
        assert!(!fixture.host.exists());
        assert!(!fixture.build.exists());
        assert_eq!(fixture.changes(), None);
    }

    #[test]
    fn new_build_directory_is_left_alone() {
        let fixture = Fixture::new();
        fs_err::remove_dir_all(&fixture.host).unwrap();
        fs_err::remove_dir_all(&fixture.build).unwrap();
        let prefixes = fixture.prefixes();
        prefixes.reset().unwrap();
        assert!(!fixture.host.exists());
        assert!(!fixture.build.exists());
        assert_eq!(fixture.changes(), None);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_compared_without_following_them() {
        let fixture = Fixture::new();
        std::os::unix::fs::symlink("libdep.so", fixture.host.join("lib/libdep.so.1")).unwrap();
        let prefixes = fixture.prefixes();

        let snapshots = prefixes.snapshot().unwrap().unwrap();
        // A symlink added by the build that points into the prefix.
        std::os::unix::fs::symlink("libdep.so", fixture.host.join("lib/libpkg.so")).unwrap();
        prefixes.record_changes(&snapshots).unwrap();

        prefixes.reset().unwrap();
        assert!(fixture.host.join("lib/libdep.so").exists());
        assert!(fixture.host.join("lib/libdep.so.1").exists());
        assert!(!fixture.host.join("lib/libpkg.so").exists());
    }
}
