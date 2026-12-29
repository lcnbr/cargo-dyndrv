//! Share rustc's native incremental state across mounted worktrees.
//!
//! Cargo passes `-C incremental=<BUILD_DIR>/<profile>/incremental`, which the
//! launcher maps to a private `hybrid-<hash>` directory per physical worktree.
//! Mounted worktrees compile identical logical source paths, so their sessions
//! can seed each other from one per-user baseline partitioned by logical
//! workspace and compiler binary:
//! `<root>/v2/<partition>/<profile path>/incremental`. Planning and Nix recipes
//! keep Cargo's arguments, which canonicalize the directory to
//! `{TARGET}/incremental`.
//!
//! rustc never compiles inside the shared baseline itself: it hard-links the
//! previous session into the new one, and LLVM rewrites `.pre-lto.bc` files in
//! place through those links. The native compiler instead gets a private
//! copy-on-write staging directory seeded from the baseline, and a successful
//! compile publishes its new session atomically (see [`staging`]).
//!
//! The wrapper never trusts its environment for the shared root: build scripts
//! can inject variables with `cargo::rustc-env`. Only a private authorization
//! file that the launcher writes into its session directory, after validating
//! and locking the root, enables the rewrite, and only while this process holds
//! the launcher's inherited shared lock on that root. The session path itself
//! comes from the environment, so the lock binds it to the current launcher.
use super::{Backend, trace};
use crate::source::resolve_target_directory;
use color_eyre::eyre::{self, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

mod staging;
use staging::{CrateLock, Seeding, Staging};

/// Opt-in switch for sharing rustc incremental state across worktrees.
pub(in crate::stock_cargo) const SHARED_INCREMENTAL: &str = "CARGO_DYNDRV_SHARED_INCREMENTAL";
/// Authorization file inside the launcher's private session directory.
pub(in crate::stock_cargo) const AUTHORIZATION: &str = "shared-incremental.json";
/// Name of the shared root beside the external `hybrid-<hash>` directories.
pub(in crate::stock_cargo) const ROOT_NAME: &str = "shared-incremental";
const DIRECTORY: libc::c_int =
    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
/// Copy-on-write staged partitions live beneath this directory, and their
/// digest is salted with [`PARTITION_SALT`]. An earlier prototype compiled
/// directly in `<root>/<partition>` without crate locks; versioning both the
/// layout and the digest keeps such a driver from ever writing into, or
/// seeding from, a staged baseline.
const LAYOUT: &str = "v2";
const PARTITION_SALT: &[u8] = b"cow-v2\0";
/// Names that `cargo-cache-prune` treats as source markers: one of them inside
/// the shared root would keep the pruner from ever reclaiming it.
const SOURCE_MARKERS: [&str; 6] = [".git", ".jj", ".hg", ".svn", "Cargo.toml", "Cargo.lock"];

/// The process environment wins over the filtered launcher environment.
pub(in crate::stock_cargo) fn shared_incremental_requested(
    environment: &BTreeMap<OsString, OsString>,
) -> bool {
    std::env::var_os(SHARED_INCREMENTAL)
        .or_else(|| environment.get(OsStr::new(SHARED_INCREMENTAL)).cloned())
        .is_some_and(|value| enabled(&value))
}

fn enabled(value: &OsStr) -> bool {
    value.to_str().is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn euid() -> u32 {
    // SAFETY: geteuid takes no arguments and has no memory effects.
    unsafe { libc::geteuid() }
}

/// `fstat` on an `O_NOFOLLOW` descriptor: an owned directory, never a symlink.
fn owned_directory(file: File) -> io::Result<File> {
    let info = file.metadata()?;
    if !info.file_type().is_dir() || info.uid() != euid() {
        return Err(io::Error::other(
            "shared incremental component must be an owned directory",
        ));
    }
    Ok(file)
}

fn c_name(name: &OsStr) -> io::Result<CString> {
    if name.is_empty() || name.as_bytes().contains(&b'/') || name == ".." || name == "." {
        return Err(io::Error::other("invalid shared incremental component"));
    }
    Ok(CString::new(name.as_bytes())?)
}

fn open_at(parent: &File, name: &OsStr, flags: libc::c_int) -> io::Result<File> {
    let name = c_name(name)?;
    // SAFETY: the name is NUL terminated and the parent descriptor is open.
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags, 0o600) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat returned a fresh descriptor owned by nobody else.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// `mkdirat(0700)` then `openat(O_NOFOLLOW)`: an existing symlink fails with
/// `ELOOP`/`ENOTDIR` and is never traversed.
fn directory_at(parent: &File, name: &OsStr) -> io::Result<File> {
    let c = c_name(name)?;
    // SAFETY: the name is NUL terminated and the parent descriptor is open.
    if unsafe { libc::mkdirat(parent.as_raw_fd(), c.as_ptr(), 0o700) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error);
        }
    }
    owned_directory(open_at(parent, name, DIRECTORY)?)
}

fn open_directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

/// Opens the shared root, creating only its last component when asked. The
/// root must be absolute, canonical, owned and private before anything is
/// created beneath it.
pub(in crate::stock_cargo) fn private_root(path: &Path, create: bool) -> eyre::Result<File> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        bail!("shared incremental root must be absolute");
    };
    if !path.is_absolute() || name != ROOT_NAME {
        bail!("shared incremental root must be an absolute {ROOT_NAME} directory");
    }
    let root = if create {
        let parent_fd = open_directory(parent)?;
        if parent.canonicalize()? != parent {
            bail!("shared incremental root must have a canonical parent");
        }
        directory_at(&parent_fd, name)?
    } else {
        owned_directory(open_directory(path)?)?
    };
    if root.metadata()?.mode() & 0o077 != 0 || path.canonicalize()? != path {
        bail!("shared incremental root must be canonical, owned and private");
    }
    Ok(root)
}

