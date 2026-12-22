//! Filesystem capabilities for the Linux mirror. Never reconstruct an absolute
//! path for an operation after checking it: every component is opened relative
//! to an already-open directory, and symlinks are refused by the kernel.
use std::{fs::File, path::Path, sync::Arc};

use anyhow::{Context, Result, bail};
use rustix::{
    fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags},
    io::Errno,
};
use uuid::Uuid;

use crate::{
    auth_protocol::hash,
    conflict_protocol::{Conflict, Conflicts, LIST_LIMIT, MAX_COPIES, TEXT_BYTES, numbered_path},
    model::valid_path,
};

const CONFLICTS: &str = ".mysync-conflicts";
const CONFLICT_MARK: &str = ".conflict-";
const CONFLICT_SUFFIX: usize = CONFLICT_MARK.len() + 32;
// Displaying conflicts must stay bounded whatever accumulated in the store.
const CONFLICT_SCAN_LIMIT: usize = 20_000;
const CONFLICT_PATH_BYTES: usize = 1024 * 1024;

/// One reusable inotify instance per mirror: closing an instance may wait for
/// a kernel grace period, so creating/destroying one for every file is costly.
#[derive(Default)]
struct ChangeWatcher(std::sync::Mutex<Option<std::os::fd::OwnedFd>>);

pub(crate) struct ChangeWatch<'a> {
    watcher: std::sync::MutexGuard<'a, Option<std::os::fd::OwnedFd>>,
    id: i32,
}

impl ChangeWatcher {
    fn watch(&self, file: &File) -> std::io::Result<ChangeWatch<'_>> {
        use rustix::fs::inotify::{self, CreateFlags, WatchFlags};
        use std::os::fd::AsRawFd;
        let mut watcher = self.0.lock().unwrap();
        if watcher.is_none() {
            *watcher = Some(inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC)?);
        }
        // This kernel-owned name resolves the already-open inode, even after
        // a rename. Never re-resolve a user-supplied mirror pathname here.
        let id = inotify::add_watch(
            watcher.as_ref().unwrap(),
            format!("/proc/self/fd/{}", file.as_raw_fd()),
            WatchFlags::MODIFY
                | WatchFlags::ATTRIB
                | WatchFlags::CLOSE_WRITE
                | WatchFlags::MOVE_SELF
                | WatchFlags::DELETE_SELF,
        )?;
        Ok(ChangeWatch { watcher, id })
    }
}

impl ChangeWatch<'_> {
    pub fn unchanged(&self) -> bool {
        use rustix::fs::inotify::{ReadFlags, Reader};
        let mut buffer = [std::mem::MaybeUninit::uninit(); 512];
        let mut events = Reader::new(self.watcher.as_ref().unwrap(), &mut buffer);
        loop {
            match events.next() {
                Err(Errno::INTR) => continue,
                Err(Errno::AGAIN) => return true,
                Ok(event)
                    if event.wd() != self.id
                        && !event.events().contains(ReadFlags::QUEUE_OVERFLOW) =>
                {
                    continue;
                }
                // A current event, overflow, invalidation or error means the
                // recovery copy must be kept. Ignore old watches' IGNORED events.
                _ => return false,
            }
        }
    }
}

impl Drop for ChangeWatch<'_> {
    fn drop(&mut self) {
        let _ = fs::inotify::remove_watch(self.watcher.as_ref().unwrap(), self.id);
    }
}

const DIRECTORY_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

#[derive(Clone)]
struct Directory(Arc<File>);

impl Directory {
    fn child(&self, name: &str, create: bool) -> Result<Option<Self>> {
        if create {
            match fs::mkdirat(&*self.0, name, Mode::from_raw_mode(0o700)) {
                Ok(()) => self.0.sync_all()?,
                Err(Errno::EXIST) => {}
                Err(error) => return Err(error.into()),
            }
        }
        match fs::openat(&*self.0, name, DIRECTORY_FLAGS, Mode::empty()) {
            Ok(fd) => Ok(Some(Self(Arc::new(File::from(fd))))),
            Err(Errno::NOENT | Errno::NOTDIR) if !create => Ok(None),
            Err(error) => Err(error).with_context(|| format!("opening safe directory {name}")),
        }
    }

