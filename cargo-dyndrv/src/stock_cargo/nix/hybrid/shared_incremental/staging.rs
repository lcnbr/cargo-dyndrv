//! Per-invocation copy-on-write staging of rustc's incremental sessions.
//!
//! rustc hard-links the previous finalized session into its new `-working`
//! session, and LLVM then rewrites recompiled `.pre-lto.bc` files (and
//! `thin-lto-past-keys.bin`) in place through those links. Pointing two
//! compilers at one shared `incremental/` directory therefore lets one build
//! rewrite, or inject bitcode into, the baseline the other is reading.
//!
//! Instead, every native compile gets a private directory
//! `<root>/.staging/<pid>-<unique>` on the same file system as the shared
//! baseline:
//!
//! 1. under `LOCK_SH` on `v2/<partition>/.crate-locks/<crate>.lock`, the newest
//!    valid finalized session of every `<crate>-<base36>` unit is cloned into
//!    the staging directory with `FICLONE` (a byte copy where the file system
//!    cannot share extents, never a hard link), keeping file times, beside an
//!    empty session lock file that rustc requires before it reuses a session;
//! 2. rustc runs against the staging directory, so in-place writes only ever
//!    reach private inodes, and inherits the `LOCK_EX` on `staging.lock` that
//!    keeps reapers away until it exits;
//! 3. after a successful compile, the new finalized session is published with
//!    one `rename` under `LOCK_EX`, every superseded session is moved into the
//!    staging directory in the same critical section, and the staging
//!    directory is deleted afterwards.
//!
//! Every path below the validated root is opened one component at a time with
//! `O_NOFOLLOW`, and every directory and file must be owned by this user.
//! Nothing here ever fails the build: any error keeps or restores a valid
//! state and is traced.
use super::super::trace;
use super::{DIRECTORY, c_name, directory_at, euid, open_at, owned_directory};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, FileTimes, TryLockError};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Per-invocation staging directories beneath the shared root.
pub(super) const STAGING: &str = ".staging";
/// Per-crate locks beneath each partition.
const CRATE_LOCKS: &str = ".crate-locks";
/// Held with `LOCK_EX` by the process that owns a staging directory.
const STAGING_LOCK: &str = "staging.lock";
/// The staging lock's name until it is locked: a reaper never sees an
/// unlocked `staging.lock` of a live process.
const STAGING_LOCK_NEW: &str = "staging.lock.new";
/// Sessions replaced by a publication wait here, inside the publishing
/// process's own staging directory, until that directory is deleted.
const SUPERSEDED: &str = ".superseded";
/// Every finalized session rustc can reuse contains these files.
const MARKERS: [&str; 3] = ["dep-graph.bin", "query-cache.bin", "work-products.bin"];
/// Seeding and publishing wait at most this long for a crate lock; after that
/// the compile runs without a baseline or keeps its session private.
const LOCK_TIMEOUT: Duration = Duration::from_secs(120);
/// A staging directory without `staging.lock` was interrupted while it was
/// created (before the lock was renamed into place) or while it was deleted
/// (the lock goes last). Creation takes a few system calls, so one untouched
/// for this long is abandoned.
const ABANDONED: Duration = Duration::from_secs(300);
/// Staged trees are `<unit>/<session>/<file>`; anything deeper is not ours.
const MAX_DEPTH: usize = 16;
/// Crate lock names stay well below `NAME_MAX`.
const MAX_CRATE_NAME: usize = 128;
/// `S_IFREG`, whose `mode_t` is narrower than `u32` on some targets.
#[allow(clippy::unnecessary_cast)]
const REGULAR: u32 = libc::S_IFREG as u32;

fn other(message: &str) -> io::Error {
    io::Error::other(message.to_owned())
}

/// A crate name that can name a lock file and prefix a unit directory: a plain
/// ASCII Rust identifier. `Cargo` is refused because `Cargo.lock` is a source
/// marker that would stop `cargo-cache-prune` from ever pruning the root.
pub(super) fn valid_crate_name(name: &[u8]) -> bool {
    !name.is_empty()
        && name.len() <= MAX_CRATE_NAME
        && name.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_')
        && name != b"Cargo"
}