/// Walks `relative` beneath an already-validated root one component at a time.
fn descend(root: &File, relative: &Path) -> eyre::Result<File> {
    let mut current = root.try_clone()?;
    for part in relative.components() {
        let Component::Normal(name) = part else {
            bail!("shared incremental path must be plain");
        };
        current = directory_at(&current, name)?;
    }
    Ok(current)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Authorization {
    root: PathBuf,
}

/// Records the validated and locked root for the wrapper. The session
/// directory is private to the launcher, and the file is created exclusively.
pub(in crate::stock_cargo) fn authorize(session: &Path, root: &Path) -> eyre::Result<()> {
    let directory = owned_directory(open_directory(session)?)?;
    if directory.metadata()?.mode() & 0o077 != 0 {
        bail!("hybrid session directory must be private");
    }
    let mut file = open_at(
        &directory,
        OsStr::new(AUTHORIZATION),
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
    )?;
    file.write_all(&serde_json::to_vec(&Authorization {
        root: root.to_owned(),
    })?)?;
    Ok(())
}

/// Returns the launcher-authorized root, or `None` when sharing is not
/// authorized for this session.
fn authorized_root(session: &Path) -> eyre::Result<Option<PathBuf>> {
    let directory = owned_directory(open_directory(session)?)?;
    if directory.metadata()?.mode() & 0o077 != 0 {
        bail!("hybrid session directory must be private");
    }
    let mut file = match open_at(
        &directory,
        OsStr::new(AUTHORIZATION),
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
    ) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let info = file.metadata()?;
    if !info.file_type().is_file()
        || info.uid() != euid()
        || info.nlink() != 1
        || info.mode() & 0o077 != 0
        || info.len() > 64 * 1024
    {
        bail!("shared incremental authorization must be a private regular file");
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let authorization: Authorization = serde_json::from_slice(&bytes)?;
    Ok(Some(authorization.root))
}

/// `<root>.dyndrv.lock`, which the launcher holds with `LOCK_SH`.
fn lock_path(root: &Path) -> PathBuf {
    let mut name = root.as_os_str().to_owned();
    name.push(".dyndrv.lock");
    name.into()
}

/// Binds the authorization to the current launcher. The launcher takes
/// `LOCK_SH` on `<root>.dyndrv.lock` and clears close-on-exec on that
/// descriptor, so Cargo and every compiler it spawns inherit the same open
/// file description. A build script can point `CARGO_DYNDRV_HYBRID_SESSION`
/// at any session through `cargo::rustc-env`, but it cannot hand rustc a
/// descriptor: without an inherited shared flock on this root's lock, the
/// session was not authorized by the launcher that started this build.
fn inherited_shared_lock(root: &Path) -> eyre::Result<()> {
    let probe = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(lock_path(root))?;
    let info = probe.metadata()?;
    if !info.file_type().is_file() || info.uid() != euid() || info.nlink() != 1 {
        bail!("shared incremental lock must be an owned regular file with one link");
    }
    let held = holds_inherited_shared_lock(info.dev(), info.ino(), probe.as_raw_fd())?;
    drop(probe);
    if !held {
        bail!("this process inherited no shared lock on the shared incremental root");
    }
    Ok(())
}

/// Whether a descriptor other than `skip` and the standard streams refers to
/// the regular file `(dev, ino)` and holds a shared flock on it. The launcher
/// passes its lock above stderr and never strips standard streams from Cargo,
/// so a lock redirected onto one of them never authorizes.
// `st_dev` and `st_ino` are narrower than `u64` on some targets.
#[allow(clippy::unnecessary_cast)]
fn holds_inherited_shared_lock(dev: u64, ino: u64, skip: RawFd) -> io::Result<bool> {
    let descriptors: Vec<RawFd> = fs::read_dir("/proc/self/fd")?
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .collect();
    for fd in descriptors {
        if fd == skip || fd <= libc::STDERR_FILENO {
            continue;
        }
        let mut info = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: fstat writes a stat structure into the provided buffer; a
        // descriptor closed since the directory listing fails with EBADF.
        if unsafe { libc::fstat(fd, info.as_mut_ptr()) } != 0 {
            continue;
        }
        // SAFETY: fstat succeeded and initialized the structure.
        let info = unsafe { info.assume_init() };
        if info.st_mode & libc::S_IFMT != libc::S_IFREG
            || info.st_dev as u64 != dev
            || info.st_ino as u64 != ino
        {
            continue;
        }
        if fs::read_to_string(format!("/proc/self/fdinfo/{fd}"))
            .is_ok_and(|fdinfo| shared_flock_in_fdinfo(&fdinfo, ino))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Linux lists the locks owned by a descriptor's open file description as
/// `lock:\t1: FLOCK  ADVISORY  READ <pid> <maj>:<min>:<ino> 0 EOF`. The device
/// numbers can differ from `st_dev` on some file systems, so only the inode is
/// compared; the descriptor itself was matched by `fstat`.
fn shared_flock_in_fdinfo(fdinfo: &str, ino: u64) -> bool {
    fdinfo
        .lines()
        .filter_map(|line| line.strip_prefix("lock:"))
        .any(|lock| {
            let fields: Vec<_> = lock.split_whitespace().collect();
            matches!(
                fields.as_slice(),
                [_, "FLOCK", "ADVISORY", "READ", _, file, ..]
                    if file.rsplit(':').next().and_then(|id| id.parse().ok()) == Some(ino)
            )
        })
}

/// Options whose value is a separate argument. That value is never a codegen
/// flag, even when it starts with `-C`.
const VALUE_OPTIONS: &[&[u8]] = &[
    b"-o",
    b"-L",
    b"-l",
    b"-A",
    b"-W",
    b"-D",
    b"-F",
    b"-Z",
    b"--out-dir",
    b"--crate-name",
    b"--crate-type",
    b"--edition",
    b"--emit",
    b"--extern",
    b"--cfg",
    b"--check-cfg",
    b"--remap-path-prefix",
    b"--sysroot",
    b"--target",
    b"--cap-lints",
    b"--error-format",
    b"--json",
    b"--color",
    b"--explain",
    b"--print",
    b"--diagnostic-width",
    b"--allow",
    b"--warn",
    b"--deny",
    b"--forbid",
    b"--force-warn",
    b"--env-set",
];

/// One rewritten `incremental=` value.
#[derive(Debug, PartialEq)]
struct Move {
    /// Cargo's original directory beneath `BUILD_DIR`.
    original: PathBuf,
    /// The shared directory relative to the root, starting with the partition.
    relative: PathBuf,
    /// The rewritten argument's position and its spelling before
    /// `incremental=` (`-C`, `--codegen=` or nothing).
    index: usize,
    prefix: &'static [u8],
}

/// The `--crate-name` value, parsed like [`SharedIncremental::rewrite`]: any
/// `@` argument, a repeated or missing name, and a name that is not a plain
/// ASCII identifier return `None`. Parsing stops at `--`, and values of
/// options that take a separate argument are skipped.
fn crate_name(args: &[OsString]) -> Option<String> {
    if args.iter().any(|arg| arg.as_bytes().starts_with(b"@")) {
        return None;
    }
    let mut names = Vec::new();
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        let bytes = arg.as_bytes();
        index += 1;
        if bytes == b"--" {
            break;
        }
        if bytes == b"--crate-name" {
            names.push(args.get(index)?.as_bytes());
            index += 1;
        } else if let Some(name) = bytes.strip_prefix(b"--crate-name=") {
            names.push(name);
        } else if matches!(bytes, b"-C" | b"--codegen") || VALUE_OPTIONS.contains(&bytes) {
            index += 1;
        }
    }
    let [name] = names.as_slice() else {
        return None;
    };
    staging::valid_crate_name(name)
        .then(|| String::from_utf8(name.to_vec()).ok())
        .flatten()
}

/// The native compiler's arguments with a seeded private staging directory as
/// `-C incremental`. Dropping it deletes the staging directory; `finish`
/// publishes the compiler's new session first.
pub(super) struct Prepared {
    args: Vec<OsString>,
    staging: Staging,
    /// `v2/<partition>/<profile path>/incremental` in the shared root.
    shared: File,
    lock: CrateLock,
    crate_name: String,
    seeding: Seeding,
}

impl Prepared {
    pub(super) fn args(&self) -> &[OsString] {
        &self.args
    }

    /// Makes the compiler that `command` starts hold the staging directory's
    /// lock until it exits, even if this process dies first. `self` must stay
    /// alive until `command` has been spawned.
    pub(super) fn inherit_staging_lock(&self, command: &mut Command) {
        self.staging.inherit_lock(command);
    }

    /// Publishes the session a successful compile created, then deletes the
    /// staging directory. A failed compile publishes nothing. Never fails the
    /// build: the compiler's outputs are complete either way.
    pub(super) fn finish(self, success: bool) {
        if !success {
            return;
        }
        match staging::publish(
            &self.staging,
            &self.shared,
            &self.lock,
            &self.crate_name,
            &self.seeding.attempted,
        ) {
            Ok(count) => trace(&format!(
                "incremental staging: published {count} session(s)"
            )),
            Err(error) => trace(&format!("shared incremental publish failed: {error}")),
        }
    }
}

pub(super) struct SharedIncremental<'a> {
    build_dir: &'a Path,
    root: &'a Path,
    partition: String,
}

impl SharedIncremental<'_> {
    fn partition(logical_workspace: &Path, compiler: &Path) -> String {
        let mut bytes = PARTITION_SALT.to_vec();
        bytes.extend_from_slice(logical_workspace.as_os_str().as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(compiler.as_os_str().as_bytes());
        Backend::digest(&bytes)[..32].to_owned()
    }

    /// `v2/<partition>` beneath the shared root.
    fn partition_path(&self) -> PathBuf {
        Path::new(LAYOUT).join(&self.partition)
    }

    /// Only plain `<BUILD_DIR>/.../incremental` paths move; anything else
    /// stays, including paths with a component that `cargo-cache-prune` treats
    /// as a source marker.
    fn target(&self, path: &[u8]) -> Option<Move> {
        let path = Path::new(OsStr::from_bytes(path));
        if !path.is_absolute()
            || !self.build_dir.is_absolute()
            || self
                .build_dir
                .components()
                .any(|part| part == Component::ParentDir)
        {
            return None;
        }
        let relative = path.strip_prefix(self.build_dir).ok()?;
        let mut target = self.partition_path();
        let mut last = None;
        for part in relative.components() {
            let Component::Normal(name) = part else {
                return None;
            };
            if SOURCE_MARKERS.iter().any(|marker| name == *marker) {
                return None;
            }
            target.push(name);
            last = Some(name);
        }
        (last? == "incremental").then(|| Move {
            original: path.to_owned(),
            relative: target,
            index: 0,
            prefix: b"",
        })
    }

    fn value(
        &self,
        prefix: &'static [u8],
        value: &[u8],
        index: usize,
        seen: &mut usize,
        moves: &mut Vec<Move>,
    ) -> Option<OsString> {
        let path = value.strip_prefix(b"incremental=")?;
        *seen += 1;
        let moved = Move {
            index,
            prefix,
            ..self.target(path)?
        };
        let target = self.root.join(&moved.relative);
        let rewritten = [prefix, b"incremental=", target.as_os_str().as_bytes()].concat();
        moves.push(moved);
        Some(OsString::from_vec(rewritten))
    }

    /// Rewrites `-C incremental=`, `-Cincremental=`, `--codegen incremental=`
    /// and `--codegen=incremental=`, preserving each spelling. Parsing stops at
    /// `--`, and values of other options are never treated as flags. Repeated
    /// `incremental=` flags return `None`, keeping Cargo's arguments.
    ///
    /// rustc expands `@response-file` arguments anywhere, including after `--`
    /// and in place of an option value, so any argument starting with `@`
    /// keeps Cargo's arguments as well.
    fn rewrite(&self, args: &[OsString]) -> Option<(Vec<OsString>, Vec<Move>)> {
        if args.iter().any(|arg| arg.as_bytes().starts_with(b"@")) {
            return None;
        }
        let mut rewritten = Vec::with_capacity(args.len());
        let mut moves = Vec::new();
        let mut seen = 0;
        let mut index = 0;
        while let Some(arg) = args.get(index) {
            let bytes = arg.as_bytes();
            index += 1;
            if bytes == b"--" {
                rewritten.extend_from_slice(&args[index - 1..]);
                break;
            }
            if matches!(bytes, b"-C" | b"--codegen") {
                rewritten.push(arg.clone());
                if let Some(value) = args.get(index) {
                    index += 1;
                    let rewritten_value = self
                        .value(
                            b"",
                            value.as_bytes(),
                            rewritten.len(),
                            &mut seen,
                            &mut moves,
                        )
                        .unwrap_or_else(|| value.clone());
                    rewritten.push(rewritten_value);
                }
                continue;
            }
            if VALUE_OPTIONS.contains(&bytes) {
                rewritten.push(arg.clone());
                if let Some(value) = args.get(index) {
                    index += 1;
                    rewritten.push(value.clone());
                }
                continue;
            }
            let position = rewritten.len();
            let joined = [b"--codegen=".as_slice(), b"-C"]
                .into_iter()
                .find_map(|prefix| Some((prefix, bytes.strip_prefix(prefix)?)))
                .and_then(|(prefix, value)| {
                    self.value(prefix, value, position, &mut seen, &mut moves)
                });
            rewritten.push(joined.unwrap_or_else(|| arg.clone()));
        }
        (seen <= 1).then_some((rewritten, moves))
    }

    /// Cargo's own directory must lie beneath `BUILD_DIR` without symlinks.
    fn plain_original(&self, original: &Path) -> eyre::Result<()> {
        if resolve_target_directory(self.build_dir)? != self.build_dir {
            bail!("hybrid build directory must be canonical");
        }
        let mut current = self.build_dir.to_path_buf();
        for part in original.strip_prefix(self.build_dir)?.components() {
            current.push(part);
            match current.symlink_metadata() {
                Ok(info) if info.file_type().is_dir() => {}
                Ok(_) => bail!("Cargo's incremental path traverses a symlink or file"),
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    /// Validates and creates the shared directory, its crate lock and a
    /// seeded staging directory for the native compiler, or keeps Cargo's
    /// arguments. Nothing is created outside the validated root.
    fn prepare(&self, args: &[OsString], protected: &[&Path]) -> eyre::Result<Option<Prepared>> {
        let Some((mut rewritten, moves)) = self.rewrite(args) else {
            trace("shared incremental skipped: ambiguous compiler arguments");
            return Ok(None);
        };
        // `rewrite` accepts at most one `incremental=` flag.
        let [moved] = moves.as_slice() else {
            return Ok(None);
        };
        // Units, and the crate lock, are found by crate name.
        let Some(crate_name) = crate_name(args) else {
            trace("shared incremental skipped: missing or unsupported crate name");
            return Ok(None);
        };
        let root = private_root(self.root, false)?;
        if overlaps(self.root, self.build_dir) {
            bail!("shared incremental root overlaps the build directory");
        }
        self.plain_original(&moved.original)?;
        let target = self.root.join(&moved.relative);
        let staging_root = self.root.join(staging::STAGING);
        if protected
            .iter()
            .any(|path| overlaps(&target, path) || overlaps(&staging_root, path))
        {
            bail!("shared incremental directory overlaps the workspace");
        }
        let shared = descend(&root, &moved.relative)?;
        let lock = CrateLock::open(&descend(&root, &self.partition_path())?, &crate_name)?;
        // Every later failure drops `staging`, which deletes it.
        let staging = Staging::create(&root, self.root)?;
        let seeding =
            staging::seed(&staging, &shared, &lock, &crate_name).unwrap_or_else(|error| {
                trace(&format!("shared incremental seeding unavailable: {error}"));
                Seeding::default()
            });
        trace(&format!(
            "incremental staging: seeded {} session(s), {} file(s) reflinked, {} copied",
            seeding.seeded.len(),
            seeding.reflinked,
            seeding.copied
        ));
        rewritten[moved.index] = OsString::from_vec(
            [
                moved.prefix,
                b"incremental=",
                staging.path().as_os_str().as_bytes(),
            ]
            .concat(),
        );
        Ok(Some(Prepared {
            args: rewritten,
            staging,
            shared,
            lock,
            crate_name,
            seeding,
        }))
    }

    /// Store paths separate toolchains. A rustup proxy resolves to one binary,
    /// which rustc tolerates by discarding sessions from another version.
    fn compiler(program: &OsStr) -> eyre::Result<PathBuf> {
        let search = std::env::var_os("PATH").unwrap_or_default();
        Self::compiler_in(program, &search)
    }

    /// Matches `execvp`: the first regular, executable file on `PATH`.
    fn compiler_in(program: &OsStr, search: &OsStr) -> eyre::Result<PathBuf> {
        let path = Path::new(program);
        if path.is_absolute() || path.components().count() > 1 {
            return Ok(fs::canonicalize(path)?);
        }
        let executable = |candidate: &Path| {
            candidate.is_file()
                && CString::new(candidate.as_os_str().as_bytes()).is_ok_and(|name| {
                    // SAFETY: the name is NUL terminated.
                    unsafe { libc::access(name.as_ptr(), libc::X_OK) == 0 }
                })
        };
        let candidate = std::env::split_paths(search)
            .map(|directory| directory.join(path))
            .find(|candidate| executable(candidate))
            .ok_or_else(|| eyre::eyre!("compiler is not on PATH"))?;
        Ok(fs::canonicalize(candidate)?)
    }

    /// Returns the native compiler's staged arguments, or `None` to keep
    /// Cargo's own. Only `session/shared-incremental.json`, together with an
    /// inherited shared lock on its root, authorizes the rewrite.
    pub(super) fn native(
        program: &OsStr,
        args: &[OsString],
        session: &Path,
        build_dir: Option<&Path>,
        workspace: &Path,
        logical_workspace: &Path,
    ) -> Option<Prepared> {
        let attempt = || -> eyre::Result<Option<Prepared>> {
            let Some(root) = authorized_root(session)? else {
                return Ok(None);
            };
            inherited_shared_lock(&root)?;
            let build_dir = build_dir.ok_or_else(|| eyre::eyre!("missing build dir"))?;
            let shared = SharedIncremental {
                build_dir,
                root: &root,
                partition: Self::partition(logical_workspace, &Self::compiler(program)?),
            };
            shared.prepare(args, &[workspace, logical_workspace])
        };
        attempt().unwrap_or_else(|error| {
            trace(&format!("shared incremental unavailable: {error}"));
            None
        })
    }
}

fn overlaps(a: &Path, b: &Path) -> bool {
    a.starts_with(b) || b.starts_with(a)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};
    use std::time::{SystemTime, UNIX_EPOCH};

    const BUILD: &str = "/cache/5f/32f89b6dfd893e";
    const ROOT: &str = "/cache/5f/shared-incremental";

    fn shared(partition: &str) -> SharedIncremental<'static> {
        SharedIncremental {
            build_dir: Path::new(BUILD),
            root: Path::new(ROOT),
            partition: partition.into(),
        }
    }

    pub(super) fn os(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    fn rewritten(args: &[OsString]) -> (Vec<OsString>, Vec<PathBuf>) {
        let (args, moves) = shared("p").rewrite(args).expect("unambiguous arguments");
        let targets = moves
            .into_iter()
            .map(|moved| Path::new(ROOT).join(moved.relative))
            .collect();
        (args, targets)
    }

    pub(super) struct Temp(pub(super) PathBuf);

    impl Temp {
        pub(super) fn new(label: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = PathBuf::from("/tmp").join(format!(
                "dyndrv-shared-incremental-{label}-{}-{unique}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(fs::canonicalize(path).unwrap())
        }

        pub(super) fn private(&self, relative: &str) -> PathBuf {
            let path = self.0.join(relative);
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&path)
                .unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            path
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn rewrites_every_incremental_spelling_and_keeps_other_flags() {
        let others = [
            "-C",
            "opt-level=3",
            "-Ccodegen-units=16",
            "--codegen=debuginfo=2",
            "--out-dir",
            "/cache/5f/32f89b6dfd893e/debug/deps",
        ];
        for (spelling, expected, relative) in [
            (
                vec![
                    "-C",
                    "incremental=/cache/5f/32f89b6dfd893e/debug/incremental",
                ],
                vec![
                    "-C",
                    "incremental=/cache/5f/shared-incremental/v2/p/debug/incremental",
                ],
                "debug/incremental",
            ),
            (
                vec!["-Cincremental=/cache/5f/32f89b6dfd893e/ci-optim/incremental"],
                vec!["-Cincremental=/cache/5f/shared-incremental/v2/p/ci-optim/incremental"],
                "ci-optim/incremental",
            ),
            (
                vec![
                    "--codegen",
                    "incremental=/cache/5f/32f89b6dfd893e/x86_64-unknown-linux-gnu/ci-optim/incremental",
                ],
                vec![
                    "--codegen",
                    "incremental=/cache/5f/shared-incremental/v2/p/x86_64-unknown-linux-gnu/ci-optim/incremental",
                ],
                "x86_64-unknown-linux-gnu/ci-optim/incremental",
            ),
            (
                vec!["--codegen=incremental=/cache/5f/32f89b6dfd893e/release/incremental"],
                vec!["--codegen=incremental=/cache/5f/shared-incremental/v2/p/release/incremental"],
                "release/incremental",
            ),
        ] {
            let args = os(&[&["--crate-name", "demo"], &spelling[..], &others[..]].concat());
            let (args, targets) = rewritten(&args);
            assert_eq!(
                args,
                os(&[&["--crate-name", "demo"], &expected[..], &others[..]].concat())
            );
            assert_eq!(targets, [Path::new(ROOT).join("v2/p").join(relative)]);
        }
    }

    #[test]
    fn leaves_unsafe_or_foreign_incremental_paths_untouched() {
        let untouched = |path: &str| {
            for args in [
                os(&["-C", &format!("incremental={path}")]),
                os(&[&format!("-Cincremental={path}")]),
                os(&["--codegen", &format!("incremental={path}")]),
                os(&[&format!("--codegen=incremental={path}")]),
            ] {
                let (rewritten, targets) = rewritten(&args);
                assert_eq!(rewritten, args, "{path}");
                assert!(targets.is_empty(), "{path}");
            }
        };
        for path in [
            "/elsewhere/debug/incremental",
            "/cache/5f/32f89b6dfd893e-other/debug/incremental",
            "/cache/5f/32f89b6dfd893e/../escape/incremental",
            "/cache/5f/32f89b6dfd893e/debug/../incremental",
            "/cache/5f/32f89b6dfd893e/debug/incremental/..",
            "/cache/5f/32f89b6dfd893e/debug/not-incremental",
            "/cache/5f/32f89b6dfd893e/debug/incremental/child",
            "/cache/5f/32f89b6dfd893e",
            "relative/debug/incremental",
            "",
        ] {
            untouched(path);
        }
        // A `cargo-cache-prune` source marker in any component would stop the
        // pruner from ever reclaiming the shared root.
        for marker in [".git", ".jj", ".hg", ".svn", "Cargo.toml", "Cargo.lock"] {
            assert!(SOURCE_MARKERS.contains(&marker));
            for path in [
                format!("{BUILD}/{marker}/incremental"),
                format!("{BUILD}/debug/{marker}/incremental"),
                format!("{BUILD}/{marker}/debug/incremental"),
                format!("{BUILD}/x86_64-unknown-linux-gnu/{marker}/release/incremental"),
            ] {
                untouched(&path);
            }
        }
        let traversal = SharedIncremental {
            build_dir: Path::new("/cache/5f/../5f/32f89b6dfd893e"),
            root: Path::new(ROOT),
            partition: "p".into(),
        };
        let args = os(&["-Cincremental=/cache/5f/../5f/32f89b6dfd893e/debug/incremental"]);
        assert_eq!(traversal.rewrite(&args).unwrap().0, args);
        // A trailing `-C` without a value is passed through unchanged.
        let dangling = os(&["-C"]);
        assert_eq!(rewritten(&dangling).0, dangling);
    }

    #[test]
    fn positional_and_option_values_are_never_codegen_flags() {
        let flag = "-Cincremental=/cache/5f/32f89b6dfd893e/debug/incremental";
        // Everything after `--` is a positional input file.
        let args = os(&["--crate-name", "demo", "--", flag, "-C", &flag[2..]]);
        assert_eq!(rewritten(&args), (args.clone(), Vec::new()));
        // Values of options with a separate argument are left alone.
        for option in [
            "--cfg",
            "--out-dir",
            "-o",
            "--crate-name",
            "--crate-type",
            "--edition",
            "--emit",
            "--extern",
            "-L",
            "-l",
            "--check-cfg",
            "--remap-path-prefix",
            "--sysroot",
            "--target",
            "--cap-lints",
            "--error-format",
            "--json",
            "--color",
            "-A",
            "-W",
            "-D",
            "-F",
            "-Z",
            "--explain",
            "--print",
            "--diagnostic-width",
        ] {
            let args = os(&[option, flag, "src/lib.rs"]);
            assert_eq!(rewritten(&args), (args.clone(), Vec::new()), "{option}");
            let args = os(&[option, "-C", "src/lib.rs"]);
            assert_eq!(rewritten(&args), (args.clone(), Vec::new()), "{option}");
        }
        // A real flag after an option value is still rewritten.
        let args = os(&["--cfg", "feature=\"x\"", flag]);
        assert_eq!(rewritten(&args).1.len(), 1);
    }

    #[test]
    fn response_files_and_repeated_incremental_flags_keep_cargo_arguments() {
        let flag = "-Cincremental=/cache/5f/32f89b6dfd893e/debug/incremental";
        assert!(shared("p").rewrite(&os(&[flag])).is_some());
        // rustc expands `@file` in every position, so any `@` argument keeps
        // Cargo's arguments: before or after the flag, after `--`, and as the
        // value of an option or of `-C`.
        for args in [
            &["@/tmp/args", flag][..],
            &[flag, "@args"],
            &[flag, "--", "@file"],
            &["--", flag, "@file"],
            &["--cfg", "@file", flag],
            &[flag, "--cfg", "@file"],
            &[flag, "--extern", "@file"],
            &["-C", "@file", flag],
            &["--codegen", "@file", flag],
            &[flag, "-o", "@out"],
        ] {
            assert!(shared("p").rewrite(&os(args)).is_none(), "{args:?}");
        }
        for second in [
            "-Cincremental=/cache/5f/32f89b6dfd893e/release/incremental",
            "-Cincremental=/elsewhere/incremental",
            flag,
        ] {
            assert!(shared("p").rewrite(&os(&[flag, second])).is_none());
            assert!(
                shared("p")
                    .rewrite(&os(&[flag, "-C", &second[2..]]))
                    .is_none()
            );
            assert!(
                shared("p")
                    .rewrite(&os(&["--codegen", &second[2..], flag]))
                    .is_none()
            );
        }
    }

    #[test]
    fn partitions_separate_compilers_workspaces_and_profiles() {
        let workspace = Path::new("/build/cargo-dyndrv/ws");
        let stable = Path::new("/nix/store/aaaa-rustc-1.90.0/bin/rustc");
        let nightly = Path::new("/nix/store/bbbb-rustc-nightly/bin/rustc");
        let a = SharedIncremental::partition(workspace, stable);
        let b = SharedIncremental::partition(workspace, nightly);
        let c = SharedIncremental::partition(Path::new("/tmp/cargo-dyndrv-1000/ws"), stable);
        assert_eq!(a, SharedIncremental::partition(workspace, stable));
        assert_eq!(a.len(), 32);
        assert!(a.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(a, b);
        assert_ne!(a, c);
        // The in-place prototype's unsalted digest names another partition,
        // beneath another directory.
        let mut unsalted = workspace.as_os_str().as_bytes().to_vec();
        unsalted.push(0);
        unsalted.extend_from_slice(stable.as_os_str().as_bytes());
        assert_ne!(a, Backend::digest(&unsalted)[..32]);

        let target = |partition: &str, profile: &str| {
            Path::new(ROOT).join(
                shared(partition)
                    .target(format!("{BUILD}/{profile}/incremental").as_bytes())
                    .unwrap()
                    .relative,
            )
        };
        let debug = target(&a, "debug");
        let optim = target(&a, "ci-optim");
        let cross = target(&a, "x86_64-unknown-linux-gnu/ci-optim");
        assert_ne!(debug, optim);
        assert_ne!(optim, cross);
        assert_ne!(debug, target(&b, "debug"));
        assert_eq!(
            debug,
            Path::new(ROOT)
                .join("v2")
                .join(&a)
                .join("debug/incremental")
        );
        assert_eq!(
            cross,
            Path::new(ROOT)
                .join("v2")
                .join(&a)
                .join("x86_64-unknown-linux-gnu/ci-optim/incremental")
        );
    }

    #[test]
    fn toggle_accepts_common_true_spellings_only() {
        for value in ["1", "true", "TRUE", " yes ", "on"] {
            assert!(enabled(OsStr::new(value)), "{value}");
        }
        for value in ["", "0", "false", "off", "no", "2"] {
            assert!(!enabled(OsStr::new(value)), "{value}");
        }
    }

    #[test]
    fn compiler_resolution_canonicalizes_symlinks() {
        let temp = Temp::new("compiler");
        fs::create_dir_all(temp.0.join("bin")).unwrap();
        let real = temp.0.join("bin/rustc-real");
        fs::write(&real, b"").unwrap();
        symlink(&real, temp.0.join("bin/rustc")).unwrap();
        let resolved = SharedIncremental::compiler(temp.0.join("bin/rustc").as_os_str()).unwrap();
        assert_eq!(resolved, fs::canonicalize(&real).unwrap());
    }

    #[test]
    fn compiler_resolution_skips_non_executable_path_entries() {
        let temp = Temp::new("path");
        for (directory, mode) in [("first", 0o644), ("second", 0o755)] {
            fs::create_dir_all(temp.0.join(directory)).unwrap();
            let rustc = temp.0.join(directory).join("rustc");
            fs::write(&rustc, b"#!/bin/sh\n").unwrap();
            fs::set_permissions(&rustc, fs::Permissions::from_mode(mode)).unwrap();
        }
        // A directory named like the compiler is skipped as well.
        fs::create_dir_all(temp.0.join("zeroth/rustc")).unwrap();
        let search = std::env::join_paths(
            ["zeroth", "missing", "first", "second"].map(|name| temp.0.join(name)),
        )
        .unwrap();
        let resolved = SharedIncremental::compiler_in(OsStr::new("rustc"), &search).unwrap();
        assert_eq!(resolved, temp.0.join("second/rustc"));
        let none = std::env::join_paths([temp.0.join("first")]).unwrap();
        assert!(SharedIncremental::compiler_in(OsStr::new("rustc"), &none).is_err());
    }

    pub(super) struct Wrapper {
        pub(super) temp: Temp,
        pub(super) build: PathBuf,
        pub(super) root: PathBuf,
        pub(super) session: PathBuf,
        pub(super) compiler: PathBuf,
    }

    impl Wrapper {
        pub(super) fn new(label: &str) -> Self {
            let temp = Temp::new(label);
            let build = temp.0.join("cache/5f/32f89b6dfd893e");
            fs::create_dir_all(build.join("debug")).unwrap();
            let root = temp.private("cache/5f/shared-incremental");
            let session = temp.private("state/session-1");
            let compiler = temp.0.join("rustc");
            fs::write(&compiler, b"").unwrap();
            Self {
                temp,
                build,
                root,
                session,
                compiler,
            }
        }

        fn args(&self) -> Vec<OsString> {
            os(&[
                "--crate-name",
                "demo",
                &format!("-Cincremental={}/debug/incremental", self.build.display()),
            ])
        }

        /// The native arguments; the staging directory is deleted again.
        fn native(&self) -> Option<Vec<OsString>> {
            SharedIncremental::native(
                self.compiler.as_os_str(),
                &self.args(),
                &self.session,
                Some(&self.build),
                &self.temp.0.join("ws"),
                Path::new("/build/cargo-dyndrv/ws"),
            )
            .map(|prepared| prepared.args().to_vec())
        }

        pub(super) fn shared(&self, partition: &str) -> SharedIncremental<'_> {
            SharedIncremental {
                build_dir: &self.build,
                root: &self.root,
                partition: partition.into(),
            }
        }

        /// What the launcher holds, and Cargo's children inherit, while the
        /// session is authorized.
        fn lock(&self) -> File {
            let lock = open_lock(&lock_path(&self.root));
            lock.lock_shared().unwrap();
            lock
        }
    }

    fn open_lock(path: &Path) -> File {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .unwrap()
    }

    #[test]
    fn creates_private_directories_beneath_the_validated_root() {
        let wrapper = Wrapper::new("create");
        let prepared = wrapper
            .shared("p")
            .prepare(&wrapper.args(), &[])
            .unwrap()
            .unwrap();
        // The native compiler gets a private staging directory; only the
        // incremental argument changes.
        let staging = prepared.staging.path().to_owned();
        assert_eq!(staging.parent().unwrap(), wrapper.root.join(".staging"));
        let mut expected = wrapper.args();
        expected[2] = OsString::from(format!("-Cincremental={}", staging.display()));
        assert_eq!(prepared.args(), expected);
        for path in [
            "v2",
            "v2/p",
            "v2/p/debug",
            "v2/p/debug/incremental",
            "v2/p/.crate-locks",
            ".staging",
        ] {
            let info = wrapper.root.join(path).symlink_metadata().unwrap();
            assert!(info.is_dir());
            assert_eq!(info.mode() & 0o777, 0o700, "{path}");
        }
        let info = staging.symlink_metadata().unwrap();
        assert!(info.is_dir());
        assert_eq!(info.mode() & 0o777, 0o700);
        let lock = wrapper.root.join("v2/p/.crate-locks/demo.lock");
        let info = lock.symlink_metadata().unwrap();
        assert!(info.is_file());
        assert_eq!((info.mode() & 0o777, info.nlink()), (0o600, 1));
        // Repeating the preparation reuses the shared directories and gets a
        // staging directory of its own.
        let again = wrapper
            .shared("p")
            .prepare(&wrapper.args(), &[])
            .unwrap()
            .unwrap();
        assert_ne!(again.staging.path(), staging);
        drop((prepared, again));
        assert!(!staging.exists());
        assert_eq!(
            fs::read_dir(wrapper.root.join(".staging")).unwrap().count(),
            0
        );
    }

    #[test]
    fn symlinks_beneath_the_root_are_never_traversed() {
        let wrapper = Wrapper::new("symlink");
        let outside = wrapper.temp.0.join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(wrapper.root.join("v2/p")).unwrap();
        symlink(&outside, wrapper.root.join("v2/p/debug")).unwrap();
        assert!(wrapper.shared("p").prepare(&wrapper.args(), &[]).is_err());
        assert!(!outside.join("incremental").exists());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);

        // The wrapper falls back to Cargo's arguments without creating anything.
        authorize(&wrapper.session, &wrapper.root).unwrap();
        let _lock = wrapper.lock();
        let partition = SharedIncremental::partition(
            Path::new("/build/cargo-dyndrv/ws"),
            &fs::canonicalize(&wrapper.compiler).unwrap(),
        );
        fs::create_dir_all(wrapper.root.join("v2").join(&partition)).unwrap();
        symlink(
            &outside,
            wrapper.root.join("v2").join(&partition).join("debug"),
        )
        .unwrap();
        assert_eq!(wrapper.native(), None);
        assert!(!outside.join("incremental").exists());

        // A symlinked root is refused before anything is created beneath it.
        let linked = wrapper.temp.0.join("linked");
        fs::create_dir_all(linked.join("cache/5f")).unwrap();
        symlink(&outside, linked.join("cache/5f/shared-incremental")).unwrap();
        let root = linked.join("cache/5f/shared-incremental");
        let shared = SharedIncremental {
            build_dir: &wrapper.build,
            root: &root,
            partition: "q".into(),
        };
        assert!(shared.prepare(&wrapper.args(), &[]).is_err());
        assert!(private_root(&root, true).is_err());
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
    }

    #[test]
    fn cargo_incremental_path_must_not_traverse_symlinks() {
        let wrapper = Wrapper::new("original");
        let elsewhere = wrapper.temp.0.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::remove_dir(wrapper.build.join("debug")).unwrap();
        symlink(&elsewhere, wrapper.build.join("debug")).unwrap();
        assert!(wrapper.shared("p").prepare(&wrapper.args(), &[]).is_err());
        assert!(!wrapper.root.join("v2/p").exists());
    }

    #[test]
    fn open_or_shared_roots_are_refused() {
        let wrapper = Wrapper::new("mode");
        fs::set_permissions(&wrapper.root, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(wrapper.shared("p").prepare(&wrapper.args(), &[]).is_err());
        assert!(!wrapper.root.join("v2/p").exists());
        // A root inside a protected directory is refused as well.
        fs::set_permissions(&wrapper.root, fs::Permissions::from_mode(0o700)).unwrap();
        let protected = wrapper.root.join("v2/p");
        assert!(
            wrapper
                .shared("p")
                .prepare(&wrapper.args(), &[&protected])
                .is_err()
        );
    }

    #[test]
    fn only_the_session_authorization_enables_sharing() {
        let wrapper = Wrapper::new("authorization");
        let lock_file = lock_path(&wrapper.root);
        // Without the authorization file nothing is rewritten, whatever the
        // environment says (see `injected_environment_root_is_ignored`), even
        // while the launcher's lock is held.
        let lock = wrapper.lock();
        assert_eq!(wrapper.native(), None);
        drop(lock);
        authorize(&wrapper.session, &wrapper.root).unwrap();
        // A valid authorization without the launcher's lock is ignored: the
        // session may have been injected through `cargo::rustc-env`.
        assert_eq!(wrapper.native(), None);
        // An open but unlocked descriptor on the lock does not count.
        let unlocked = open_lock(&lock_file);
        assert_eq!(wrapper.native(), None);
        // Neither does a shared lock on a different file.
        let other = open_lock(&wrapper.temp.0.join("other.lock"));
        other.lock_shared().unwrap();
        assert_eq!(wrapper.native(), None);
        drop(other);
        // Nor an exclusive lock, which the launcher never takes.
        unlocked.lock().unwrap();
        assert_eq!(wrapper.native(), None);
        unlocked.unlock().unwrap();
        assert!(!wrapper.root.join("v2/p").exists());
        assert_eq!(fs::read_dir(&wrapper.root).unwrap().count(), 0);
        drop(unlocked);
        // The launcher's `LOCK_SH` descriptor authorizes the session.
        let lock = wrapper.lock();
        let args = wrapper.native().expect("authorized session");
        assert!(
            args[2]
                .as_bytes()
                .starts_with(format!("-Cincremental={}/", wrapper.root.display()).as_bytes())
        );
        drop(lock);
        assert_eq!(wrapper.native(), None);
        // A lock file that is not a single-link regular file is refused.
        let _lock = wrapper.lock();
        fs::hard_link(&lock_file, wrapper.temp.0.join("lock-alias")).unwrap();
        assert_eq!(wrapper.native(), None);
        fs::remove_file(wrapper.temp.0.join("lock-alias")).unwrap();
        assert!(wrapper.native().is_some());
        // An existing authorization is never replaced.
        assert!(authorize(&wrapper.session, &wrapper.root).is_err());
    }

    #[test]
    fn tampered_authorization_files_are_ignored() {
        let wrapper = Wrapper::new("tampered");
        // The launcher's lock is held, so only the tampering is refused.
        let _lock = wrapper.lock();
        let file = wrapper.session.join(AUTHORIZATION);
        let body = serde_json::to_vec(&Authorization {
            root: wrapper.root.clone(),
        })
        .unwrap();
        // Symlinked authorization.
        let elsewhere = wrapper.temp.0.join("elsewhere.json");
        fs::write(&elsewhere, &body).unwrap();
        fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&elsewhere, &file).unwrap();
        assert_eq!(wrapper.native(), None);
        // Hard-linked authorization.
        fs::remove_file(&file).unwrap();
        fs::hard_link(&elsewhere, &file).unwrap();
        assert_eq!(wrapper.native(), None);
        // World-readable authorization.
        fs::remove_file(&file).unwrap();
        fs::write(&file, &body).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(wrapper.native(), None);
        // A root that is not a private shared-incremental directory.
        fs::remove_file(&file).unwrap();
        let other = wrapper.temp.private("other");
        authorize(&wrapper.session, &other).unwrap();
        assert_eq!(wrapper.native(), None);
        assert_eq!(fs::read_dir(&other).unwrap().count(), 0);
        // A session directory that is not private.
        fs::remove_file(&file).unwrap();
        authorize(&wrapper.session, &wrapper.root).unwrap();
        fs::set_permissions(&wrapper.session, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(wrapper.native(), None);
        assert!(!wrapper.root.join("v2/p").exists());
    }

    /// Runs the wrapper logic for `session` in a fresh child process, which
    /// inherits no descriptor unless `inherit` is given; that one has
    /// close-on-exec cleared, as the launcher does for its locks. `stdin`, if
    /// given, becomes the child's standard input.
    fn wrapper_child(
        wrapper: &Wrapper,
        session: &Path,
        expect_shared: bool,
        inherit: Option<&File>,
        stdin: Option<&File>,
    ) {
        use std::os::unix::process::CommandExt;
        let name = module_path!()
            .split_once("::")
            .map_or(module_path!(), |(_, rest)| rest);
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                &format!("{name}::wrapper_child_process"),
                "--include-ignored",
                "--test-threads=1",
            ])
            .env("CARGO_DYNDRV_HYBRID_SHARED_INCREMENTAL_ROOT", &wrapper.root)
            .env("CARGO_DYNDRV_HYBRID_SESSION", session)
            .env("CARGO_DYNDRV_TEST_SHARED_INCREMENTAL", &wrapper.temp.0)
            .env(
                "CARGO_DYNDRV_TEST_EXPECT",
                if expect_shared { "shared" } else { "private" },
            );
        if let Some(stdin) = stdin {
            command.stdin(stdin.try_clone().unwrap());
        }
        if let Some(lock) = inherit {
            let fd = lock.as_raw_fd();
            // SAFETY: the descriptor stays open in the parent through spawn,
            // and the callback only calls fcntl after fork.
            unsafe {
                command.pre_exec(move || {
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        assert!(command.status().unwrap().success());
    }

    /// Build scripts can set `CARGO_DYNDRV_HYBRID_SHARED_INCREMENTAL_ROOT`
    /// through `cargo::rustc-env`. Run the wrapper logic in a child process
    /// that has it set to an otherwise valid root.
    #[test]
    fn injected_environment_root_is_ignored() {
        let wrapper = Wrapper::new("environment");
        let lock = wrapper.lock();
        wrapper_child(&wrapper, &wrapper.session, false, Some(&lock), None);
        assert_eq!(fs::read_dir(&wrapper.root).unwrap().count(), 0);
    }

    /// A build script can also point `CARGO_DYNDRV_HYBRID_SESSION` at a session
    /// that another launcher authorized, or at a forged one. Neither gives the
    /// compiler the current launcher's lock descriptor, so sharing stays off;
    /// inheriting the launcher's `LOCK_SH` descriptor through exec enables it.
    #[test]
    fn sessions_require_the_launchers_inherited_lock() {
        let wrapper = Wrapper::new("inherited");
        authorize(&wrapper.session, &wrapper.root).unwrap();
        // Another launcher holds the shared lock, but this process did not
        // inherit it.
        let lock = wrapper.lock();
        wrapper_child(&wrapper, &wrapper.session, false, None, None);
        assert_eq!(fs::read_dir(&wrapper.root).unwrap().count(), 0);
        // An inherited descriptor without a lock does not authorize either.
        let unlocked = open_lock(&lock_path(&wrapper.root));
        wrapper_child(&wrapper, &wrapper.session, false, Some(&unlocked), None);
        assert_eq!(fs::read_dir(&wrapper.root).unwrap().count(), 0);
        // Nor does the launcher's locked descriptor redirected onto a standard
        // stream, which the launcher never strips from Cargo.
        wrapper_child(&wrapper, &wrapper.session, false, None, Some(&lock));
        assert_eq!(fs::read_dir(&wrapper.root).unwrap().count(), 0);
        // The launcher's own descriptor, inherited through exec, does.
        wrapper_child(&wrapper, &wrapper.session, true, Some(&lock), None);
        // The layout directory, and the staging parent that the child emptied
        // again.
        assert_eq!(fs::read_dir(&wrapper.root).unwrap().count(), 2);
        assert_eq!(
            fs::read_dir(wrapper.root.join(".staging")).unwrap().count(),
            0
        );
    }

    #[test]
    #[ignore = "run by wrapper_child"]
    fn wrapper_child_process() {
        let Some(temp) = std::env::var_os("CARGO_DYNDRV_TEST_SHARED_INCREMENTAL") else {
            return;
        };
        let temp = PathBuf::from(temp);
        let session = PathBuf::from(std::env::var_os("CARGO_DYNDRV_HYBRID_SESSION").unwrap());
        let expect_shared = std::env::var_os("CARGO_DYNDRV_TEST_EXPECT").unwrap() == "shared";
        let build = temp.join("cache/5f/32f89b6dfd893e");
        let args = os(&[
            "--crate-name",
            "demo",
            &format!("-Cincremental={}/debug/incremental", build.display()),
        ]);
        let native = SharedIncremental::native(
            temp.join("rustc").as_os_str(),
            &args,
            &session,
            Some(&build),
            &temp.join("ws"),
            Path::new("/build/cargo-dyndrv/ws"),
        );
        assert_eq!(
            native.is_some(),
            expect_shared,
            "{:?}",
            native.map(|n| n.args)
        );
    }

    #[test]
    fn only_shared_flocks_on_the_lock_inode_count() {
        let line = |rest: &str| format!("pos:\t0\nflags:\t02100002\nmnt_id:\t66\nino:\t42\n{rest}");
        assert!(shared_flock_in_fdinfo(
            &line("lock:\t1: FLOCK  ADVISORY  READ 2718204 00:20:42 0 EOF\n"),
            42
        ));
        for fdinfo in [
            line(""),
            line("lock:\t1: FLOCK  ADVISORY  WRITE 2718204 00:20:42 0 EOF\n"),
            line("lock:\t1: POSIX  ADVISORY  READ 2718204 00:20:42 0 EOF\n"),
            line("lock:\t1: FLOCK  ADVISORY  READ 2718204 00:20:43 0 EOF\n"),
            line("lock:\t1: OFDLCK ADVISORY  READ -1 00:20:42 0 EOF\n"),
            "flags:\t02\nFLOCK ADVISORY READ 1 00:20:42 0 EOF\n".to_owned(),
        ] {
            assert!(!shared_flock_in_fdinfo(&fdinfo, 42), "{fdinfo}");
        }
    }
}
