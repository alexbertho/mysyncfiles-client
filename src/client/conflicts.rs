//! Resolution of the versions set aside in this mirror. Their contents only
//! travel over the loopback bridge, and are never sent to the server for display.
use super::{LocalState, hash_reader, load_state, open_profile_lock, unchanged_capture};
use crate::{
    conflict_protocol::{Content, Operation, Resolution, Resolved},
    local_fs::{ConflictCopy, ConflictOrigin, LocalEntry, Mirror},
};
use anyhow::{Context, Result, bail};
use fs2::FileExt;
use std::{
    io::ErrorKind,
    path::PathBuf,
    time::{Duration, Instant},
};

/// The profile and mirror behind one bridge origin, never chosen by a request.
#[derive(Clone)]
pub struct Storage {
    pub config_path: PathBuf,
    pub root: PathBuf,
}

/// Errors meant for the browser are bare codes, the others are only logged.
pub(super) const REFUSALS: [&str; 8] = [
    "conflict_changed",
    "copy_unavailable",
    "filesystem_unsupported",
    "local_changed",
    "original_unavailable",
    "path_conflict",
    "sync_in_progress",
    "sync_pending",
];

pub(super) fn run(storage: &Storage, operation: Operation) -> Result<serde_json::Value> {
    let mirror = Mirror::open(&storage.root)?;
    Ok(match operation {
        Operation::List {} => {
            // Every download briefly captures the file it replaces in the same
            // store. Those copies only exist during a pass, so exclude it.
            let _lock = wait_for_lock(storage)?;
            let state = load_state(&storage.config_path)?;
            serde_json::to_value(
                mirror.conflicts("", |origin| Ok(free_copies(&mirror, &state, origin).next()))?,
            )?
        }
        Operation::Read { id } => {
            let copy = mirror.conflict("", &id)?.context("conflict_changed")?;
            serde_json::to_value(Content {
                id,
                text: copy.text()?,
                version: copy.version,
            })?
        }
        Operation::Resolve {
            id,
            version,
            resolution,
            revision,
            sha256,
        } => {
            let _lock = wait_for_lock(storage)?;
            let copy = mirror
                .conflict("", &id)?
                .filter(|copy| copy.version == version)
                .context("conflict_changed")?;
            let path = match resolution {
                Resolution::KeepServer => {
                    copy.entry.remove()?;
                    None
                }
                Resolution::KeepBoth => {
                    let state = load_state(&storage.config_path)?;
                    Some(keep_both(&mirror, &state, &copy)?)
                }
                Resolution::KeepMine => {
                    let state = load_state(&storage.config_path)?;
                    keep_mine(&mirror, &state, &copy, revision, sha256.as_ref(), || {})?;
                    Some(copy.origin.path.clone())
                }
            };
            copy.remove_empty_parents();
            serde_json::to_value(Resolved { path })?
        }
    })
}

/// The daemon holds this lock for a whole pass. The browser can retry, so do
/// not queue behind a long one: the bridge has its own request deadline.
fn wait_for_lock(storage: &Storage) -> Result<std::fs::File> {
    let lock = open_profile_lock(&storage.config_path)?;
    let start = Instant::now();
    while FileExt::try_lock_exclusive(&lock).is_err() {
        if start.elapsed() > Duration::from_secs(3) {
            bail!("sync_in_progress");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(lock)
}

/// Unused here and, as far as the last synchronization knows, on the server.
/// A later addition elsewhere is an ordinary conflict: nothing is replaced.
fn free_copies<'a>(
    mirror: &'a Mirror,
    state: &'a LocalState,
    origin: &'a ConflictOrigin,
) -> impl Iterator<Item = String> + 'a {
    let live = |path: &str| {
        state
            .entries
            .get(path)
            .is_some_and(|seen| seen.sha256.is_some())
    };
    origin.copies().filter(move |path| {
        !live(path)
            && !path.match_indices('/').any(|(end, _)| live(&path[..end]))
            && mirror.entry(path, false).is_ok_and(|entry| {
                entry.is_none_or(|entry| entry.exists().is_ok_and(|exists| !exists))
            })
    })
}