    fn entry(&self, name: String) -> LocalEntry {
        LocalEntry {
            directory: self.clone(),
            name,
        }
    }
}

#[derive(Clone)]
pub(crate) struct Mirror {
    root: Directory,
    changes: Arc<ChangeWatcher>,
}

pub(crate) struct LocalEntry {
    directory: Directory,
    name: String,
}

impl LocalEntry {
    pub fn is_directory(&self) -> Result<bool> {
        match fs::statat(
            &*self.directory.0,
            self.name.as_str(),
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Ok(stat) => Ok(FileType::from_raw_mode(stat.st_mode) == FileType::Directory),
            Err(Errno::NOENT) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub fn exists(&self) -> Result<bool> {
        match fs::statat(
            &*self.directory.0,
            self.name.as_str(),
            AtFlags::SYMLINK_NOFOLLOW,
        ) {
            Ok(_) => Ok(true),
            Err(Errno::NOENT) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// Kernel-atomic emptiness check: never recursively delete user contents.
    pub fn remove_empty_directory(&self) -> Result<bool> {
        match fs::unlinkat(&*self.directory.0, self.name.as_str(), AtFlags::REMOVEDIR) {
            Ok(()) => {
                self.directory.0.sync_all()?;
                Ok(true)
            }
            Err(Errno::NOTEMPTY | Errno::EXIST) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    pub fn read(&self) -> Result<Option<File>> {
        let fd = match fs::openat(
            &*self.directory.0,
            self.name.as_str(),
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(error) => return Err(error).context("opening a mirror file without symlinks"),
        };
        let file = File::from(fd);
        if !file.metadata()?.is_file() {
            bail!("refusing to access a non-regular file: {}", self.name);
        }
        Ok(Some(file))
    }

    /// Never overwrite a file created since the last observation.
    pub fn move_to(&self, destination: &Self) -> std::io::Result<()> {
        fs::renameat_with(
            &*self.directory.0,
            self.name.as_str(),
            &*destination.directory.0,
            destination.name.as_str(),
            RenameFlags::NOREPLACE,
        )?;
        // Both names must be durable before a checkpoint can acknowledge the
        // move. Keep using the pinned descriptors, including after a rename.
        destination.directory.0.sync_all()?;
        self.directory.0.sync_all()
    }

    /// Atomically swap two existing entries: neither name is ever missing.
    /// Refused by filesystems without this guarantee, never emulated.
    pub fn exchange(&self, other: &Self) -> std::io::Result<()> {
        fs::renameat_with(
            &*self.directory.0,
            self.name.as_str(),
            &*other.directory.0,
            other.name.as_str(),
            RenameFlags::EXCHANGE,
        )?;
        other.directory.0.sync_all()?;
        self.directory.0.sync_all()
    }

    /// Server blobs are immutable: a second name preserves one without a copy.
    #[allow(dead_code)]
    pub fn link_to(&self, destination: &Self) -> std::io::Result<()> {
        fs::linkat(
            &*self.directory.0,
            self.name.as_str(),
            &*destination.directory.0,
            destination.name.as_str(),
            AtFlags::empty(),
        )?;
        destination.directory.0.sync_all()
    }

    pub fn remove(&self) -> Result<()> {
        fs::unlinkat(&*self.directory.0, self.name.as_str(), AtFlags::empty())?;
        self.directory.0.sync_all()?;
        Ok(())
    }
}

/// Contains downloaded bytes only. Displaced local files must never be put in
/// staging: cancellation or startup cleanup would then destroy user data.
pub(crate) struct DownloadFile {
    pub entry: LocalEntry,
    pub file: File,
}

impl Drop for DownloadFile {
    fn drop(&mut self) {
        let _ = self.entry.remove();
    }
}

/// A path that was not completely observed. Its previous state must be kept.
#[derive(Clone, Debug)]
pub struct ScanIssue {
    pub path: String,
    pub error: String,
}

impl ScanIssue {
    pub fn affects(&self, path: &str) -> bool {
        self.path.is_empty()
            || self.path == path
            || path.starts_with(&format!("{}/", self.path))
            || self.path.starts_with(&format!("{path}/"))
    }
}

impl Mirror {
    pub fn open(path: &Path) -> Result<Self> {
        let fd = fs::open(path, DIRECTORY_FLAGS, Mode::empty())
            .context("opening the sync root without symlinks")?;
        Ok(Self {
            root: Directory(Arc::new(File::from(fd))),
            changes: Arc::new(ChangeWatcher::default()),
        })
    }

    pub fn watch_changes(&self, file: &File) -> std::io::Result<ChangeWatch<'_>> {
        self.changes.watch(file)
    }

    pub fn entry(&self, path: &str, create_parents: bool) -> Result<Option<LocalEntry>> {
        if !valid_path(path) {
            bail!("invalid mirror path: {path}");
        }
        let mut directory = self.root.clone();
        let mut components = path.split('/').peekable();
        while let Some(component) = components.next() {
            if components.peek().is_none() {
                return Ok(Some(directory.entry(component.to_owned())));
            }
            let Some(child) = directory.child(component, create_parents)? else {
                return Ok(None);
            };
            directory = child;
        }
        unreachable!("valid paths are nonempty")
    }

    pub fn read(&self, path: &str) -> Result<Option<File>> {
        match self.entry(path, false)? {
            Some(entry) => entry.read(),
            None => Ok(None),
        }
    }

    /// Enumerate and read through capabilities too: a valid relative path can
    /// exceed PATH_MAX once prefixed with the absolute mirror location. Reopen
    /// each queued directory from the root to keep descriptor usage bounded.
    pub fn visit_files(
        &self,
        conflicts: bool,
        visit: impl FnMut(String, File) -> Result<()>,
    ) -> Result<Vec<ScanIssue>> {
        let start = if conflicts { CONFLICTS } else { "" };
        self.walk(start, conflicts, usize::MAX, visit)
    }

    /// `limit` bounds the directory entries examined, not only those visited.
    fn walk(
        &self,
        start: &str,
        conflicts: bool,
        mut limit: usize,
        mut visit: impl FnMut(String, File) -> Result<()>,
    ) -> Result<Vec<ScanIssue>> {
        let mut issues = Vec::new();
        let mut pending = vec![start.to_owned()];
        while let Some(path) = pending.pop() {
            let result: Result<()> = (|| {
                let mut directory = Some(self.root.clone());
                for part in path.split('/').filter(|p| !p.is_empty()) {
                    directory = match directory {
                        Some(d) => d.child(part, false)?,
                        None => None,
                    };
                }
                let Some(directory) = directory else {
                    return Ok(());
                };
                for item in fs::Dir::read_from(&*directory.0)? {
                    let item = item?;
                    let raw = item.file_name();
                    let name = raw.to_string_lossy();
                    if name == "."
                        || name == ".."
                        || (!conflicts && matches!(&*name, ".mysync-conflicts" | ".mysync-staging"))
                    {
                        continue;
                    }
                    if limit == 0 {
                        pending.clear();
                        bail!("too many entries to examine");
                    }
                    limit -= 1;
                    let relative = if path.is_empty() {
                        name.to_string()
                    } else {
                        format!("{path}/{name}")
                    };
                    let result: Result<()> = (|| {
                        let name = raw.to_str().context("non-UTF-8 filename")?;
                        if (!conflicts && !valid_path(&relative)) || relative.len() > 8192 {
                            bail!("filename is not supported by the sync protocol");
                        }
                        let stat = match fs::statat(&*directory.0, name, AtFlags::SYMLINK_NOFOLLOW)
                        {
                            Ok(stat) => stat,
                            Err(Errno::NOENT) => return Ok(()),
                            Err(error) => return Err(error.into()),
                        };
                        match FileType::from_raw_mode(stat.st_mode) {
                            FileType::Directory => pending.push(relative.clone()),
                            FileType::RegularFile => {
                                if let Some(file) = directory.entry(name.to_owned()).read()? {
                                    visit(relative.clone(), file)?;
                                }
                            }
                            _ => bail!("symlinks and non-regular files are not synchronized"),
                        }
                        Ok(())
                    })();
                    if let Err(error) = result {
                        issues.push(ScanIssue {
                            path: relative,
                            error: format!("{error:#}"),
                        });
                    }
                }
                Ok(())
            })();
            if let Err(error) = result {
                issues.push(ScanIssue {
                    path,
                    error: format!("{error:#}"),
                });
            }
        }
        Ok(issues)
    }

    fn staging(&self) -> Result<Directory> {
        let directory = self.root.child(".mysync-staging", true)?.unwrap();
        fs::fchmod(&*directory.0, Mode::from_raw_mode(0o700))?;
        Ok(directory)
    }

    pub fn download_file(&self) -> Result<DownloadFile> {
        let entry = self.staging()?.entry(Uuid::new_v4().to_string());
        let fd = fs::openat(
            &*entry.directory.0,
            entry.name.as_str(),
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )?;
        Ok(DownloadFile {
            entry,
            file: File::from(fd),
        })
    }

    pub fn clear_staging(&self) -> Result<()> {
        let directory = self.staging()?;
        for entry in fs::Dir::read_from(&*directory.0)? {
            let entry = entry?;
            let name = entry.file_name();
            let stat = fs::statat(&*directory.0, name, AtFlags::SYMLINK_NOFOLLOW)?;
            if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile {
                fs::unlinkat(&*directory.0, name, AtFlags::empty())?;
            }
        }
        Ok(())
    }

    pub fn conflict_entry(&self, path: &str) -> Result<(LocalEntry, String)> {
        if !valid_path(path) {
            bail!("invalid conflict path: {path}");
        }
        let mut directory = self.root.child(CONFLICTS, true)?.unwrap();
        let (parent, filename) = path.rsplit_once('/').unwrap_or(("", path));
        if !parent.is_empty() {
            for component in parent.split('/') {
                directory = directory.child(component, true)?.unwrap();
            }
        }
        let suffix = format!("{CONFLICT_MARK}{}", Uuid::new_v4().simple());
        // The source filename may already occupy all 255 bytes allowed by Linux.
        let mut length = filename.len().min(255 - suffix.len());
        while !filename.is_char_boundary(length) {
            length -= 1;
        }
        let name = format!("{}{suffix}", &filename[..length]);
        let display = if parent.is_empty() {
            format!("{CONFLICTS}/{name}")
        } else {
            format!("{CONFLICTS}/{parent}/{name}")
        };
        Ok((directory.entry(name), display))
    }

    /// Visit one private store without following links. False means that some
    /// items could not be examined, or that there were too many.
    pub fn visit_conflicts(
        &self,
        store: &str,
        mut visit: impl FnMut(&str, File) -> Result<()>,
    ) -> Result<bool> {
        let start = conflict_store(store);
        let issues = self.walk(&start, true, CONFLICT_SCAN_LIMIT, |path, file| {
            visit(&path[start.len() + 1..], file)
        })?;
        Ok(issues.is_empty())
    }

    pub fn conflicts(
        &self,
        store: &str,
        mut copy_path: impl FnMut(&ConflictOrigin) -> Result<Option<String>>,
    ) -> Result<Conflicts> {
        let mut listed = Vec::new();
        let mut unlisted = false;
        let mut bytes = 0;
        let examined = self.visit_conflicts(store, |path, file| {
            let Some(origin) = ConflictOrigin::parse(path) else {
                unlisted = true;
                return Ok(());
            };
            bytes += path.len();
            if listed.len() >= LIST_LIMIT || bytes > CONFLICT_PATH_BYTES {
                unlisted = true;
                return Ok(());
            }
            let metadata = file.metadata()?;
            listed.push(Conflict {
                id: hash(path),
                version: conflict_version(&file)?,
                truncated: origin.truncated,
                directory: origin.directory.is_some(),
                size: metadata.len(),
                modified_at: std::os::unix::fs::MetadataExt::mtime(&metadata).max(0),
                copy_path: copy_path(&origin)?,
                path: origin.path,
            });
            Ok(())
        })?;
        listed.sort_by(|a, b| (&a.path, &a.id).cmp(&(&b.path, &b.id)));
        Ok(Conflicts {
            conflicts: listed,
            complete: examined && !unlisted,
        })
    }

    /// Only a listed file can be found: the request supplies a digest, which
    /// selects one of the paths enumerated here, and never a path.
    pub fn conflict(&self, store: &str, id: &str) -> Result<Option<ConflictCopy>> {
        let mut found = None;
        self.visit_conflicts(store, |path, _| {
            if found.is_none() && hash(path) == id {
                found = ConflictOrigin::parse(path).map(|origin| (path.to_owned(), origin));
            }
            Ok(())
        })?;
        let Some((path, origin)) = found else {
            return Ok(None);
        };
        let mut directories = vec![self.root.clone()];
        let path = format!("{}/{path}", conflict_store(store));
        let (parent, name) = path.rsplit_once('/').unwrap();
        for component in parent.split('/') {
            let Some(child) = directories.last().unwrap().child(component, false)? else {
                return Ok(None);
            };
            directories.push(child);
        }
        let entry = directories.last().unwrap().entry(name.to_owned());
        let Some(file) = entry.read()? else {
            return Ok(None);
        };
        Ok(Some(ConflictCopy {
            version: conflict_version(&file)?,
            entry,
            file,
            origin,
            parents: directories
                .into_iter()
                .zip(parent.split('/').map(str::to_owned))
                .skip(1)
                .map(|(directory, name)| directory.entry(name))
                .collect(),
        }))
    }
}

fn conflict_store(store: &str) -> String {
    if store.is_empty() {
        CONFLICTS.to_owned()
    } else {
        format!("{CONFLICTS}/{store}")
    }
}

/// Identifies the exact inode and contents that were displayed: the kernel
/// updates ctime on every write, even when a program restores mtime.
fn conflict_version(file: &File) -> Result<String> {
    use std::{os::unix::fs::MetadataExt, time::Duration};
    let mut m = file.metadata()?;
    // Kernels may only advance this clock every 10 ms. Let a recent tick end,
    // or a later write of the same length could keep the same identity.
    let tick = Duration::from_millis(20);
    let changed = Duration::new(m.ctime().max(0) as u64, m.ctime_nsec() as u32);
    let age = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .saturating_sub(changed);
    if age < tick {
        std::thread::sleep(tick - age);
        m = file.metadata()?;
    }
    Ok(hash(format!(
        "{}:{}:{}:{}:{}:{}:{}",
        m.dev(),
        m.ino(),
        m.len(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec()
    )))
}

/// What the name of a private copy still tells about the original file.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ConflictOrigin {
    pub path: String,
    pub truncated: bool,
    /// Length of the displaced directory in `path`, when a whole directory
    /// was set aside and the file is somewhere below it.
    pub directory: Option<usize>,
}

impl ConflictOrigin {
    fn parse(path: &str) -> Option<Self> {
        let mut start = path.len();
        // The file itself first: its parents may legitimately look alike.
        for component in path.rsplit('/') {
            start -= component.len();
            let end = start + component.len();
            if let Some(name) = original_name(component) {
                let directory = (end != path.len()).then_some(start + name.len());
                let path = format!("{}{name}{}", &path[..start], &path[end..]);
                return valid_path(&path).then_some(Self {
                    path,
                    // conflict_entry() may cut up to three more bytes to stay
                    // on a character boundary. Exact names of that length
                    // cannot be told apart, so never trust them.
                    truncated: name.len() + CONFLICT_SUFFIX > 255 - 4,
                    directory,
                });
            }
            start = start.saturating_sub(1);
        }
        None
    }

    /// Names to try, in order, when both versions are kept. A displaced
    /// directory is renamed as a whole, so that its files stay together.
    pub fn copies(&self) -> impl Iterator<Item = String> {
        let (name, rest) = self
            .path
            .split_at(self.directory.unwrap_or(self.path.len()));
        (1..=MAX_COPIES).filter_map(move |number| {
            let path = numbered_path(name, number, self.directory.is_some())? + rest;
            valid_path(&path).then_some(path)
        })
    }
}

fn original_name(component: &str) -> Option<&str> {
    let split = component.len().checked_sub(CONFLICT_SUFFIX)?;
    let id = component.get(split..)?.strip_prefix(CONFLICT_MARK)?;
    (split > 0
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then(|| &component[..split])
}

pub(crate) struct ConflictCopy {
    pub entry: LocalEntry,
    pub file: File,
    pub version: String,
    pub origin: ConflictOrigin,
    parents: Vec<LocalEntry>,
}

impl ConflictCopy {
    /// Decided from the content only, never from the name.
    pub fn text(&self) -> Result<Option<String>> {
        use std::io::Read;
        let mut bytes = Vec::new();
        (&self.file)
            .take(TEXT_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > TEXT_BYTES || bytes.contains(&0) {
            return Ok(None);
        }
        Ok(String::from_utf8(bytes).ok())
    }

    /// Tidy up directories emptied by a resolution, never their contents.
    /// Callers exclude concurrent conflict_entry() calls on the same store.
    pub fn remove_empty_parents(&self) {
        for parent in self.parents.iter().rev() {
            if !parent.remove_empty_directory().unwrap_or(false) {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn change_watch_follows_the_open_inode_after_a_path_is_replaced() -> Result<()> {
        use std::os::unix::fs::{FileExt, symlink};
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("file");
        let outside = temp.path().join("other");
        std::fs::write(&path, b"original")?;
        std::fs::write(&outside, b"other")?;
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)?;
        std::fs::rename(&path, temp.path().join("captured"))?;
        symlink(&outside, &path)?;
        let changes = ChangeWatcher::default();
        let watch = changes.watch(&file)?;
        std::fs::write(&outside, b"unrelated edit")?;
        assert!(watch.unchanged());
        file.write_all_at(b"late edit", 0)?;
        assert!(!watch.unchanged());
        drop(watch);
        // Reusing the instance must ignore the previous watch's removal event.
        let next = changes.watch(&file)?;
        assert!(next.unchanged());
        Ok(())
    }

    #[test]
    fn conflict_names_reveal_origins_directories_and_possible_truncation() {
        let id = "0123456789abcdef".repeat(2);
        let parse = |path: String| ConflictOrigin::parse(&path);
        let origin = parse(format!("a/notes.txt.conflict-{id}")).unwrap();
        assert_eq!(
            (origin.path.as_str(), origin.directory),
            ("a/notes.txt", None)
        );
        assert!(!origin.truncated);
        assert_eq!(origin.copies().next().unwrap(), "a/notes (1).txt");
        let origin = parse(format!("a/dir.v1.conflict-{id}/b/c.txt")).unwrap();
        assert_eq!(origin.path, "a/dir.v1/b/c.txt");
        assert_eq!(origin.directory, Some("a/dir.v1".len()));
        assert_eq!(origin.copies().next().unwrap(), "a/dir.v1 (1)/b/c.txt");
        // A synchronized name which itself looks like a private copy.
        let origin = parse(format!("d.conflict-{id}/x.conflict-{id}.conflict-{id}")).unwrap();
        assert_eq!(
            (origin.path, origin.directory),
            (format!("d.conflict-{id}/x.conflict-{id}"), None)
        );
        for path in [
            "plain.txt".into(),
            format!(".conflict-{id}"),
            format!("a.conflict-{}", id.to_uppercase()),
            format!("a.conflict-{id}0"),
            format!("a\\b.conflict-{id}"),
            format!("é{}", "x".repeat(41)),
        ] {
            assert_eq!(parse(path.clone()), None, "{path}");
        }
    }

    #[test]
    fn conflict_store_is_confined_bounded_and_selected_by_digest() -> Result<()> {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir()?;
        let outside = tempfile::tempdir()?;
        let id = "a".repeat(32);
        std::fs::write(outside.path().join(format!("x.conflict-{id}")), b"secret")?;
        let mirror = Mirror::open(temp.path())?;
        let none = |_: &ConflictOrigin| Ok(None);
        assert!(
            mirror.conflicts("", none)?.complete,
            "an absent store is empty"
        );
        for length in [205, 212, 213, 255] {
            let (entry, _) = mirror.conflict_entry(&format!("web/{}", "x".repeat(length)))?;
            let file = mirror.download_file()?;
            file.entry.move_to(&entry)?;
        }
        let (long, _) = mirror.conflict_entry(&format!("web/{}", "é".repeat(127)))?;
        mirror.download_file()?.entry.move_to(&long)?;
        let list = mirror.conflicts("web", none)?;
        assert!(list.complete);
        let mut truncated: Vec<_> = list
            .conflicts
            .iter()
            .map(|item| (item.path.len(), item.truncated))
            .collect();
        truncated.sort();
        assert_eq!(
            truncated,
            [
                (205, false),
                (212, true),
                (212, true),
                (213, true),
                (213, true)
            ]
        );
        // A digest from another store, or from outside, never selects a file.
        assert!(mirror.conflict("", &list.conflicts[0].id)?.is_none());
        assert!(mirror.conflict("web", &hash("../escape"))?.is_none());
        let copy = mirror.conflict("web", &list.conflicts[0].id)?.unwrap();
        assert_eq!(copy.version, list.conflicts[0].version);
        // Neither a linked file nor a linked directory is listed or opened.
        let store = temp.path().join(".mysync-conflicts");
        symlink(outside.path(), store.join("linked"))?;
        let name = format!("x.conflict-{id}");
        symlink(outside.path().join(&name), store.join(&name))?;
        let list = mirror.conflicts("", none)?;
        assert!(!list.complete);
        assert_eq!(list.conflicts.len(), 5);
        assert!(mirror.conflict("", &hash(&name))?.is_none());
        assert!(
            mirror
                .conflict("", &hash(format!("linked/{name}")))?
                .is_none()
        );
        // The listing itself is bounded.
        for index in 0..LIST_LIMIT {
            std::fs::write(store.join(format!("f{index}.conflict-{id}")), b"")?;
        }
        let list = mirror.conflicts("", none)?;
        assert!(!list.complete);
        assert_eq!(list.conflicts.len(), LIST_LIMIT);
        Ok(())
    }

    #[test]
    fn scan_reports_one_bad_entry_and_keeps_scanning() -> Result<()> {
        let temp = tempfile::tempdir()?;
        std::fs::write(temp.path().join("valid.txt"), b"valid")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink("missing-target", temp.path().join("bad-link"))?;

        let mirror = Mirror::open(temp.path())?;
        let mut files = Vec::new();
        let issues = mirror.visit_files(false, |path, _| {
            files.push(path);
            Ok(())
        })?;
        assert_eq!(files, vec!["valid.txt"]);
        #[cfg(unix)]
        assert!(issues.iter().any(|issue| issue.path == "bad-link"));
        #[cfg(not(unix))]
        assert!(issues.is_empty());
        Ok(())
    }
}