fn base36(part: &[u8]) -> bool {
    !part.is_empty()
        && part.len() <= 32
        && part
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// rustc names a crate's directory `<crate>-<base36 stable crate id>`. The
/// separator and the lowercase base-36 suffix keep `linnet` from matching
/// `linnet_py-<id>`.
pub(super) fn unit_matches(name: &OsStr, crate_name: &str) -> bool {
    name.as_bytes()
        .strip_prefix(crate_name.as_bytes())
        .and_then(|rest| rest.strip_prefix(b"-"))
        .is_some_and(base36)
}

/// rustc names sessions `s-<timestamp>-<random>-<svh>` once finalized and
/// `s-<timestamp>-<random>-working` while compiling, all in base 36. Returns
/// the timestamp of a finalized session name.
pub(super) fn finalized(name: &OsStr) -> Option<u128> {
    let parts: Vec<&[u8]> = name.as_bytes().split(|b| *b == b'-').collect();
    let [prefix, timestamp, random, svh] = parts.as_slice() else {
        return None;
    };
    if *prefix != b"s"
        || !base36(timestamp)
        || !base36(random)
        || !base36(svh)
        || *svh == b"working"
    {
        return None;
    }
    u128::from_str_radix(std::str::from_utf8(timestamp).ok()?, 36).ok()
}

/// `s-<timestamp>-<random>.lock`: rustc only reuses a session whose lock file
/// it can open (without creating it) and lock.
pub(super) fn lock_name(session: &OsStr) -> Option<OsString> {
    finalized(session)?;
    let bytes = session.as_bytes();
    let stem = &bytes[..bytes.iter().rposition(|b| *b == b'-')?];
    Some(OsStr::from_bytes(&[stem, b".lock"].concat()).to_owned())
}

/// The `s-<timestamp>-<random>` stem of a session lock file name.
fn lock_stem(name: &OsStr) -> Option<&[u8]> {
    let stem = name.as_bytes().strip_suffix(b".lock")?;
    let parts: Vec<&[u8]> = stem.split(|b| *b == b'-').collect();
    matches!(parts.as_slice(), [prefix, timestamp, random]
        if *prefix == b"s" && base36(timestamp) && base36(random))
    .then_some(stem)
}

/// File type, owner, link count and identity of a name, never following it.
struct Status {
    kind: u32,
    uid: u32,
    nlink: u64,
    dev: u64,
    ino: u64,
}

// `st_mode`, `st_nlink`, `st_dev` and `st_ino` differ in width across targets.
#[allow(clippy::unnecessary_cast)]
fn stat_at(directory: &File, name: &OsStr) -> io::Result<Status> {
    let name = c_name(name)?;
    let mut info = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: the name is NUL terminated, the descriptor is open, and fstatat
    // writes a stat structure into the provided buffer.
    if unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            info.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstatat succeeded and initialized the structure.
    let info = unsafe { info.assume_init() };
    Ok(Status {
        kind: (info.st_mode & libc::S_IFMT) as u32,
        uid: info.st_uid as u32,
        nlink: info.st_nlink as u64,
        dev: info.st_dev as u64,
        ino: info.st_ino as u64,
    })
}

fn exists_at(directory: &File, name: &OsStr) -> io::Result<bool> {
    match stat_at(directory, name) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Opens an owned regular file without following a symlink and without ever
/// opening a special file: `fstatat(AT_SYMLINK_NOFOLLOW)` before the
/// `O_NOFOLLOW` open, `fstat` after it, and both must name the same inode.
fn regular_at(directory: &File, name: &OsStr, flags: libc::c_int) -> io::Result<File> {
    let before = stat_at(directory, name)?;
    if before.kind != REGULAR || before.uid != euid() {
        return Err(other(
            "staged incremental entry must be an owned regular file",
        ));
    }
    let file = open_at(
        directory,
        name,
        flags | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
    )?;
    let after = file.metadata()?;
    if !after.file_type().is_file()
        || after.uid() != euid()
        || (after.dev(), after.ino()) != (before.dev, before.ino)
    {
        return Err(other("staged incremental entry changed while opening it"));
    }
    Ok(file)
}

/// `mkdirat(0700)` of a directory that must not exist yet, then the usual
/// `O_NOFOLLOW` open and ownership check.
fn fresh_directory(parent: &File, name: &OsStr) -> io::Result<File> {
    let c = c_name(name)?;
    // SAFETY: the name is NUL terminated and the parent descriptor is open.
    if unsafe { libc::mkdirat(parent.as_raw_fd(), c.as_ptr(), 0o700) } < 0 {
        return Err(io::Error::last_os_error());
    }
    owned_directory(open_at(parent, name, DIRECTORY)?)
}

fn rename_at(from: &File, old: &OsStr, to: &File, new: &OsStr) -> io::Result<()> {
    let (old, new) = (c_name(old)?, c_name(new)?);
    // SAFETY: both names are NUL terminated and both descriptors are open.
    if unsafe { libc::renameat(from.as_raw_fd(), old.as_ptr(), to.as_raw_fd(), new.as_ptr()) } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn unlink_at(directory: &File, name: &OsStr, flags: libc::c_int) -> io::Result<()> {
    let name = c_name(name)?;
    // SAFETY: the name is NUL terminated and the descriptor is open.
    if unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), flags) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Names in an open directory. `/proc/self/fd/<fd>` resolves to the opened
/// inode itself, so renaming or replacing any path component with a symlink
/// cannot redirect the listing. Shared incremental state already depends on
/// `/proc` for its lock binding.
fn entries(directory: &File) -> io::Result<Vec<OsString>> {
    fs::read_dir(format!("/proc/self/fd/{}", directory.as_raw_fd()))?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect()
}

/// Removes `name` beneath `parent` without following symlinks: files and
/// symlinks are unlinked, directories are emptied through `O_NOFOLLOW`
/// descriptors first. A name that is already gone counts as removed.
fn remove_tree_at(parent: &File, name: &OsStr) -> io::Result<()> {
    remove_tree(parent, name, 0, None)
}

/// Removes the staging directory `name` like [`remove_tree_at`], but unlinks
/// `staging.lock` only after every other entry, right before the directory
/// itself: a cleanup interrupted halfway leaves the lock behind, so the next
/// reaper can still tell that the owner is gone and finish the job.
fn remove_staging(parent: &File, name: &OsStr) -> io::Result<()> {
    remove_tree(parent, name, 0, Some(OsStr::new(STAGING_LOCK)))
}

/// `last`, if given, names an entry of `name` itself that is removed after
/// all others.
fn remove_tree(parent: &File, name: &OsStr, depth: usize, last: Option<&OsStr>) -> io::Result<()> {
    let gone = |error: io::Error| {
        if error.kind() == io::ErrorKind::NotFound {
            Ok(())
        } else {
            Err(error)
        }
    };
    match unlink_at(parent, name, 0) {
        Ok(()) => return Ok(()),
        // Linux reports EISDIR for a directory; POSIX allows EPERM.
        Err(error) if matches!(error.raw_os_error(), Some(libc::EISDIR | libc::EPERM)) => {}
        Err(error) => return gone(error),
    }
    if depth >= MAX_DEPTH {
        return Err(other("staged incremental tree is too deep"));
    }
    let directory = match open_at(parent, name, DIRECTORY) {
        Ok(directory) => directory,
        Err(error) => return gone(error),
    };
    for entry in entries(&directory)? {
        if Some(entry.as_os_str()) != last {
            remove_tree(&directory, &entry, depth + 1, None)?;
        }
    }
    if let Some(last) = last {
        remove_tree(&directory, last, depth + 1, None)?;
    }
    drop(directory);
    unlink_at(parent, name, libc::AT_REMOVEDIR).or_else(gone)
}

/// How a file's contents reached its clone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Cloned {
    /// `FICLONE`: the clone shares extents until either side is written.
    Reflink,
    /// A byte copy between the two descriptors.
    Copy,
}

/// Errors with which `FICLONE` reports that these files cannot share extents
/// (tmpfs, other file systems, other mounts), rather than an I/O failure.
fn reflink_unsupported(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EOPNOTSUPP | libc::EXDEV | libc::EINVAL | libc::ENOSYS | libc::ENOTTY)
    )
}

/// Fills the empty `destination` from `source`: `FICLONE` where `reflink`
/// allows it and the file system supports it, a byte copy otherwise. Never a
/// hard link, which would let an in-place write reach the source.
pub(super) fn clone_contents(
    source: &File,
    destination: &File,
    reflink: bool,
) -> io::Result<Cloned> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if reflink {
        // SAFETY: FICLONE takes the source descriptor as its argument; both
        // descriptors stay open for the duration of the call.
        if unsafe { libc::ioctl(destination.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) } == 0 {
            return Ok(Cloned::Reflink);
        }
        let error = io::Error::last_os_error();
        if !reflink_unsupported(&error) {
            return Err(error);
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let _ = reflink;
    let (mut from, mut to) = (source, destination);
    io::copy(&mut from, &mut to)?;
    Ok(Cloned::Copy)
}

/// Creates `name` beneath `directory` (`O_EXCL`, `0600`) as a clone of
/// `source` with the same access and modification times, so rustc's reused
/// work products keep their original timestamps.
fn clone_file(source: &File, directory: &File, name: &OsStr, reflink: bool) -> io::Result<Cloned> {
    let info = source.metadata()?;
    let target = open_at(
        directory,
        name,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
    )?;
    let cloned = clone_contents(source, &target, reflink)?;
    target.set_times(
        FileTimes::new()
            .set_accessed(info.accessed()?)
            .set_modified(info.modified()?),
    )?;
    Ok(cloned)
}

/// `v2/<partition>/.crate-locks/<crate>.lock`: seeding holds it shared, and a
/// publication holds it exclusively for its rename and cleanup only. rustc
/// never runs while it is held.
pub(super) struct CrateLock(File);

/// Releases the crate lock when dropped.
struct Held<'a>(&'a File);

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

impl CrateLock {
    pub(super) fn open(partition: &File, crate_name: &str) -> io::Result<Self> {
        if !valid_crate_name(crate_name.as_bytes()) {
            return Err(other("unsupported crate name"));
        }
        let locks = directory_at(partition, OsStr::new(CRATE_LOCKS))?;
        let file = open_at(
            &locks,
            OsStr::new(&format!("{crate_name}.lock")),
            libc::O_RDONLY | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )?;
        let info = file.metadata()?;
        if !info.file_type().is_file()
            || info.uid() != euid()
            || info.nlink() != 1
            || info.mode() & 0o077 != 0
        {
            return Err(other(
                "crate lock must be a private owned regular file with one link",
            ));
        }
        Ok(Self(file))
    }

    fn acquire(&self, exclusive: bool) -> io::Result<Held<'_>> {
        let deadline = Instant::now() + LOCK_TIMEOUT;
        let mut pause = Duration::from_millis(1);
        loop {
            let attempt = if exclusive {
                self.0.try_lock()
            } else {
                self.0.try_lock_shared()
            };
            match attempt {
                Ok(()) => return Ok(Held(&self.0)),
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(pause);
                    pause = (pause * 2).min(Duration::from_millis(50));
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out waiting for the crate lock",
                    ));
                }
                Err(TryLockError::Error(error)) => return Err(error),
            }
        }
    }
}

/// A private staging directory, deleted when dropped.
pub(super) struct Staging {
    parent: File,
    name: OsString,
    path: PathBuf,
    directory: File,
    /// `LOCK_EX` on `staging.lock` while this process lives.
    lock: Option<File>,
}