fn keep_both(mirror: &Mirror, state: &LocalState, copy: &ConflictCopy) -> Result<String> {
    for path in free_copies(mirror, state, &copy.origin) {
        let Ok(Some(target)) = mirror.entry(&path, true) else {
            continue; // A parent is a local file or link.
        };
        match copy.entry.move_to(&target) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    bail!("copy_unavailable")
}

/// Put the copy back in the mirror, where the next pass uploads it on top of
/// the revision that was displayed. If the server changed meanwhile, that pass
/// sets this version aside again instead of overwriting the new one.
fn keep_mine(
    mirror: &Mirror,
    state: &LocalState,
    copy: &ConflictCopy,
    revision: i64,
    sha256: Option<&String>,
    after_check: impl FnOnce(),
) -> Result<()> {
    if copy.origin.truncated || copy.origin.directory.is_some() {
        bail!("original_unavailable");
    }
    let path = &copy.origin.path;
    let seen = state.entries.get(path);
    if seen.map_or(0, |seen| seen.revision) != revision
        || seen.and_then(|seen| seen.sha256.as_ref()) != sha256
    {
        bail!("sync_pending");
    }
    let Some(expected) = sha256 else {
        // Deleted on the server: only an unoccupied name can be restored.
        let target = mirror
            .entry(path, true)
            .ok()
            .flatten()
            .context("path_conflict")?;
        return match copy.entry.move_to(&target) {
            Err(error) if error.kind() == ErrorKind::AlreadyExists => bail!("local_changed"),
            result => Ok(result?),
        };
    };
    let target = mirror.entry(path, false)?.context("local_changed")?;
    if !holds(&target, expected) {
        bail!("local_changed");
    }
    after_check();
    // Swapping never leaves the name empty, which a pass interrupted here
    // would later synchronize as a deletion.
    copy.entry.exchange(&target).map_err(|error| {
        if error.kind() == ErrorKind::NotFound {
            anyhow::anyhow!("local_changed")
        } else if matches!(error.raw_os_error(), Some(22 | 38 | 95)) {
            anyhow::anyhow!("filesystem_unsupported") // EINVAL, ENOSYS, EOPNOTSUPP
        } else {
            error.into()
        }
    })?;
    // The private name now holds the previous mirror file. Discard it only if
    // it is still exactly the server version, including late edits.
    let unchanged = copy.entry.read().and_then(|file| {
        let mut file = file.context("captured file disappeared")?;
        unchanged_capture(mirror, &mut file, Some(expected), || {})
    });
    if !matches!(unchanged, Ok(true)) {
        copy.entry.exchange(&target)?;
        bail!("local_changed");
    }
    copy.entry.remove()
}

fn holds(entry: &LocalEntry, expected: &str) -> bool {
    let digest = entry
        .read()
        .and_then(|file| hash_reader(file.context("missing file")?, || Ok(())));
    digest.is_ok_and(|digest| digest == expected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        auth_protocol::hash,
        client::{Seen, acquire_lock, save_state},
        conflict_protocol::{Conflict, Conflicts},
    };
    use std::fs;

    struct Fixture {
        _dir: tempfile::TempDir,
        storage: Storage,
        state: LocalState,
    }

    impl Fixture {
        fn new() -> Result<Self> {
            let dir = tempfile::tempdir()?;
            let root = dir.path().join("mirror");
            fs::create_dir(&root)?;
            Ok(Self {
                storage: Storage {
                    config_path: dir.path().join("config.json"),
                    root,
                },
                _dir: dir,
                state: LocalState::default(),
            })
        }
        /// A file as the last pass left it: `None` is a deletion.
        fn synchronized(&mut self, path: &str, revision: i64, content: Option<&str>) -> Result<()> {
            let file = self.storage.root.join(path);
            fs::create_dir_all(file.parent().unwrap())?;
            if let Some(content) = content {
                fs::write(file, content)?;
            }
            let sha256 = content.map(hash);
            self.state
                .entries
                .insert(path.into(), Seen { revision, sha256 });
            save_state(&self.storage.config_path, &self.state)
        }
        fn set_aside(&self, path: &str, content: &str) -> Result<()> {
            let mirror = Mirror::open(&self.storage.root)?;
            let (entry, display) = mirror.conflict_entry(path)?;
            fs::write(self.storage.root.join("captured"), content)?;
            mirror.entry("captured", false)?.unwrap().move_to(&entry)?;
            assert!(display.starts_with(".mysync-conflicts/"));
            Ok(())
        }
        fn run(&self, operation: Operation) -> Result<serde_json::Value> {
            run(&self.storage, operation)
        }
        fn list(&self) -> Result<Vec<Conflict>> {
            let list: Conflicts = serde_json::from_value(self.run(Operation::List {})?)?;
            assert!(list.complete);
            Ok(list.conflicts)
        }
        fn resolve(
            &self,
            copy: &Conflict,
            resolution: Resolution,
            revision: i64,
            content: Option<&str>,
        ) -> Result<Option<String>> {
            let value = self.run(Operation::Resolve {
                id: copy.id.clone(),
                version: copy.version.clone(),
                resolution,
                revision,
                sha256: content.map(hash),
            })?;
            Ok(serde_json::from_value::<Resolved>(value)?.path)
        }
        fn read(&self, path: &str) -> Option<String> {
            fs::read_to_string(self.storage.root.join(path)).ok()
        }
        fn store_is_empty(&self) -> bool {
            fs::read_dir(self.storage.root.join(".mysync-conflicts"))
                .unwrap()
                .next()
                .is_none()
        }
    }

    fn refusal(result: Result<Option<String>>) -> String {
        let code = result.unwrap_err().to_string();
        assert!(REFUSALS.contains(&code.as_str()), "{code}");
        code
    }

    #[test]
    fn resolutions_apply_to_the_versions_on_display() -> Result<()> {
        let mut f = Fixture::new()?;
        f.synchronized("dir/a.txt", 3, Some("server"))?;
        f.set_aside("dir/a.txt", "both")?;
        // Known on the server but not present here, or only present here.
        f.synchronized("dir/a (1).txt", 4, Some("x"))?;
        fs::remove_file(f.storage.root.join("dir/a (1).txt"))?;
        fs::write(f.storage.root.join("dir/a (2).txt"), "local")?;
        let copy = f.list()?.remove(0);
        assert_eq!((copy.path.as_str(), copy.size), ("dir/a.txt", 4));
        let value = f.run(Operation::Read {
            id: copy.id.clone(),
        })?;
        assert_eq!(value["text"], "both");
        assert_eq!(value["version"], copy.version);
        let path = f.resolve(&copy, Resolution::KeepBoth, 3, Some("server"))?;
        assert_eq!(path, copy.copy_path);
        assert_eq!(path.as_deref(), Some("dir/a (3).txt"));
        assert_eq!(f.read("dir/a (3).txt").as_deref(), Some("both"));
        assert_eq!(f.read("dir/a (2).txt").as_deref(), Some("local"));
        assert!(f.store_is_empty());

        f.set_aside("dir/a.txt", "discarded")?;
        let copy = f.list()?.remove(0);
        f.resolve(&copy, Resolution::KeepServer, 0, None)?;
        assert_eq!(f.read("dir/a.txt").as_deref(), Some("server"));
        assert!(f.store_is_empty());
        for resolution in [Resolution::KeepBoth, Resolution::KeepMine] {
            assert_eq!(
                refusal(f.resolve(&copy, resolution, 3, Some("server"))),
                "conflict_changed"
            );
        }

        f.set_aside("dir/a.txt", "mine")?;
        let copy = f.list()?.remove(0);
        f.resolve(&copy, Resolution::KeepMine, 3, Some("server"))?;
        assert_eq!(f.read("dir/a.txt").as_deref(), Some("mine"));
        assert!(f.store_is_empty());
        // The checkpoint still names the replaced revision: the next pass
        // uploads on top of it, and cannot overwrite a newer one.
        assert_eq!(
            load_state(&f.storage.config_path)?.entries["dir/a.txt"].revision,
            3
        );

        f.synchronized("gone/b.txt", 7, None)?;
        fs::remove_dir(f.storage.root.join("gone"))?;
        f.set_aside("gone/b.txt", "restored")?;
        let copy = f.list()?.remove(0);
        f.resolve(&copy, Resolution::KeepMine, 7, None)?;
        assert_eq!(f.read("gone/b.txt").as_deref(), Some("restored"));
        Ok(())
    }

    #[test]
    fn changes_since_the_display_keep_every_version() -> Result<()> {
        let mut f = Fixture::new()?;
        f.synchronized("a.txt", 3, Some("server"))?;
        f.set_aside("a.txt", "mine")?;
        let copy = f.list()?.remove(0);
        let keep =
            |revision, content| refusal(f.resolve(&copy, Resolution::KeepMine, revision, content));
        assert_eq!(keep(4, Some("server")), "sync_pending");
        assert_eq!(keep(3, Some("newer")), "sync_pending");
        assert_eq!(keep(3, None), "sync_pending");
        fs::write(f.storage.root.join("a.txt"), "local edit")?;
        assert_eq!(keep(3, Some("server")), "local_changed");
        fs::remove_file(f.storage.root.join("a.txt"))?;
        assert_eq!(keep(3, Some("server")), "local_changed");
        fs::create_dir(f.storage.root.join("a.txt"))?;
        assert_eq!(keep(3, Some("server")), "local_changed");
        fs::remove_dir(f.storage.root.join("a.txt"))?;
        fs::write(f.storage.root.join("a.txt"), "server")?;

        // An edit between the check and the swap is put back in place.
        let mirror = Mirror::open(&f.storage.root)?;
        let entry = mirror.conflict("", &copy.id)?.unwrap();
        let late = f.storage.root.join("a.txt");
        let result = keep_mine(&mirror, &f.state, &entry, 3, Some(&hash("server")), || {
            fs::write(&late, "late edit").unwrap()
        });
        assert_eq!(result.unwrap_err().to_string(), "local_changed");
        assert_eq!(f.read("a.txt").as_deref(), Some("late edit"));
        assert_eq!(entry.text()?.as_deref(), Some("mine"));
        let current = f.list()?.remove(0);
        assert_eq!((current.id, current.size), (copy.id.clone(), 4));

        // So is an edit of the copy itself, for every resolution.
        fs::write(&late, "server")?;
        let copy = f.list()?.remove(0);
        let store = f.storage.root.join(".mysync-conflicts");
        let file = fs::read_dir(&store)?.next().unwrap()?.path();
        fs::write(&file, "MINE")?;
        for resolution in [
            Resolution::KeepBoth,
            Resolution::KeepServer,
            Resolution::KeepMine,
        ] {
            assert_eq!(
                refusal(f.resolve(&copy, resolution, 3, Some("server"))),
                "conflict_changed"
            );
        }
        assert_eq!(fs::read_to_string(&file)?, "MINE");
        Ok(())
    }

    #[test]
    fn displaced_directories_and_shortened_names_are_only_added() -> Result<()> {
        let mut f = Fixture::new()?;
        // A directory was displaced by a server file of the same name.
        fs::create_dir_all(f.storage.root.join("docs/sub"))?;
        fs::write(f.storage.root.join("docs/sub/a.txt"), "a")?;
        fs::write(f.storage.root.join("docs/b.txt"), "b")?;
        let mirror = Mirror::open(&f.storage.root)?;
        let (entry, _) = mirror.conflict_entry("docs")?;
        mirror.entry("docs", false)?.unwrap().move_to(&entry)?;
        f.synchronized("docs", 2, Some("server file"))?;
        let list = f.list()?;
        assert!(list.iter().all(|copy| copy.directory && !copy.truncated));
        for copy in &list {
            assert_eq!(
                refusal(f.resolve(copy, Resolution::KeepMine, 0, None)),
                "original_unavailable"
            );
            f.resolve(copy, Resolution::KeepBoth, 0, None)?;
        }
        assert_eq!(f.read("docs (1)/sub/a.txt").as_deref(), Some("a"));
        assert_eq!(f.read("docs (1)/b.txt").as_deref(), Some("b"));
        assert_eq!(f.read("docs").as_deref(), Some("server file"));
        assert!(f.store_is_empty());

        let name = "x".repeat(250);
        f.set_aside(&name, "mine")?;
        let copy = f.list()?.remove(0);
        assert!(copy.truncated);
        assert_eq!(
            refusal(f.resolve(&copy, Resolution::KeepMine, 0, None)),
            "original_unavailable"
        );
        let path = f.resolve(&copy, Resolution::KeepBoth, 0, None)?.unwrap();
        assert_eq!(f.read(&path).as_deref(), Some("mine"));

        // Its parent is now a file here: the copy stays where it is.
        f.set_aside("parent/a.txt", "mine")?;
        fs::write(f.storage.root.join("parent"), "file")?;
        let copy = f.list()?.remove(0);
        assert_eq!(
            refusal(f.resolve(&copy, Resolution::KeepBoth, 0, None)),
            "copy_unavailable"
        );
        assert_eq!(
            refusal(f.resolve(&copy, Resolution::KeepMine, 0, None)),
            "path_conflict"
        );
        assert_eq!(f.list()?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn links_and_running_passes_are_left_alone() -> Result<()> {
        use std::os::unix::fs::symlink;
        let mut f = Fixture::new()?;
        let outside = tempfile::tempdir()?;
        fs::write(outside.path().join("a.txt"), "server")?;
        f.synchronized("dir/a.txt", 1, Some("server"))?;
        f.set_aside("dir/a.txt", "mine")?;
        let copy = f.list()?.remove(0);
        fs::remove_dir_all(f.storage.root.join("dir"))?;
        symlink(outside.path(), f.storage.root.join("dir"))?;
        assert_eq!(
            refusal(f.resolve(&copy, Resolution::KeepMine, 1, Some("server"))),
            "local_changed"
        );
        assert_eq!(
            refusal(f.resolve(&copy, Resolution::KeepBoth, 1, Some("server"))),
            "copy_unavailable"
        );
        assert_eq!(fs::read_dir(outside.path())?.count(), 1);
        fs::remove_file(f.storage.root.join("dir"))?;
        fs::create_dir(f.storage.root.join("dir"))?;
        symlink(
            outside.path().join("a.txt"),
            f.storage.root.join("dir/a.txt"),
        )?;
        assert_eq!(
            refusal(f.resolve(&copy, Resolution::KeepMine, 1, Some("server"))),
            "local_changed"
        );
        assert_eq!(fs::read_to_string(outside.path().join("a.txt"))?, "server");

        let lock = acquire_lock(&f.storage.config_path).await?;
        assert_eq!(
            refusal(f.resolve(&copy, Resolution::KeepServer, 1, Some("server"))),
            "sync_in_progress"
        );
        assert_eq!(
            f.run(Operation::List {}).unwrap_err().to_string(),
            "sync_in_progress"
        );
        drop(lock);
        assert_eq!(f.list()?.len(), 1);
        Ok(())
    }
}