impl Staging {
    /// Creates `<root>/.staging/<pid>-<unique>` beneath the validated root,
    /// after reaping staging directories of processes that died.
    pub(super) fn create(root: &File, root_path: &Path) -> io::Result<Self> {
        let parent = directory_at(root, OsStr::new(STAGING))?;
        reap(&parent);
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |time| time.as_nanos());
        let name = OsString::from(format!("{}-{unique:x}", std::process::id()));
        let directory = fresh_directory(&parent, &name)?;
        let mut staging = Self {
            path: root_path.join(STAGING).join(&name),
            parent,
            name,
            directory,
            lock: None,
        };
        let lock = open_at(
            &staging.directory,
            OsStr::new(STAGING_LOCK_NEW),
            libc::O_RDONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )?;
        lock.try_lock().map_err(|error| match error {
            TryLockError::Error(error) => error,
            TryLockError::WouldBlock => other("fresh staging lock is already locked"),
        })?;
        rename_at(
            &staging.directory,
            OsStr::new(STAGING_LOCK_NEW),
            &staging.directory,
            OsStr::new(STAGING_LOCK),
        )?;
        staging.lock = Some(lock);
        Ok(staging)
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }

    /// The descriptor that holds `LOCK_EX` on `staging.lock`.
    fn lock_fd(&self) -> Option<RawFd> {
        self.lock.as_ref().map(AsRawFd::as_raw_fd)
    }

    /// Makes the process `command` starts inherit this directory's staging
    /// lock. The compiler then holds `LOCK_EX` on `staging.lock` until it
    /// exits itself, so no reaper deletes its working directory while it
    /// still runs, even after the wrapper was killed with `SIGKILL`. The
    /// descriptor stays open in this process (and owned by `self`) through
    /// the spawn.
    pub(super) fn inherit_lock(&self, command: &mut Command) {
        let Some(fd) = self.lock_fd() else {
            return;
        };
        // SAFETY: the descriptor stays open in the parent through spawn, and
        // the callback only calls fcntl, which is async-signal-safe, after
        // fork.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if let Err(error) = remove_staging(&self.parent, &self.name) {
            trace(&format!(
                "shared incremental staging cleanup failed: {error}"
            ));
        }
    }
}

/// Deletes staging directories whose owner exited without its `Drop` guard
/// (a signal, or `SIGKILL`). The owner, and the compiler it starts, hold
/// `LOCK_EX` on `staging.lock` from before that name exists until they exit,
/// so a lock this process can take belongs to a dead owner. A directory
/// without the lock file was interrupted while being created or deleted; it
/// goes once it has been left alone for [`ABANDONED`].
fn reap(parent: &File) {
    let Ok(names) = entries(parent) else {
        return;
    };
    for name in names {
        let Ok(directory) = open_at(parent, &name, DIRECTORY).and_then(owned_directory) else {
            continue;
        };
        // Held until the directory is gone.
        let _lock = match regular_at(&directory, OsStr::new(STAGING_LOCK), libc::O_RDONLY) {
            Ok(lock) if lock.try_lock().is_ok() => Some(lock),
            Ok(_) => continue,
            Err(error) if error.kind() == io::ErrorKind::NotFound && abandoned(&directory) => None,
            Err(_) => continue,
        };
        drop(directory);
        if let Err(error) = remove_staging(parent, &name) {
            trace(&format!("shared incremental staging reap failed: {error}"));
        }
    }
}

/// Whether `directory` was last modified at least [`ABANDONED`] ago. Every
/// step of creating or deleting a staging directory changes its entries, and
/// with them its modification time.
fn abandoned(directory: &File) -> bool {
    directory
        .metadata()
        .and_then(|info| info.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age >= ABANDONED)
}

/// A baseline session cloned into the staging directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Seeded {
    pub(super) unit: OsString,
    pub(super) session: OsString,
}

#[derive(Debug, Default)]
pub(super) struct Seeding {
    /// Sessions cloned completely, beside their session lock file.
    pub(super) seeded: Vec<Seeded>,
    /// Every session a clone was started for, recorded before cloning: none
    /// of them is ever published, even if a partial clone cannot be removed.
    pub(super) attempted: Vec<Seeded>,
    pub(super) reflinked: usize,
    pub(super) copied: usize,
}

/// Clones the newest valid finalized session of every unit of `crate_name`
/// from `shared` into `staging`, holding the crate lock shared only while
/// cloning. A unit that cannot be seeded safely is skipped.
pub(super) fn seed(
    staging: &Staging,
    shared: &File,
    lock: &CrateLock,
    crate_name: &str,
) -> io::Result<Seeding> {
    let _held = lock.acquire(false)?;
    let mut seeding = Seeding::default();
    for unit in entries(shared)? {
        if !unit_matches(&unit, crate_name) {
            continue;
        }
        if let Err(error) = seed_unit(staging, shared, &unit, &mut seeding) {
            trace(&format!(
                "shared incremental seeding skipped {}: {error}",
                unit.to_string_lossy()
            ));
        }
    }
    Ok(seeding)
}

fn seed_unit(
    staging: &Staging,
    shared: &File,
    unit: &OsStr,
    seeding: &mut Seeding,
) -> io::Result<()> {
    let source = owned_directory(open_at(shared, unit, DIRECTORY)?)?;
    let mut sessions: Vec<(u128, OsString)> = entries(&source)?
        .into_iter()
        .filter_map(|name| Some((finalized(&name)?, name)))
        .collect();
    if sessions.is_empty() {
        return Ok(());
    }
    sessions.sort_unstable_by(|a, b| b.cmp(a));
    let target = directory_at(&staging.directory, unit)?;
    for (_, session) in sessions {
        let lock = lock_name(&session).ok_or_else(|| other("malformed session name"))?;
        seeding.attempted.push(Seeded {
            unit: unit.to_owned(),
            session: session.clone(),
        });
        let cloned = clone_session(&source, &session, &target).and_then(|counts| {
            open_at(
                &target,
                &lock,
                libc::O_RDONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )?;
            Ok(counts)
        });
        match cloned {
            Ok((reflinked, copied)) => {
                seeding.seeded.push(Seeded {
                    unit: unit.to_owned(),
                    session,
                });
                seeding.reflinked += reflinked;
                seeding.copied += copied;
                return Ok(());
            }
            Err(error) => {
                trace(&format!(
                    "shared incremental session skipped {}: {error}",
                    session.to_string_lossy()
                ));
                remove_tree_at(&target, &session)?;
            }
        }
    }
    Ok(())
}

/// The names of a complete session: owned regular files only, including all
/// of rustc's markers.
fn session_files(session: &File) -> io::Result<Vec<OsString>> {
    let names = entries(session)?;
    if !MARKERS
        .iter()
        .all(|marker| names.iter().any(|name| name == marker))
    {
        return Err(other("incomplete incremental session"));
    }
    for name in &names {
        let info = stat_at(session, name)?;
        if info.kind != REGULAR || info.uid != euid() {
            return Err(other(
                "incremental session entries must be owned regular files",
            ));
        }
    }
    Ok(names)
}

/// Clones one finalized session; the caller removes a partial clone.
fn clone_session(source: &File, session: &OsStr, target: &File) -> io::Result<(usize, usize)> {
    let source = owned_directory(open_at(source, session, DIRECTORY)?)?;
    let names = session_files(&source)?;
    let target = fresh_directory(target, session)?;
    let (mut reflinked, mut copied) = (0, 0);
    for name in names {
        let file = regular_at(&source, &name, libc::O_RDONLY)?;
        match clone_file(&file, &target, &name, true)? {
            Cloned::Reflink => reflinked += 1,
            Cloned::Copy => copied += 1,
        }
    }
    Ok((reflinked, copied))
}

/// Gives `name` its own inode if it has other links (to the seeded session,
/// or to Cargo's output directory), so a later in-place write through those
/// links can never reach the published session.
fn unshare(directory: &File, name: &OsStr) -> io::Result<()> {
    let info = stat_at(directory, name)?;
    if info.kind != REGULAR || info.uid != euid() {
        return Err(other(
            "incremental session entries must be owned regular files",
        ));
    }
    if info.nlink == 1 {
        return Ok(());
    }
    let source = regular_at(directory, name, libc::O_RDONLY)?;
    let temporary =
        OsStr::from_bytes(&[b".".as_slice(), name.as_bytes(), b".unshare"].concat()).to_owned();
    let result = clone_file(&source, directory, &temporary, true)
        .and_then(|_| rename_at(directory, &temporary, directory, name));
    if let Err(error) = result {
        let _ = unlink_at(directory, &temporary, 0);
        return Err(error);
    }
    if stat_at(directory, name)?.nlink != 1 {
        return Err(other("published incremental file still has other links"));
    }
    Ok(())
}

/// Publishes the newest finalized session rustc created in each staged unit
/// of `crate_name`, replacing every older finalized session of that unit in
/// `shared`. Sessions in `attempted` (everything seeding started to clone)
/// came from the baseline and are never published. Returns the number of
/// published sessions.
pub(super) fn publish(
    staging: &Staging,
    shared: &File,
    lock: &CrateLock,
    crate_name: &str,
    attempted: &[Seeded],
) -> io::Result<usize> {
    let mut published = 0;
    for unit in entries(&staging.directory)? {
        if !unit_matches(&unit, crate_name) {
            continue;
        }
        let staged = owned_directory(open_at(&staging.directory, &unit, DIRECTORY)?)?;
        let baseline: Vec<&OsString> = attempted
            .iter()
            .filter(|seeded| seeded.unit == unit)
            .map(|seeded| &seeded.session)
            .collect();
        let Some((_, session)) = entries(&staged)?
            .into_iter()
            .filter(|name| !baseline.contains(&name))
            .filter_map(|name| Some((finalized(&name)?, name)))
            .max()
        else {
            continue;
        };
        // rustc hard-links the seeded session into its new one: removing the
        // seeded copy first leaves unchanged files with a single link.
        for old in baseline {
            remove_tree_at(&staged, old)?;
        }
        let directory = owned_directory(open_at(&staged, &session, DIRECTORY)?)?;
        for name in session_files(&directory)? {
            unshare(&directory, &name)?;
        }
        drop(directory);
        let destination = directory_at(shared, &unit)?;
        let _held = lock.acquire(true)?;
        if exists_at(&destination, &session)? {
            trace(&format!(
                "shared incremental session already published: {}",
                session.to_string_lossy()
            ));
            continue;
        }
        rename_at(&staged, &session, &destination, &session)?;
        published += 1;
        if let Err(error) = supersede(staging, &unit, &destination, &session) {
            // The new session is already published; leftovers only cost space
            // until the next publication or the pruner.
            trace(&format!("shared incremental cleanup failed: {error}"));
        }
    }
    Ok(published)
}

/// Keeps only `keep` among the finalized sessions in `destination`, and drops
/// lock files whose session is gone. Superseded sessions are renamed into the
/// staging directory, which is deleted after the crate lock is released;
/// `-working` directories and their locks are left alone.
fn supersede(staging: &Staging, unit: &OsStr, destination: &File, keep: &OsStr) -> io::Result<()> {
    let mut trash = None;
    let mut failure = None;
    for name in entries(destination)? {
        if name == keep {
            continue;
        }
        let mut remove = || -> io::Result<()> {
            if finalized(&name).is_some() {
                let trash = match &mut trash {
                    Some(trash) => trash,
                    None => trash.insert(directory_at(
                        &directory_at(&staging.directory, OsStr::new(SUPERSEDED))?,
                        unit,
                    )?),
                };
                if rename_at(destination, &name, trash, &name).is_err() {
                    remove_tree_at(destination, &name)?;
                }
            } else if let Some(stem) = lock_stem(&name) {
                let working = OsStr::from_bytes(&[stem, b"-working"].concat()).to_owned();
                if !exists_at(destination, &working)? {
                    unlink_at(destination, &name, 0)?;
                }
            }
            Ok(())
        };
        if let Err(error) = remove() {
            failure.get_or_insert(error);
        }
    }
    failure.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::super::Prepared;
    use super::super::tests::{Temp, Wrapper, os};
    use super::*;
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::unix::fs::{PermissionsExt, symlink};

    const UNIT: &str = "demo-0zqsyl0i63y60";
    const OLD: &str = "s-hpjbaadz2q-1fv37wv-es15izbsed3by4u3kwv5xr8j6";
    const NEW_A: &str = "s-hpjbac5qew-12xxx8j-00l3hawlh4wkz48yj5qoqjbj7";
    const NEW_B: &str = "s-hpjbad0000-0t83kor-5zk2ehqz8xlt7bhv90ghwezfe";

    fn baseline_time() -> SystemTime {
        UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789)
    }

    fn stem(session: &str) -> &str {
        &session[..session.rfind('-').unwrap()]
    }

    #[derive(Debug, PartialEq)]
    struct Snapshot {
        dev: u64,
        ino: u64,
        bytes: Vec<u8>,
        modified: SystemTime,
    }

    fn snapshot(path: &Path) -> Snapshot {
        let info = fs::symlink_metadata(path).unwrap();
        Snapshot {
            dev: info.dev(),
            ino: info.ino(),
            bytes: fs::read(path).unwrap(),
            modified: info.modified().unwrap(),
        }
    }

    fn names(directory: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    struct Fixture {
        wrapper: Wrapper,
    }

    impl Fixture {
        fn new(label: &str) -> Self {
            Self {
                wrapper: Wrapper::new(label),
            }
        }

        fn temp(&self) -> &Path {
            &self.wrapper.temp.0
        }

        fn root(&self) -> &Path {
            &self.wrapper.root
        }

        /// `<root>/v2/p/debug/incremental`, where Cargo's `debug/incremental`
        /// lands for partition `p`.
        fn incremental(&self) -> PathBuf {
            self.root().join("v2/p/debug/incremental")
        }

        fn args(&self, crate_name: &str) -> Vec<OsString> {
            os(&[
                "--crate-name",
                crate_name,
                &format!(
                    "-Cincremental={}/debug/incremental",
                    self.wrapper.build.display()
                ),
                "--out-dir",
                &format!("{}/debug/deps", self.wrapper.build.display()),
            ])
        }

        fn try_prepare(&self, crate_name: &str) -> color_eyre::eyre::Result<Option<Prepared>> {
            self.wrapper
                .shared("p")
                .prepare(&self.args(crate_name), &[])
        }

        fn prepare(&self, crate_name: &str) -> Prepared {
            let prepared = self.try_prepare(crate_name).unwrap().unwrap();
            let staging = prepared.staging.path().to_owned();
            assert_eq!(
                prepared.args()[2],
                OsString::from(format!("-Cincremental={}", staging.display()))
            );
            prepared
        }

        /// A finalized session in the shared baseline, with rustc's markers
        /// and `files`, all with `baseline_time()` as modification time.
        fn baseline(&self, unit: &str, session: &str, files: &[(&str, &[u8])]) -> PathBuf {
            let directory = self.incremental().join(unit).join(session);
            fs::create_dir_all(&directory).unwrap();
            for marker in MARKERS {
                fs::write(directory.join(marker), format!("baseline {marker}")).unwrap();
            }
            for (name, bytes) in files {
                fs::write(directory.join(name), bytes).unwrap();
            }
            for entry in fs::read_dir(&directory).unwrap() {
                File::options()
                    .write(true)
                    .open(entry.unwrap().path())
                    .unwrap()
                    .set_modified(baseline_time())
                    .unwrap();
            }
            directory
        }

        fn unit(&self, unit: &str) -> PathBuf {
            self.incremental().join(unit)
        }

        /// No staging directory is left behind (refusals before the first
        /// staging directory never create `.staging` at all).
        fn staging_is_empty(&self) -> bool {
            let parent = self.root().join(STAGING);
            !parent.exists() || names(&parent).is_empty()
        }
    }

    /// What rustc does in its incremental directory, as observed with rustc
    /// 1.97: hard-link the seeded session into a new `-working` session,
    /// rewrite the recompiled `cgu.pre-lto.bc` in place through that link,
    /// write a new dependency graph, then finalize by renaming.
    fn rustc(
        staging: &Path,
        unit: &str,
        seeded: Option<&str>,
        session: &str,
        bitcode: &[u8],
    ) -> PathBuf {
        let unit = staging.join(unit);
        fs::create_dir_all(&unit).unwrap();
        fs::write(unit.join(format!("{}.lock", stem(session))), b"").unwrap();
        let working = unit.join(format!("{}-working", stem(session)));
        fs::create_dir(&working).unwrap();
        if let Some(seeded) = seeded {
            for entry in fs::read_dir(unit.join(seeded)).unwrap() {
                let entry = entry.unwrap();
                fs::hard_link(entry.path(), working.join(entry.file_name())).unwrap();
            }
        }
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(working.join("cgu.pre-lto.bc"))
            .unwrap()
            .write_all(bitcode)
            .unwrap();
        for marker in MARKERS {
            let path = working.join(marker);
            let _ = fs::remove_file(&path);
            fs::write(&path, format!("{session} {marker}")).unwrap();
        }
        let finalized = unit.join(session);
        fs::rename(&working, &finalized).unwrap();
        finalized
    }

    #[test]
    fn in_place_pre_lto_rewrites_never_reach_the_baseline() {
        let fixture = Fixture::new("pre-lto");
        let baseline = fixture.baseline(
            UNIT,
            OLD,
            &[
                ("cgu.pre-lto.bc", b"baseline bitcode"),
                ("cgu.o", b"baseline object"),
            ],
        );
        let bitcode = baseline.join("cgu.pre-lto.bc");
        let pin = fixture.temp().join("pin");
        fs::create_dir(&pin).unwrap();
        fs::hard_link(&bitcode, pin.join("cgu.pre-lto.bc")).unwrap();
        let pinned = pin.join("cgu.pre-lto.bc");
        let before = snapshot(&bitcode);
        assert_eq!(before.modified, baseline_time());

        // Two concurrent compiles of the same crate, seeded from one baseline.
        let first = fixture.prepare("demo");
        let second = fixture.prepare("demo");
        assert_ne!(first.staging.path(), second.staging.path());
        for prepared in [&first, &second] {
            assert_eq!(
                prepared.seeding.seeded,
                [Seeded {
                    unit: UNIT.into(),
                    session: OLD.into()
                }]
            );
            let unit = prepared.staging.path().join(UNIT);
            let staged = snapshot(&unit.join(OLD).join("cgu.pre-lto.bc"));
            assert_ne!((staged.dev, staged.ino), (before.dev, before.ino));
            assert_eq!(staged.bytes, before.bytes);
            assert_eq!(staged.modified, before.modified);
            // rustc only reuses a session whose lock file exists.
            let lock = unit.join(format!("{}.lock", stem(OLD)));
            assert_eq!(fs::read(&lock).unwrap(), b"");
        }
        let a = rustc(
            first.staging.path(),
            UNIT,
            Some(OLD),
            NEW_A,
            b"bitcode from a",
        );
        let b = rustc(
            second.staging.path(),
            UNIT,
            Some(OLD),
            NEW_B,
            b"bitcode from b",
        );
        // The write went through rustc's hard link into each seeded copy...
        for (prepared, bytes) in [(&first, b"bitcode from a"), (&second, b"bitcode from b")] {
            let seeded = prepared.staging.path().join(UNIT).join(OLD);
            assert_eq!(fs::read(seeded.join("cgu.pre-lto.bc")).unwrap(), bytes);
        }
        // ...but neither compile sees the other's bitcode...
        assert_eq!(
            fs::read(a.join("cgu.pre-lto.bc")).unwrap(),
            b"bitcode from a"
        );
        assert_eq!(
            fs::read(b.join("cgu.pre-lto.bc")).unwrap(),
            b"bitcode from b"
        );
        // ...and the shared baseline keeps its bytes, inode and mtime.
        assert_eq!(snapshot(&bitcode), before);
        assert_eq!(snapshot(&pinned), before);

        first.finish(true);
        assert_eq!(names(&fixture.unit(UNIT)), [NEW_A]);
        let published = fixture.unit(UNIT).join(NEW_A);
        assert_eq!(
            fs::read(published.join("cgu.pre-lto.bc")).unwrap(),
            b"bitcode from a"
        );
        assert_eq!(
            fs::read(b.join("cgu.pre-lto.bc")).unwrap(),
            b"bitcode from b"
        );
        assert_eq!(snapshot(&pinned), before);

        second.finish(true);
        assert_eq!(names(&fixture.unit(UNIT)), [NEW_B]);
        let published = fixture.unit(UNIT).join(NEW_B);
        assert_eq!(
            fs::read(published.join("cgu.pre-lto.bc")).unwrap(),
            b"bitcode from b"
        );
        // An unchanged work product keeps its bytes and time in a new inode.
        let object = snapshot(&published.join("cgu.o"));
        assert_eq!(object.bytes, b"baseline object");
        assert_eq!(object.modified, baseline_time());
        assert_eq!(snapshot(&pinned), before);
        assert!(fixture.staging_is_empty());
    }

    #[test]
    fn units_of_other_crates_are_never_seeded() {
        for (name, crate_name, matches) in [
            ("linnet-0abc12", "linnet", true),
            ("linnet-z", "linnet", true),
            ("linnet_py-0def34", "linnet", false),
            ("linnet_py-0def34", "linnet_py", true),
            ("linnetx-0abc12", "linnet", false),
            ("linnet-", "linnet", false),
            ("linnet", "linnet", false),
            ("linnet-0ABC12", "linnet", false),
            ("linnet-ab-cd", "linnet", false),
            ("linnet-ab.cd", "linnet", false),
            ("xlinnet-0abc12", "linnet", false),
        ] {
            assert_eq!(
                unit_matches(OsStr::new(name), crate_name),
                matches,
                "{name}"
            );
        }
        let fixture = Fixture::new("units");
        for unit in [
            "linnet-0abc12",
            "linnet_py-0def34",
            "linnetx-0abc12",
            "linnet-0ABC12",
        ] {
            fixture.baseline(unit, OLD, &[("cgu.o", unit.as_bytes())]);
        }
        let prepared = fixture.prepare("linnet");
        assert_eq!(
            prepared.seeding.seeded,
            [Seeded {
                unit: "linnet-0abc12".into(),
                session: OLD.into()
            }]
        );
        assert_eq!(
            names(prepared.staging.path()),
            ["linnet-0abc12", STAGING_LOCK]
        );
        assert_eq!(
            fs::read(
                prepared
                    .staging
                    .path()
                    .join("linnet-0abc12")
                    .join(OLD)
                    .join("cgu.o")
            )
            .unwrap(),
            b"linnet-0abc12"
        );
    }

    #[test]
    fn failed_compiles_publish_nothing() {
        let fixture = Fixture::new("failed");
        let baseline = fixture.baseline(UNIT, OLD, &[("cgu.pre-lto.bc", b"baseline bitcode")]);
        let before: Vec<Snapshot> = names(&baseline)
            .iter()
            .map(|name| snapshot(&baseline.join(name)))
            .collect();
        let prepared = fixture.prepare("demo");
        let staging = prepared.staging.path().to_owned();
        rustc(&staging, UNIT, Some(OLD), NEW_A, b"broken bitcode");
        prepared.finish(false);
        assert!(!staging.exists());
        assert!(fixture.staging_is_empty());
        assert_eq!(names(&fixture.unit(UNIT)), [OLD]);
        let after: Vec<Snapshot> = names(&baseline)
            .iter()
            .map(|name| snapshot(&baseline.join(name)))
            .collect();
        assert_eq!(after, before);
        // Dropping without `finish`, as on an error return, also cleans up.
        let prepared = fixture.prepare("demo");
        let staging = prepared.staging.path().to_owned();
        rustc(&staging, UNIT, Some(OLD), NEW_A, b"broken bitcode");
        drop(prepared);
        assert!(!staging.exists());
        assert_eq!(names(&fixture.unit(UNIT)), [OLD]);
    }

    #[test]
    fn publishing_keeps_one_session_whose_files_have_one_link() {
        let fixture = Fixture::new("retention");
        fixture.baseline(
            UNIT,
            OLD,
            &[("cgu.pre-lto.bc", b"old bitcode"), ("cgu.o", b"old object")],
        );
        let unit = fixture.unit(UNIT);
        // An older, unseeded session and a leftover lock file go; a
        // `-working` session and its lock may belong to a live compiler and
        // stay.
        fixture.baseline(UNIT, "s-hpjb000000-0000000-0000000000000000000000000", &[]);
        fs::write(unit.join("s-hpjb000001-0000001.lock"), b"").unwrap();
        fs::create_dir(unit.join("s-hpjbzzzzzz-1111111-working")).unwrap();
        fs::write(unit.join("s-hpjbzzzzzz-1111111.lock"), b"").unwrap();

        let prepared = fixture.prepare("demo");
        assert_eq!(prepared.seeding.seeded.len(), 1);
        assert_eq!(prepared.seeding.seeded[0].session, OLD);
        let new = rustc(
            prepared.staging.path(),
            UNIT,
            Some(OLD),
            NEW_A,
            b"new bitcode",
        );
        // rustc copies reused work products into Cargo's output directory
        // with hard links; Cargo may rewrite those in place later.
        let deps = fixture.temp().join("deps");
        fs::create_dir(&deps).unwrap();
        fs::hard_link(new.join("cgu.o"), deps.join("cgu.o")).unwrap();
        assert!(fs::metadata(new.join("cgu.o")).unwrap().nlink() > 1);
        prepared.finish(true);

        assert_eq!(
            names(&unit),
            [
                NEW_A,
                "s-hpjbzzzzzz-1111111-working",
                "s-hpjbzzzzzz-1111111.lock"
            ]
        );
        let published = unit.join(NEW_A);
        for name in names(&published) {
            let info = fs::symlink_metadata(published.join(&name)).unwrap();
            assert!(info.is_file(), "{name}");
            assert_eq!(info.nlink(), 1, "{name}");
        }
        let object = snapshot(&published.join("cgu.o"));
        assert_eq!(object.bytes, b"old object");
        assert_eq!(object.modified, baseline_time());
        // Cargo's link is its own inode now: rewriting it in place leaves the
        // published session alone.
        assert_ne!(snapshot(&deps.join("cgu.o")).ino, object.ino);
        fs::write(deps.join("cgu.o"), b"rewritten by a later build").unwrap();
        assert_eq!(fs::read(published.join("cgu.o")).unwrap(), b"old object");
        assert!(fixture.staging_is_empty());
    }

    /// `ZFS_SUPER_MAGIC` with block cloning enabled: `FICLONE` must succeed.
    fn reflinks_expected(path: &Path) -> bool {
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        let mut info = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: the name is NUL terminated and statfs fills the buffer.
        if unsafe { libc::statfs(name.as_ptr(), info.as_mut_ptr()) } != 0 {
            return false;
        }
        // SAFETY: statfs succeeded.
        let info = unsafe { info.assume_init() };
        #[allow(clippy::unnecessary_cast)]
        let zfs = info.f_type as u64 == 0x2fc1_2fc1;
        zfs && fs::read_to_string("/sys/module/zfs/parameters/zfs_bclone_enabled")
            .is_ok_and(|value| value.trim() == "1")
    }

    fn check_clone(directory: &Path, reflink: bool) -> Cloned {
        fs::create_dir_all(directory).unwrap();
        let source_path = directory.join("source.pre-lto.bc");
        let bytes: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        fs::write(&source_path, &bytes).unwrap();
        File::options()
            .write(true)
            .open(&source_path)
            .unwrap()
            .set_modified(baseline_time())
            .unwrap();
        let before = snapshot(&source_path);
        let source = File::open(&source_path).unwrap();
        let target = File::open(directory).unwrap();
        let cloned = clone_file(&source, &target, OsStr::new("clone.pre-lto.bc"), reflink).unwrap();
        let clone_path = directory.join("clone.pre-lto.bc");
        let clone = snapshot(&clone_path);
        assert_ne!(clone.ino, before.ino);
        assert_eq!(clone.dev, before.dev);
        assert_eq!(clone.bytes, bytes);
        assert_eq!(clone.modified, baseline_time());
        assert_eq!(fs::metadata(&clone_path).unwrap().nlink(), 1);
        // Rewriting the clone in place never reaches the source.
        OpenOptions::new()
            .write(true)
            .open(&clone_path)
            .unwrap()
            .write_all(b"rewritten")
            .unwrap();
        assert_eq!(snapshot(&source_path), before);
        cloned
    }

    #[test]
    fn ficlone_on_tmp_produces_an_independent_inode() {
        let temp = Temp::new("ficlone");
        let cloned = check_clone(&temp.0.join("reflink"), true);
        eprintln!("FICLONE on {}: {cloned:?}", temp.0.display());
        if reflinks_expected(&temp.0) {
            assert_eq!(cloned, Cloned::Reflink);
        }
    }

    #[test]
    fn copy_fallback_produces_an_independent_inode() {
        let temp = Temp::new("copy");
        assert_eq!(check_clone(&temp.0.join("forced"), false), Cloned::Copy);
        // tmpfs cannot share extents: FICLONE fails and the copy fallback runs.
        let shm = Path::new("/dev/shm");
        if shm.is_dir() {
            let directory = shm.join(format!(
                "dyndrv-shared-incremental-copy-{}",
                std::process::id()
            ));
            let result = std::panic::catch_unwind(|| check_clone(&directory, true));
            let _ = fs::remove_dir_all(&directory);
            assert_eq!(result.unwrap(), Cloned::Copy);
        }
    }

    #[test]
    fn symlinks_in_staging_and_lock_paths_are_refused() {
        let fixture = Fixture::new("links");
        let outside = fixture.temp().join("outside");
        fs::create_dir(&outside).unwrap();
        let empty = |path: &Path| names(path).is_empty();

        // A symlinked `.staging`.
        symlink(&outside, fixture.root().join(STAGING)).unwrap();
        assert!(fixture.try_prepare("demo").is_err());
        assert!(empty(&outside));
        fs::remove_file(fixture.root().join(STAGING)).unwrap();

        // A symlinked `.crate-locks` (the crate lock is opened before the
        // staging directory, so the attempt above created the real one).
        let locks = fixture.root().join("v2/p").join(CRATE_LOCKS);
        fs::remove_dir_all(&locks).unwrap();
        symlink(&outside, &locks).unwrap();
        assert!(fixture.try_prepare("demo").is_err());
        assert!(empty(&outside));
        fs::remove_file(&locks).unwrap();

        // A symlinked or hard-linked crate lock.
        fs::create_dir(&locks).unwrap();
        let target = outside.join("target.lock");
        fs::write(&target, b"untouched").unwrap();
        symlink(&target, locks.join("demo.lock")).unwrap();
        assert!(fixture.try_prepare("demo").is_err());
        assert_eq!(fs::read(&target).unwrap(), b"untouched");
        fs::remove_file(locks.join("demo.lock")).unwrap();
        fs::hard_link(&target, locks.join("demo.lock")).unwrap();
        assert!(fixture.try_prepare("demo").is_err());
        fs::remove_file(locks.join("demo.lock")).unwrap();
        fs::remove_file(&target).unwrap();
        assert!(fixture.staging_is_empty());

        // A symlinked unit directory is neither seeded nor published into.
        let elsewhere = outside.join(UNIT);
        fs::create_dir(&elsewhere).unwrap();
        fixture.baseline("elsewhere-0abc", OLD, &[]);
        fs::rename(
            fixture.unit("elsewhere-0abc").join(OLD),
            elsewhere.join(OLD),
        )
        .unwrap();
        symlink(&elsewhere, fixture.unit(UNIT)).unwrap();
        let prepared = fixture.prepare("demo");
        assert!(prepared.seeding.seeded.is_empty());
        assert_eq!(names(prepared.staging.path()), [STAGING_LOCK]);
        rustc(prepared.staging.path(), UNIT, None, NEW_A, b"new bitcode");
        prepared.finish(true);
        assert_eq!(names(&elsewhere), [OLD]);
        assert!(fixture.staging_is_empty());
        fs::remove_file(fixture.unit(UNIT)).unwrap();

        // A symlinked session, or a session with a symlinked file, is skipped
        // in favor of the newest valid one.
        let session = fixture.baseline(UNIT, OLD, &[("cgu.o", b"valid")]);
        let linked = "s-hpjbac5qew-12xxx8j-00l3hawlh4wkz48yj5qoqjbj7";
        symlink(&session, fixture.unit(UNIT).join(linked)).unwrap();
        let broken = fixture.baseline(UNIT, NEW_B, &[]);
        fs::write(outside.join("graph"), b"outside").unwrap();
        fs::remove_file(broken.join("dep-graph.bin")).unwrap();
        symlink(outside.join("graph"), broken.join("dep-graph.bin")).unwrap();
        let prepared = fixture.prepare("demo");
        assert_eq!(prepared.seeding.seeded.len(), 1);
        assert_eq!(prepared.seeding.seeded[0].session, OLD);
        assert_eq!(
            names(&prepared.staging.path().join(UNIT)),
            [OLD, &format!("{}.lock", stem(OLD))]
        );
        drop(prepared);

        // A symlink inside `.staging` is never followed by the reaper.
        fs::write(outside.join(STAGING_LOCK), b"").unwrap();
        symlink(&outside, fixture.root().join(STAGING).join("1-dead")).unwrap();
        drop(fixture.prepare("demo"));
        assert!(
            fixture
                .root()
                .join(STAGING)
                .join("1-dead")
                .symlink_metadata()
                .is_ok()
        );
        assert_eq!(names(&outside), [UNIT, "graph", STAGING_LOCK]);
    }

    #[test]
    fn dead_staging_directories_are_reaped() {
        let fixture = Fixture::new("reap");
        let parent = fixture.root().join(STAGING);
        let make = |name: &str, lock: bool| {
            let directory = parent.join(name);
            fs::create_dir_all(directory.join(UNIT).join(OLD)).unwrap();
            fs::write(directory.join(UNIT).join(OLD).join("cgu.o"), b"x").unwrap();
            if lock {
                fs::write(directory.join(STAGING_LOCK), b"").unwrap();
            }
            directory
        };
        let dead = make("1-dead", true);
        let live = make("2-live", true);
        let unlocked = make("3-creating", false);
        let held = File::open(live.join(STAGING_LOCK)).unwrap();
        held.lock().unwrap();
        drop(fixture.prepare("demo"));
        assert!(!dead.exists());
        assert!(live.join(UNIT).join(OLD).join("cgu.o").exists());
        assert!(unlocked.join(UNIT).join(OLD).join("cgu.o").exists());
        drop(held);
        drop(fixture.prepare("demo"));
        assert!(!live.exists());
        assert!(unlocked.exists());
    }

    /// A wrapper killed with `SIGKILL` leaves its compiler running. The
    /// compiler inherited the staging lock, so reapers leave its working
    /// directory alone until the compiler itself exits.
    #[test]
    fn compilers_keep_their_staging_directory_after_the_wrapper_dies() {
        let fixture = Fixture::new("inherit");
        fixture.baseline(UNIT, OLD, &[("cgu.o", b"old")]);
        let mut prepared = fixture.prepare("demo");
        let staging = prepared.staging.path().to_owned();
        let fd = prepared.staging.lock_fd().unwrap();
        // The lock is not inherited by default...
        // SAFETY: F_GETFD only reads this descriptor's flags.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert_eq!(flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
        // ...but the compiler started through `inherit_staging_lock` gets it.
        let mut command = Command::new("sh");
        command
            .args(["-c", "read line || true"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null());
        prepared.inherit_staging_lock(&mut command);
        let mut compiler = command.spawn().unwrap();
        let inherited = fs::read_link(format!("/proc/{}/fd/{fd}", compiler.id())).unwrap();
        assert_eq!(inherited, staging.join(STAGING_LOCK));

        // The wrapper dies: its own descriptor closes and no destructor runs.
        drop(prepared.staging.lock.take());
        std::mem::forget(prepared);
        // Another wrapper's reaper finds the lock held and keeps everything.
        drop(fixture.prepare("demo"));
        assert!(staging.join(STAGING_LOCK).exists());
        assert!(staging.join(UNIT).join(OLD).join("cgu.o").exists());

        // Once the compiler exits, the next reaper deletes the directory.
        drop(compiler.stdin.take());
        assert!(compiler.wait().unwrap().success());
        drop(fixture.prepare("demo"));
        assert!(!staging.exists());
        assert!(fixture.staging_is_empty());
        assert_eq!(names(&fixture.unit(UNIT)), [OLD]);
    }

    /// Cleanup unlinks `staging.lock` last: an interrupted cleanup keeps it,
    /// so the next reaper can still finish the job.
    #[test]
    fn interrupted_cleanups_keep_the_staging_lock_for_the_reaper() {
        // Permissions cannot interrupt the cleanup of a privileged process.
        if euid() == 0 {
            return;
        }
        let fixture = Fixture::new("order");
        fixture.baseline(UNIT, OLD, &[("cgu.o", b"old")]);
        let prepared = fixture.prepare("demo");
        let staging = prepared.staging.path().to_owned();
        // Entries that sort before and after `staging.lock`, one of which
        // cannot be removed.
        for name in ["a-stuck", "z-stuck"] {
            let inner = staging.join(name).join("inner");
            fs::create_dir_all(&inner).unwrap();
            fs::write(inner.join("file"), b"x").unwrap();
        }
        let stuck = staging.join("z-stuck").join("inner");
        fs::set_permissions(&stuck, fs::Permissions::from_mode(0o500)).unwrap();
        drop(prepared);
        assert!(staging.join(STAGING_LOCK).exists());
        assert!(stuck.join("file").exists());

        fs::set_permissions(&stuck, fs::Permissions::from_mode(0o700)).unwrap();
        drop(fixture.prepare("demo"));
        assert!(!staging.exists());
        assert!(fixture.staging_is_empty());
    }

    /// A staging directory without `staging.lock` (creation interrupted
    /// before the lock was renamed into place, or a cleanup interrupted after
    /// unlinking it) is reaped once untouched for `ABANDONED`.
    #[test]
    fn abandoned_lockless_staging_directories_are_reaped() {
        let fixture = Fixture::new("lockless");
        let parent = fixture.root().join(STAGING);
        drop(fixture.prepare("demo"));
        let make = |name: &str, new_lock: bool, age: Duration| {
            let directory = parent.join(name);
            fs::create_dir_all(directory.join(UNIT).join(OLD)).unwrap();
            fs::write(directory.join(UNIT).join(OLD).join("cgu.o"), b"x").unwrap();
            if new_lock {
                fs::write(directory.join(STAGING_LOCK_NEW), b"").unwrap();
            }
            File::open(&directory)
                .unwrap()
                .set_modified(SystemTime::now() - age)
                .unwrap();
            directory
        };
        let minute = Duration::from_secs(60);
        let old_bare = make("1-bare", false, ABANDONED + minute);
        let old_new = make("2-new", true, ABANDONED + minute);
        let fresh_bare = make("3-fresh", false, Duration::ZERO);
        let fresh_new = make("4-fresh-new", true, ABANDONED - minute);
        drop(fixture.prepare("demo"));
        assert!(!old_bare.exists());
        assert!(!old_new.exists());
        assert!(fresh_bare.join(UNIT).join(OLD).join("cgu.o").exists());
        assert!(fresh_new.join(STAGING_LOCK_NEW).exists());
        assert_eq!(names(&parent), ["3-fresh", "4-fresh-new"]);
    }

    /// A clone that never got its session lock is removed again, and every
    /// session seeding started to clone stays excluded from publication: a
    /// stale clone left behind can never replace a newer baseline.
    #[test]
    fn failed_seeds_are_removed_and_never_published() {
        let fixture = Fixture::new("seed-failure");
        fixture.baseline(UNIT, OLD, &[("cgu.o", b"old")]);
        drop(fixture.prepare("demo"));
        let root = super::super::private_root(fixture.root(), false).unwrap();
        let shared = super::super::descend(&root, Path::new("v2/p/debug/incremental")).unwrap();
        let lock = CrateLock::open(
            &super::super::descend(&root, Path::new("v2/p")).unwrap(),
            "demo",
        )
        .unwrap();
        let staging = Staging::create(&root, fixture.root()).unwrap();
        // The session lock name is taken, so creating it fails after cloning.
        let unit = staging.path().join(UNIT);
        let session_lock = unit.join(format!("{}.lock", stem(OLD)));
        fs::create_dir_all(&session_lock).unwrap();
        let seeding = seed(&staging, &shared, &lock, "demo").unwrap();
        let old = Seeded {
            unit: UNIT.into(),
            session: OLD.into(),
        };
        assert!(seeding.seeded.is_empty());
        assert_eq!(seeding.attempted, [old]);
        assert!(!unit.join(OLD).exists());
        assert_eq!(names(&unit), [format!("{}.lock", stem(OLD))]);

        // Another build publishes a newer baseline meanwhile, and a stale
        // clone of the old session is left in staging (as if its removal had
        // failed too).
        fixture.baseline(UNIT, NEW_B, &[("cgu.o", b"newer")]);
        fs::remove_dir_all(fixture.unit(UNIT).join(OLD)).unwrap();
        let stale = unit.join(OLD);
        fs::create_dir(&stale).unwrap();
        for marker in MARKERS {
            fs::write(stale.join(marker), b"stale").unwrap();
        }
        assert_eq!(
            publish(&staging, &shared, &lock, "demo", &seeding.attempted).unwrap(),
            0
        );
        assert_eq!(names(&fixture.unit(UNIT)), [NEW_B]);
        assert_eq!(
            fs::read(fixture.unit(UNIT).join(NEW_B).join("cgu.o")).unwrap(),
            b"newer"
        );
        // A session the compiler creates is still published.
        fs::remove_dir_all(&stale).unwrap();
        rustc(staging.path(), UNIT, None, NEW_A, b"new bitcode");
        assert_eq!(
            publish(&staging, &shared, &lock, "demo", &seeding.attempted).unwrap(),
            1
        );
        assert_eq!(names(&fixture.unit(UNIT)), [NEW_A]);
        drop(staging);
        assert!(fixture.staging_is_empty());
    }

    #[test]
    fn the_newest_complete_session_is_seeded() {
        let fixture = Fixture::new("newest");
        fixture.baseline(UNIT, OLD, &[("cgu.o", b"old")]);
        // Newer, but incomplete.
        let incomplete = fixture.baseline(UNIT, NEW_A, &[("cgu.o", b"incomplete")]);
        fs::remove_file(incomplete.join("work-products.bin")).unwrap();
        // Newest, but still being written.
        fs::create_dir(fixture.unit(UNIT).join("s-hpjbzzzzzz-1111111-working")).unwrap();
        let prepared = fixture.prepare("demo");
        assert_eq!(prepared.seeding.seeded[0].session, OLD);
        drop(prepared);
        fixture.baseline(UNIT, NEW_B, &[("cgu.o", b"newest")]);
        let prepared = fixture.prepare("demo");
        assert_eq!(prepared.seeding.seeded[0].session, NEW_B);
        let staged = prepared.staging.path().join(UNIT);
        assert_eq!(names(&staged), [NEW_B, &format!("{}.lock", stem(NEW_B))]);
        assert_eq!(
            fs::read(staged.join(NEW_B).join("cgu.o")).unwrap(),
            b"newest"
        );
    }

    #[test]
    fn crates_without_a_usable_name_keep_cargo_arguments() {
        let fixture = Fixture::new("name");
        let build = fixture.wrapper.build.display().to_string();
        let flag = format!("-Cincremental={build}/debug/incremental");
        for args in [
            os(&[&flag]),
            os(&["--crate-name", "a-b", &flag]),
            os(&["--crate-name", "Cargo", &flag]),
            os(&["--crate-name", "demo", "--crate-name", "demo", &flag]),
        ] {
            assert!(
                fixture
                    .wrapper
                    .shared("p")
                    .prepare(&args, &[])
                    .unwrap()
                    .is_none(),
                "{args:?}"
            );
        }
        assert!(names(fixture.root()).is_empty());
    }

    #[test]
    fn session_names_follow_rustc() {
        assert!(finalized(OsStr::new(OLD)).is_some());
        assert!(finalized(OsStr::new(NEW_A)) > finalized(OsStr::new(OLD)));
        for name in [
            "s-hpjbaadz2q-1fv37wv-working",
            "s-hpjbaadz2q-1fv37wv.lock",
            "s-hpjbaadz2q-1fv37wv",
            "s-hpjbaadz2q-1fv37wv-es15-extra",
            "s-HPJBAADZ2Q-1fv37wv-es15izbsed3by4u3kwv5xr8j6",
            "t-hpjbaadz2q-1fv37wv-es15izbsed3by4u3kwv5xr8j6",
            "s--1fv37wv-es15izbsed3by4u3kwv5xr8j6",
            "dep-graph.bin",
        ] {
            assert_eq!(finalized(OsStr::new(name)), None, "{name}");
        }
        assert_eq!(
            lock_name(OsStr::new(OLD)).unwrap(),
            "s-hpjbaadz2q-1fv37wv.lock"
        );
        assert_eq!(lock_name(OsStr::new("s-hpjbaadz2q-1fv37wv-working")), None);
        assert_eq!(
            lock_stem(OsStr::new("s-hpjbaadz2q-1fv37wv.lock")),
            Some(b"s-hpjbaadz2q-1fv37wv".as_slice())
        );
        assert_eq!(lock_stem(OsStr::new("demo.lock")), None);
        for (name, valid) in [
            ("demo", true),
            ("linnet_py", true),
            ("_x9", true),
            ("", false),
            ("a-b", false),
            ("a.b", false),
            ("a/b", false),
            ("..", false),
            ("café", false),
            ("Cargo", false),
        ] {
            assert_eq!(valid_crate_name(name.as_bytes()), valid, "{name}");
        }
        assert!(!valid_crate_name(&[b'a'; MAX_CRATE_NAME + 1]));
    }
}
