//! Establish stable source paths without staging the working tree.
use super::{Session, builder, hybrid};
use crate::source::{CARGO_CONFIG_NAMES, cargo_config_has_environment, resolve_target_directory};
use color_eyre::eyre::{self, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io,
    os::fd::{AsRawFd, RawFd},
    os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Layout {
    physical_workspace: PathBuf,
    stage: PathBuf,
    logical: PathBuf,
    vendor_config: PathBuf,
    cargo: PathBuf,
    #[serde(default)]
    packages: Vec<Binding>,
    #[serde(default)]
    physical_target: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Binding {
    source: PathBuf,
    target: PathBuf,
}

#[derive(Deserialize)]
struct Workspace {
    workspace_root: PathBuf,
    build_directory: PathBuf,
    packages: Vec<Package>,
}

fn cargo_home_dir(cwd: &Path, environment: &BTreeMap<OsString, OsString>) -> Option<PathBuf> {
    environment
        .get(OsStr::new("CARGO_HOME"))
        .filter(|value| !value.is_empty())
        .map(|path| cwd.join(path))
        .or_else(|| {
            environment
                .get(OsStr::new("HOME"))
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".cargo"))
        })
        .or_else(|| env::home_dir().map(|home| home.join(".cargo")))
}

fn cli_config_args(program: &OsStr, args: &[OsString]) -> Result<Vec<OsString>, ()> {
    if !matches!(
        Path::new(program).file_name().and_then(OsStr::to_str),
        Some("cargo" | "cargo-nextest")
    ) {
        return Ok(Vec::new());
    }
    let mut configs = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            break;
        }
        if arg == "--config" {
            let value = iter.next().ok_or(())?;
            configs.push(value.clone());
        } else if let Some(value) = arg.as_os_str().as_bytes().strip_prefix(b"--config=") {
            configs.push(OsStr::from_bytes(value).to_owned());
        }
    }
    Ok(configs)
}

impl Workspace {
    fn discover(
        cargo: &Path,
        workspace: &Path,
        target: &Path,
        vendor_config: Option<&Path>,
        cli_configs: &[OsString],
        environment: &BTreeMap<OsString, OsString>,
    ) -> eyre::Result<Self> {
        let mut command = Command::new(cargo);
        command.args(["metadata", "--format-version=1", "--no-deps", "--offline"]);
        let has_vendor = vendor_config.is_some_and(|vc| {
            let expected = workspace.join(vc);
            cli_configs
                .iter()
                .any(|cfg| workspace.join(Path::new(cfg)) == expected)
        });
        if let Some(config) = vendor_config
            && !has_vendor
        {
            command.arg("--config").arg(config);
        }
        for config in cli_configs {
            command.arg("--config").arg(config);
        }
        let output = command
            .env_clear()
            .envs(environment)
            .env("CARGO_TARGET_DIR", target)
            .current_dir(workspace)
            .output()?;
        if !output.status.success() {
            bail!(
                "Cargo could not locate its build directory: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(serde_json::from_slice(&output.stdout)?)
    }
}

#[derive(Deserialize)]
struct Package {
    manifest_path: PathBuf,
}

#[derive(Deserialize, Serialize)]
struct BuildDirectory {
    cargo: PathBuf,
    template: Option<OsString>,
    #[serde(default)]
    cli_configs: Vec<OsString>,
    signatures: BTreeMap<PathBuf, Option<[i128; 7]>>,
    build_directory: PathBuf,
}

impl BuildDirectory {
    fn signature(path: &Path) -> Option<[i128; 7]> {
        let info = fs::metadata(path).ok()?;
        Some([
            info.dev().into(),
            info.ino().into(),
            info.size().into(),
            info.mtime().into(),
            info.mtime_nsec().into(),
            info.ctime().into(),
            info.ctime_nsec().into(),
        ])
    }

    fn parse_build_dir_toml(bytes: &[u8]) -> Result<Option<OsString>, ()> {
        let text = std::str::from_utf8(bytes).map_err(|_| ())?;
        let table: toml::Table = text.parse().map_err(|_| ())?;
        if table.contains_key("include") {
            return Err(());
        }
        let Some(build) = table.get("build") else {
            return Ok(None);
        };
        let build_table = build.as_table().ok_or(())?;
        let Some(value) = build_table.get("build-dir") else {
            return Ok(None);
        };
        value
            .as_str()
            .map(|dir| Some(OsString::from(dir)))
            .ok_or(())
    }

    fn configured_template(
        workspace: &Path,
        environment: &BTreeMap<OsString, OsString>,
        cli_configs: Option<&[OsString]>,
    ) -> Option<OsString> {
        let cli_configs = cli_configs?;
        if environment.contains_key(OsStr::new("CARGO_INCLUDE")) {
            return None;
        }
        for config in cli_configs.iter().rev() {
            let candidate = workspace.join(Path::new(config));
            let bytes = if candidate.is_file() {
                fs::read(&candidate).ok()?
            } else {
                config.as_bytes().to_vec()
            };
            match Self::parse_build_dir_toml(&bytes) {
                Err(()) => return None,
                Ok(Some(value)) => return Some(value),
                Ok(None) => {}
            }
        }
        if let Some(value) = environment.get(OsStr::new("CARGO_BUILD_BUILD_DIR")) {
            return Some(value.clone());
        }
        let mut visited = BTreeSet::new();
        let directories = workspace
            .ancestors()
            .map(|root| root.join(".cargo"))
            .chain(cargo_home_dir(workspace, environment));
        for directory in directories {
            if !visited.insert(directory.clone()) {
                continue;
            }
            // Cargo prefers `.cargo/config` and ignores `config.toml` in the
            // same directory when both exist.
            let chosen = if directory.join("config").symlink_metadata().is_ok() {
                Some(directory.join("config"))
            } else if directory.join("config.toml").symlink_metadata().is_ok() {
                Some(directory.join("config.toml"))
            } else {
                None
            };
            if let Some(path) = chosen {
                let bytes = fs::read(&path).ok()?;
                match Self::parse_build_dir_toml(&bytes) {
                    Err(()) => return None,
                    Ok(Some(value)) => return Some(value),
                    Ok(None) => {}
                }
            }
        }
        None
    }

    fn read(
        layout: &Layout,
        workspace: &Path,
        target: &Path,
        environment: &BTreeMap<OsString, OsString>,
        program: &OsStr,
        args: &[OsString],
    ) -> eyre::Result<Self> {
        let cache = layout.logical.join("build-directory.json");
        let parsed_cli = cli_config_args(program, args);
        let template =
            Self::configured_template(workspace, environment, parsed_cli.as_deref().ok());
        let cli_configs = parsed_cli.unwrap_or_default();
        if let Ok(bytes) = fs::read(&cache)
            && let Ok(saved) = serde_json::from_slice::<Self>(&bytes)
            && saved.cargo == layout.cargo
            && saved.template == template
            && saved.cli_configs == cli_configs
            && saved
                .signatures
                .iter()
                .all(|(path, stamp)| Self::signature(path) == *stamp)
        {
            return Ok(saved);
        }
        let metadata = Workspace::discover(
            &layout.cargo,
            workspace,
            target,
            Some(&layout.vendor_config),
            &cli_configs,
            environment,
        )?;
        if metadata.workspace_root != workspace {
            bail!("hybrid launcher requires the Cargo workspace root");
        }
        let mut files = vec![
            workspace.join("Cargo.toml"),
            workspace.join("Cargo.lock"),
            layout.vendor_config.clone(),
        ];
        if let Some(home) = cargo_home_dir(workspace, environment) {
            files.extend([home.join("config"), home.join("config.toml")]);
        }
        for root in workspace.ancestors() {
            files.extend([root.join(".cargo/config"), root.join(".cargo/config.toml")]);
        }
        for config in &cli_configs {
            let candidate = workspace.join(Path::new(config));
            if candidate.symlink_metadata().is_ok() {
                files.push(candidate);
            }
        }
        for package in metadata.packages {
            if let Some(directory) = package.manifest_path.parent() {
                files.push(directory.to_path_buf());
            }
            files.push(package.manifest_path);
        }
        let saved = Self {
            cargo: layout.cargo.clone(),
            template,
            cli_configs,
            signatures: files
                .into_iter()
                .map(|path| {
                    let stamp = Self::signature(&path);
                    (path, stamp)
                })
                .collect(),
            build_directory: metadata.build_directory,
        };
        let temporary = cache.with_extension(format!("{}.tmp", std::process::id()));
        fs::write(&temporary, serde_json::to_vec(&saved)?)?;
        fs::rename(temporary, cache)?;
        Ok(saved)
    }

    fn physical(&self, layout: &Layout, target: &Path) -> eyre::Result<PathBuf> {
        if self.build_directory == target {
            return Ok(layout.physical_target());
        }
        if self.build_directory.starts_with(&layout.logical) {
            return Ok(layout.stage.join("build"));
        }
        let parent = self
            .build_directory
            .parent()
            .ok_or_else(|| eyre::eyre!("invalid Cargo build directory"))?;
        // Cargo computes the logical path with its own template expansion. Keep
        // the configured template and put the physical intermediates beside it.
        if self
            .template
            .as_deref()
            .is_some_and(|value| value.to_string_lossy().ends_with("/{workspace-path-hash}"))
        {
            use harmonia_utils_hash::{Algorithm::SHA256, HashFormat};
            let name = SHA256.digest(layout.physical_workspace.as_os_str().as_bytes());
            let physical = parent.join(format!("hybrid-{}", name.as_base16().as_bare()));
            if resolve_target_directory(&physical)? != physical
                || physical.starts_with(&layout.physical_workspace)
                || layout.physical_workspace.starts_with(&physical)
            {
                bail!("hybrid build directory must be canonical and separate from the workspace");
            }
            Ok(physical)
        } else {
            bail!("hybrid mode requires a workspace-specific Cargo build-dir template");
        }
    }

    /// Rustc's incremental state may be shared by every worktree of one user
    /// when Cargo's intermediates live in an external `hybrid-<hash>` directory.
    /// The root sits beside those directories, so `hybrid-clean` of one
    /// worktree never removes it.
    fn shared_incremental(&self, layout: &Layout, physical: &Path) -> eyre::Result<PathBuf> {
        let root = shared_incremental_sibling(physical)
            .filter(|_| self.build_directory.parent() == physical.parent())
            .ok_or_else(|| {
                eyre::eyre!("shared incremental state requires an external hybrid build-dir")
            })?;
        if resolve_target_directory(&root)? != root {
            bail!("shared incremental root must be canonical");
        }
        for other in [
            &layout.physical_workspace,
            &layout.logical,
            &layout.stage,
            physical,
            &self.build_directory,
            &layout.physical_target(),
        ] {
            if paths_overlap(&root, other) {
                bail!(
                    "shared incremental root must be separate from the workspace, build and target directories"
                );
            }
        }
        Ok(root)
    }

    #[cfg(target_os = "linux")]
    fn bind(&self, physical: &Path, target: &Path) -> eyre::Result<()> {
        if self.build_directory != target {
            fs::create_dir_all(physical)?;
            fs::create_dir_all(&self.build_directory)?;
            source_wrap::overlay::bind_directory(physical, &self.build_directory)?;
        }
        Ok(())
    }
}

impl Layout {
    fn physical_target(&self) -> PathBuf {
        self.physical_target
            .clone()
            .unwrap_or_else(|| self.stage.join("target"))
    }

    #[cfg(target_os = "linux")]
    fn mount(
        &self,
        environment: &BTreeMap<OsString, OsString>,
        program: &OsStr,
        args: &[OsString],
        shared_incremental: bool,
    ) -> eyre::Result<Mounted> {
        for path in [&self.physical_workspace, &self.stage, &self.logical] {
            if !path.is_absolute() || path.canonicalize()? != *path {
                bail!("hybrid mounts require canonical paths");
            }
        }
        source_wrap::overlay::private_namespace()?;
        source_wrap::overlay::bind_directory(&self.stage, &self.logical)?;
        let workspace = self.logical.join("ws");
        source_wrap::overlay::bind_directory(&self.physical_workspace, &workspace)?;
        for package in &self.packages {
            if !package.source.starts_with("/nix/store")
                || !package.target.starts_with(self.logical.join("vendor"))
            {
                bail!("invalid hybrid vendor mount");
            }
            source_wrap::overlay::bind_directory(&package.source, &package.target)?;
        }
        let target = self.logical.join("target");
        let build = BuildDirectory::read(self, &workspace, &target, environment, program, args)?;
        let physical = build.physical(self, &target)?;
        let physical_target = self.physical_target();
        let (locks, shared) = self.lock_mounted_outputs(&build, &physical, shared_incremental)?;
        fs::create_dir_all(&physical_target)?;
        fs::create_dir_all(self.stage.join("target"))?;
        if physical_target != self.stage.join("target") {
            source_wrap::overlay::bind_directory(&physical_target, &target)?;
        }
        build.bind(&physical, &target)?;
        Ok(Mounted {
            build,
            physical,
            shared_incremental: shared,
            locks,
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn mount(
        &self,
        _environment: &BTreeMap<OsString, OsString>,
        _program: &OsStr,
        _args: &[OsString],
        _shared_incremental: bool,
    ) -> eyre::Result<Mounted> {
        bail!("hybrid workspace mounts require Linux")
    }

    /// Validates the physical target, takes the shared output locks and, when
    /// requested, the shared incremental root. A target overlapping the
    /// sibling shared incremental root or its lock is refused before any lock
    /// or directory is created, whether or not sharing is enabled: Cargo would
    /// otherwise write into the shared root without holding its lock.
    fn lock_mounted_outputs(
        &self,
        build: &BuildDirectory,
        physical: &Path,
        shared_incremental: bool,
    ) -> eyre::Result<(Vec<File>, Option<PathBuf>)> {
        let target = self.physical_target();
        self.validate_target(&target)?;
        refuse_shared_incremental_overlap(&target, physical, "hybrid mounts refuse to write")?;
        let mut locks = self.lock_outputs(physical, LockMode::Shared)?;
        // Sharing is an optimization. Unsuitable layouts keep private state.
        let shared = shared_incremental
            .then(|| self.shared_incremental_state(build, physical))
            .flatten()
            .map(|(root, lock)| {
                locks.push(lock);
                root
            });
        Ok((locks, shared))
    }

    fn validate_target(&self, target: &Path) -> eyre::Result<()> {
        if resolve_target_directory(target)? != target
            || self.physical_workspace.starts_with(target)
        {
            bail!("hybrid target must be canonical and cannot contain the workspace");
        }
        Ok(())
    }

    fn lock_path(path: &Path) -> PathBuf {
        let mut name = path.as_os_str().to_owned();
        name.push(".dyndrv.lock");
        name.into()
    }

    /// Locks are taken in path order.
    fn lock_outputs(&self, build: &Path, mode: LockMode) -> eyre::Result<Vec<File>> {
        let mut paths = vec![
            resolve_target_directory(build)?,
            resolve_target_directory(&self.physical_target())?,
        ];
        paths.sort();
        paths.dedup();
        let mut locks = Vec::new();
        for path in &paths {
            // The lock is adjacent to the physical directory and survives
            // clean. Distinct states or policies can share those intermediates.
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let lock = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW)
                .open(Self::lock_path(path))?;
            match mode {
                LockMode::Shared => lock.lock_shared()?,
                LockMode::Exclusive => lock.lock()?,
            }
            locks.push(lock);
        }
        Ok(locks)
    }

    /// Validates, locks and creates the shared incremental root, or returns
    /// `None` after a warning so the build keeps private incremental state.
    /// The lock is taken after the required output locks and never waits, so
    /// it cannot invert their order.
    fn shared_incremental_state(
        &self,
        build: &BuildDirectory,
        physical: &Path,
    ) -> Option<(PathBuf, File)> {
        let attempt = || -> eyre::Result<(PathBuf, File)> {
            let root = build.shared_incremental(self, physical)?;
            let lock = shared_lock(&Self::lock_path(&root))?;
            hybrid::shared_incremental_root(&root, true)?;
            Ok((root, lock))
        };
        attempt().inspect_err(shared_incremental_disabled).ok()
    }
}

/// `LOCK_SH | LOCK_NB` on a private regular lock file. An exclusive holder (a
/// cache pruner) makes this build use private incremental state instead.
fn shared_lock(path: &Path) -> eyre::Result<File> {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    let info = lock.metadata()?;
    // SAFETY: geteuid takes no arguments and has no memory effects.
    if !info.file_type().is_file() || info.uid() != unsafe { libc::geteuid() } || info.nlink() != 1
    {
        bail!("shared incremental lock must be an owned regular file with one link");
    }
    match lock.try_lock_shared() {
        Ok(()) => Ok(lock),
        Err(fs::TryLockError::WouldBlock) => bail!("shared incremental state is being pruned"),
        Err(fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

/// `<bucket>/shared-incremental` for an external `<bucket>/hybrid-<64hex>`.
fn shared_incremental_sibling(physical: &Path) -> Option<PathBuf> {
    let external = physical
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(|name| name.strip_prefix("hybrid-"))
        .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()));
    external
        .then(|| physical.parent())
        .flatten()
        .map(|parent| parent.join(hybrid::SHARED_INCREMENTAL_ROOT_NAME))
}

/// Refuses a target or physical build dir that overlaps the shared
/// incremental root beside an external `hybrid-<64hex>` build dir, or its
/// lock. This holds whether or not `CARGO_DYNDRV_SHARED_INCREMENTAL` is set.
fn refuse_shared_incremental_overlap(
    target: &Path,
    physical: &Path,
    action: &str,
) -> eyre::Result<()> {
    let Some(shared) = shared_incremental_sibling(physical) else {
        return Ok(());
    };
    for protected in [Layout::lock_path(&shared), shared] {
        if paths_overlap(target, &protected) || paths_overlap(physical, &protected) {
            bail!(
                "{action} shared incremental state at {}",
                protected.display()
            );
        }
    }
    Ok(())
}

/// Whether `candidate` overlaps `protected` in either direction, lexically or
/// after resolving symlinks. An unresolvable `candidate` or parent of
/// `protected` counts as overlapping. `protected` occupies its own directory
/// entry and whatever that entry resolves to; a dangling symlink occupies the
/// entry and the path it would name once created, so it does not block an
/// unrelated `candidate`. Symlink cycles count as overlapping.
fn paths_overlap(candidate: &Path, protected: &Path) -> bool {
    let overlap = |a: &Path, b: &Path| a.starts_with(b) || b.starts_with(a);
    if overlap(candidate, protected) {
        return true;
    }
    let (Some(parent), Some(name)) = (protected.parent(), protected.file_name()) else {
        return true;
    };
    let (Ok(candidate), Ok(parent)) = (
        resolve_target_directory(candidate),
        resolve_target_directory(parent),
    ) else {
        return true;
    };
    let entry = parent.join(name);
    if overlap(&candidate, &entry) {
        return true;
    }
    match resolve_target_directory(&entry) {
        Ok(resolved) => overlap(&candidate, &resolved),
        Err(_) => match fs::symlink_metadata(&entry) {
            Ok(info) if info.file_type().is_symlink() => {
                resolve_dangling(&entry).is_none_or(|resolved| overlap(&candidate, &resolved))
            }
            _ => true,
        },
    }
}

/// Resolves an absolute path like `resolve_target_directory`, but follows
/// dangling symlinks to the path they name instead of failing. Returns `None`
/// after 40 symlinks (a cycle) or on an I/O error other than a missing entry.
fn resolve_dangling(path: &Path) -> Option<PathBuf> {
    use std::path::Component;
    // Pending components, last first. Normal components never equal "/" or
    // "..", so those spell the root and parent directory.
    fn push(pending: &mut Vec<OsString>, path: &Path) {
        let start = pending.len();
        for part in path.components() {
            pending.push(match part {
                Component::RootDir => "/".into(),
                Component::ParentDir => "..".into(),
                Component::Normal(name) => name.to_owned(),
                Component::CurDir | Component::Prefix(_) => continue,
            });
        }
        pending[start..].reverse();
    }
    if !path.is_absolute() {
        return None;
    }
    let mut pending = Vec::new();
    push(&mut pending, path);
    let mut resolved = PathBuf::new();
    let mut links = 0;
    while let Some(part) = pending.pop() {
        if part == "/" {
            resolved = PathBuf::from("/");
        } else if part == ".." {
            resolved.pop();
        } else {
            resolved.push(&part);
            match fs::symlink_metadata(&resolved) {
                Ok(info) if info.file_type().is_symlink() => {
                    links += 1;
                    if links > 40 {
                        return None;
                    }
                    let link = fs::read_link(&resolved).ok()?;
                    resolved.pop();
                    push(&mut pending, &link);
                }
                Ok(_) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) => {}
                Err(_) => return None,
            }
        }
    }
    Some(resolved)
}

#[derive(Clone, Copy)]
enum LockMode {
    Shared,
    Exclusive,
}

struct Mounted {
    build: BuildDirectory,
    physical: PathBuf,
    shared_incremental: Option<PathBuf>,
    locks: Vec<File>,
}

/// Makes Cargo inherit this launcher's `locks` and no lock descriptor this
/// launcher inherited itself.
///
/// A surviving Cargo process must keep the locks if the launcher is
/// interrupted, so only the child clears close-on-exec on its copies. An
/// outer launcher's inherited lock descriptors are closed on exec instead: a
/// nested launcher with sharing off or another root must not hand Cargo a
/// shared lock that would let an injected session reuse the outer
/// authorization. This launcher's own copies stay open, so the outer locks
/// remain held until it exits.
fn pass_only_own_locks(command: &mut Command, locks: &[File]) -> io::Result<()> {
    let own: Vec<_> = locks.iter().map(AsRawFd::as_raw_fd).collect();
    let inherited = inherited_lock_descriptors(&own)?;
    if own.is_empty() && inherited.is_empty() {
        return Ok(());
    }
    // SAFETY: the descriptors remain owned by locks through spawn, and the
    // callback uses only fcntl and errno after fork.
    unsafe {
        command.pre_exec(move || {
            for &fd in &own {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            // A descriptor closed since the scan (EBADF) cannot leak.
            for &fd in &inherited {
                if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
                    let error = io::Error::last_os_error();
                    if error.raw_os_error() != Some(libc::EBADF) {
                        return Err(error);
                    }
                }
            }
            Ok(())
        });
    }
    Ok(())
}

/// Open descriptors above the standard streams and outside `own` that survive
/// exec and name a `.dyndrv.lock` file, such as those an outer launcher passed
/// to Cargo.
///
/// Only launcher lock files are matched. Standard streams and other flocked
/// files (a redirected, locked stdout or a user's own `flock`) belong to
/// whoever started Cargo and pass through untouched. That cannot leak an outer
/// authorization: `shared_incremental::inherited_shared_lock` only accepts a
/// descriptor above the standard streams on `<root>.dyndrv.lock`, a
/// single-link regular file, and every such descriptor is matched here.
fn inherited_lock_descriptors(own: &[RawFd]) -> io::Result<Vec<RawFd>> {
    inherited_lock_descriptors_in(Path::new("/proc/self/fd"), own)
}

/// [`inherited_lock_descriptors`] through the descriptor directory `proc`.
/// Without procfs there is nothing to strip, and nothing to inherit either:
/// the wrapper keeps shared incremental state off when it cannot read
/// `/proc/self/fd`.
fn inherited_lock_descriptors_in(proc: &Path, own: &[RawFd]) -> io::Result<Vec<RawFd>> {
    let listing = match fs::read_dir(proc) {
        Ok(listing) => listing,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let descriptors: Vec<RawFd> = listing
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .collect();
    Ok(descriptors
        .into_iter()
        .filter(|&fd| fd > libc::STDERR_FILENO && !own.contains(&fd))
        .filter(|&fd| {
            // SAFETY: F_GETFD only reads descriptor flags; a descriptor closed
            // since the listing (the listing's own) fails with EBADF.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            flags >= 0 && flags & libc::FD_CLOEXEC == 0
        })
        .filter(|fd| {
            fs::read_link(proc.join(fd.to_string())).is_ok_and(|target| {
                let target = target.as_os_str().as_bytes();
                let target = target.strip_suffix(b" (deleted)").unwrap_or(target);
                target.ends_with(b".dyndrv.lock")
            })
        })
        .collect())
}

fn shared_incremental_disabled(error: &eyre::Report) {
    let message = format!("cargo-dyndrv: shared incremental state disabled: {error}");
    hybrid::trace(&message);
    eprintln!("{message}");
}

pub(super) fn clean(arguments: &[OsString]) -> eyre::Result<()> {
    let [layout] = arguments else {
        bail!("usage: cargo-dyndrv hybrid-clean LAYOUT");
    };
    let layout: Layout = serde_json::from_slice(&fs::read(layout)?)?;
    clean_outputs(&layout)?;
    hybrid::prune_state()
}

/// Removes this worktree's private intermediates and target. Shared rustc
/// incremental state belongs to every worktree and is left for cache pruning.
fn clean_outputs(layout: &Layout) -> eyre::Result<()> {
    let build: BuildDirectory =
        serde_json::from_slice(&fs::read(layout.stage.join("build-directory.json"))?)?;
    let physical = build.physical(layout, &layout.logical.join("target"))?;
    let target = layout.physical_target();
    layout.validate_target(&target)?;
    // Never delete the shared incremental root of external build dirs, even
    // when sharing is disabled for this invocation.
    refuse_shared_incremental_overlap(&target, &physical, "hybrid-clean refuses to remove")?;
    let _locks = layout.lock_outputs(&physical, LockMode::Exclusive)?;
    for path in [physical, target] {
        match fs::remove_dir_all(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn cargo_config_allows_hybrid(
    settings: &hybrid::Settings,
    cwd: &Path,
    environment: &BTreeMap<OsString, OsString>,
    args: &[OsString],
) -> io::Result<bool> {
    if environment.iter().any(|(name, value)| {
        let bytes = name.as_bytes();
        bytes == b"CARGO_INCLUDE"
            || bytes.starts_with(b"CARGO_ENV_")
            || (bytes.starts_with(b"CARGO_ALIAS_")
                && value
                    .to_str()
                    .is_none_or(|command| command.contains("--config")))
    }) {
        return Ok(false);
    }
    let cargo_home = cargo_home_dir(cwd, environment);
    let directories = cargo_home.into_iter().chain(
        cwd.ancestors()
            .chain(settings.workspace().ancestors())
            .map(|root| root.join(".cargo")),
    );
    for directory in directories {
        for name in CARGO_CONFIG_NAMES {
            match fs::read(directory.join(name)) {
                Ok(bytes) if cargo_config_has_environment(&bytes)? => return Ok(false),
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    let mut args = args.iter();
    while let Some(arg) = args.next().filter(|arg| *arg != "--") {
        let config = if arg == "--config" {
            args.next().map(|value| value.as_os_str().as_bytes())
        } else {
            arg.as_os_str().as_bytes().strip_prefix(b"--config=")
        };
        if let Some(config) = config {
            let path = cwd.join(OsStr::from_bytes(config));
            let bytes = if path.is_file() {
                fs::read(path)?
            } else {
                config.to_vec()
            };
            if cargo_config_has_environment(&bytes)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

pub(super) fn run(arguments: &[OsString], synchronous: bool) -> eyre::Result<()> {
    let [flag, config, rest @ ..] = arguments else {
        bail!("usage: cargo-dyndrv hybrid-cargo --config FILE [--layout FILE] -- COMMAND ARGS");
    };
    if flag != "--config" {
        bail!("hybrid-cargo requires --config");
    }
    if env::var_os("RUSTC_WRAPPER").is_some_and(|s| !s.is_empty()) {
        bail!("hybrid-cargo requires exclusive ownership of RUSTC_WRAPPER");
    }
    let (layout, rest) = if let [flag, path, rest @ ..] = rest
        && flag == "--layout"
    {
        let layout: Layout = serde_json::from_slice(&fs::read(path)?)?;
        (Some(layout), rest)
    } else {
        (None, rest)
    };
    let [separator, program, args @ ..] = rest else {
        bail!("hybrid-cargo requires a command after --");
    };
    if separator != "--" {
        bail!("hybrid-cargo requires a command after --");
    }
    let config = fs::canonicalize(config)?;
    let settings: hybrid::Settings = serde_json::from_slice(&fs::read(&config)?)?;
    // Reject a broken builder selection before anything can choose native
    // compilation: here for Cargo's configuration, or in a wrapper that cannot
    // plan a derivation. The session pins the resolved builder for all wrappers.
    let builder = builder::Pin::select()?;
    let environment = settings.environment();
    let mut command = Command::new(program);
    command.args(args).env_clear().envs(&environment);
    let shared_incremental = hybrid::shared_incremental_requested(&environment);
    let state = hybrid::state()?;
    let mut shared_root = None;
    let (cwd, outputs, locks, mounted) = if let Some(layout) = layout {
        let Mounted {
            build,
            physical: physical_build,
            shared_incremental,
            locks,
        } = layout.mount(&environment, program, args, shared_incremental)?;
        let target = layout.physical_target();
        let cwd = layout.logical.join("ws");
        let mut outputs = vec![
            Layout::lock_path(&target),
            Layout::lock_path(&physical_build),
            target.clone(),
            physical_build.clone(),
            state.clone(),
        ];
        if let Some(root) = shared_incremental {
            outputs.extend([Layout::lock_path(&root), root.clone()]);
            shared_root = Some(root);
        }
        command
            .current_dir(&cwd)
            .env("CARGO_TARGET_DIR", layout.logical.join("target"))
            .env(hybrid::BUILD_DIR, build.build_directory)
            .env(hybrid::INTERMEDIATE_DIR, physical_build)
            .env(hybrid::PHYSICAL_TARGET, target);
        (cwd, outputs, locks, true)
    } else {
        if shared_incremental {
            shared_incremental_disabled(&eyre::eyre!("it requires mounted hybrid mode"));
        }
        let cwd = env::current_dir()?;
        let target = env::var_os("CARGO_TARGET_DIR").unwrap_or_else(|| "target".into());
        let target = resolve_target_directory(&std::path::absolute(target)?)?;
        command
            .env("CARGO_TARGET_DIR", &target)
            .env(hybrid::PHYSICAL_TARGET, &target);
        let mut outputs = vec![target.clone(), state.clone()];
        let cargo = Path::new(program);
        if cargo.file_name().is_some_and(|name| name == "cargo")
            && let Ok(cli_configs) = cli_config_args(program, args)
            && let Ok(metadata) =
                Workspace::discover(cargo, &cwd, &target, None, &cli_configs, &environment)
        {
            command
                .env(hybrid::BUILD_DIR, &metadata.build_directory)
                .env(hybrid::INTERMEDIATE_DIR, &metadata.build_directory);
            outputs.push(metadata.build_directory);
        }
        (cwd, outputs, Vec::new(), false)
    };
    let session =
        if cargo_config_allows_hybrid(&settings, &cwd, &environment, args).unwrap_or(false) {
            let session = hybrid::Settings::apply(&mut command, &config, &state, &builder)?;
            if synchronous {
                command.env(hybrid::SYNCHRONOUS, "1");
            } else {
                command.env_remove(hybrid::SYNCHRONOUS);
            }
            settings.workspace_files(&session, &mut command, &outputs, mounted);
            // The wrapper trusts only this file, written after the root was
            // validated and locked. The locks outlive the Cargo process.
            if let Some(root) = &shared_root
                && let Err(error) = session.authorize_shared_incremental(root)
            {
                shared_incremental_disabled(&error);
            }
            Some(session)
        } else {
            hybrid::trace("Cargo configuration requires native compilation");
            None
        };
    pass_only_own_locks(&mut command, &locks)?;
    let status = command.status()?;
    drop(locks);
    drop(session);
    Session::exit(status)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let base = if Path::new("/tmp").is_dir() {
                PathBuf::from("/tmp")
            } else {
                env::temp_dir()
            };
            let path = base.join(format!(
                "dyndrv-launcher-test-{}-{unique}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(fs::canonicalize(path).unwrap())
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn configured_template_honors_cargo_config_precedence_and_fails_closed() {
        let temp = TempDir::new();
        let workspace = temp.0.join("ws");
        let cargo_home = temp.0.join("cargo-home");
        fs::create_dir_all(workspace.join(".cargo")).unwrap();
        fs::create_dir_all(&cargo_home).unwrap();

        let mut env_map = BTreeMap::from([(
            OsString::from("CARGO_HOME"),
            cargo_home.as_os_str().to_owned(),
        )]);

        fs::write(
            cargo_home.join("config.toml"),
            b"[build]\nbuild-dir = \"/common/cache/{workspace-path-hash}\"\n",
        )
        .unwrap();
        let empty_cli: &[OsString] = &[];
        assert_eq!(
            BuildDirectory::configured_template(&workspace, &env_map, Some(empty_cli)),
            Some(OsString::from("/common/cache/{workspace-path-hash}"))
        );

        // Workspace `.cargo/config.toml` overrides `$CARGO_HOME/config.toml`.
        fs::write(
            workspace.join(".cargo/config.toml"),
            b"[build]\nbuild-dir = \"/shared-untemplated\"\n",
        )
        .unwrap();
        assert_eq!(
            BuildDirectory::configured_template(&workspace, &env_map, Some(empty_cli)),
            Some(OsString::from("/shared-untemplated"))
        );

        // When `.cargo/config` exists alongside `config.toml`, Cargo ignores `config.toml`.
        fs::write(workspace.join(".cargo/config"), b"[net]\noffline = true\n").unwrap();
        assert_eq!(
            BuildDirectory::configured_template(&workspace, &env_map, Some(empty_cli)),
            Some(OsString::from("/common/cache/{workspace-path-hash}"))
        );

        // `include` in a higher-precedence config fails closed rather than falling through.
        fs::write(
            workspace.join(".cargo/config"),
            b"include = [\"other.toml\"]\n",
        )
        .unwrap();
        assert_eq!(
            BuildDirectory::configured_template(&workspace, &env_map, Some(empty_cli)),
            None
        );
        fs::remove_file(workspace.join(".cargo/config")).unwrap();
        fs::remove_file(workspace.join(".cargo/config.toml")).unwrap();

        // `CARGO_BUILD_BUILD_DIR` overrides config files; later CLI `--config` overrides env.
        env_map.insert(
            OsString::from("CARGO_BUILD_BUILD_DIR"),
            OsString::from("/env-cache/{workspace-path-hash}"),
        );
        assert_eq!(
            BuildDirectory::configured_template(&workspace, &env_map, Some(empty_cli)),
            Some(OsString::from("/env-cache/{workspace-path-hash}"))
        );

        let cli = cli_config_args(
            OsStr::new("cargo-nextest"),
            &[
                OsString::from("nextest"),
                OsString::from("run"),
                OsString::from("--config"),
                OsString::from("build.build-dir=\"/cli1/{workspace-path-hash}\""),
                OsString::from("--config=build.build-dir=\"/cli2\""),
            ],
        );
        assert_eq!(
            BuildDirectory::configured_template(&workspace, &env_map, cli.as_deref().ok()),
            Some(OsString::from("/cli2"))
        );

        let dangling = cli_config_args(OsStr::new("cargo"), &[OsString::from("--config")]);
        assert!(dangling.is_err());
        assert_eq!(
            BuildDirectory::configured_template(&workspace, &env_map, dangling.as_deref().ok()),
            None
        );
    }

    #[test]
    fn physical_build_dir_keeps_in_logical_paths_staged_and_guards_workspace() {
        let temp = TempDir::new();
        let workspace = temp.0.join("ws");
        let stage = temp.0.join("stage");
        let logical = temp.0.join("logical");
        let cache = temp.0.join("cache/76");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&stage).unwrap();
        fs::create_dir_all(&logical).unwrap();
        fs::create_dir_all(&cache).unwrap();

        let layout = Layout {
            physical_workspace: workspace.clone(),
            stage: stage.clone(),
            logical: logical.clone(),
            vendor_config: stage.join("vendor.toml"),
            cargo: PathBuf::from("cargo"),
            packages: Vec::new(),
            physical_target: None,
        };
        let target = logical.join("target");

        let in_logical = BuildDirectory {
            cargo: PathBuf::from("cargo"),
            template: Some(OsString::from(".local/{workspace-path-hash}")),
            cli_configs: Vec::new(),
            signatures: BTreeMap::new(),
            build_directory: logical.join("ws/.local/76/abcd"),
        };
        assert_eq!(
            in_logical.physical(&layout, &target).unwrap(),
            stage.join("build")
        );

        let external = BuildDirectory {
            cargo: PathBuf::from("cargo"),
            template: Some(OsString::from("/cache/{workspace-path-hash}")),
            cli_configs: Vec::new(),
            signatures: BTreeMap::new(),
            build_directory: cache.join("c09329ef0c6535"),
        };
        let resolved = external.physical(&layout, &target).unwrap();
        assert_eq!(resolved.parent(), Some(cache.as_path()));

        let inside_workspace = BuildDirectory {
            cargo: PathBuf::from("cargo"),
            template: Some(OsString::from("/ws/{workspace-path-hash}")),
            cli_configs: Vec::new(),
            signatures: BTreeMap::new(),
            build_directory: workspace.join("76/c09329ef0c6535"),
        };
        assert!(inside_workspace.physical(&layout, &target).is_err());
    }
}

#[cfg(test)]
mod shared_incremental_tests {
    use super::*;
    use std::{
        os::unix::fs::{PermissionsExt, symlink},
        sync::mpsc,
        thread,
        time::{Duration, SystemTime, UNIX_EPOCH},
    };

    struct Fixture {
        root: PathBuf,
        layout: Layout,
        build: BuildDirectory,
        physical: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = PathBuf::from("/tmp").join(format!(
                "dyndrv-shared-incremental-test-{}-{unique}",
                std::process::id()
            ));
            fs::create_dir_all(&root).unwrap();
            let root = fs::canonicalize(root).unwrap();
            for name in ["ws", "stage", "logical", "cache/5f"] {
                fs::create_dir_all(root.join(name)).unwrap();
            }
            let layout = Layout {
                physical_workspace: root.join("ws"),
                stage: root.join("stage"),
                logical: root.join("logical"),
                vendor_config: root.join("stage/vendor.toml"),
                cargo: PathBuf::from("cargo"),
                packages: Vec::new(),
                physical_target: None,
            };
            let build = BuildDirectory {
                cargo: PathBuf::from("cargo"),
                template: Some(OsString::from("/cache/{workspace-path-hash}")),
                cli_configs: Vec::new(),
                signatures: BTreeMap::new(),
                build_directory: root.join("cache/5f/32f89b6dfd893e"),
            };
            let physical = build
                .physical(&layout, &layout.logical.join("target"))
                .unwrap();
            Self {
                root,
                layout,
                build,
                physical,
            }
        }

        fn shared(&self) -> PathBuf {
            self.build
                .shared_incremental(&self.layout, &self.physical)
                .unwrap()
        }

        /// What `mount()` does after the required output locks.
        fn state(&self) -> Option<(PathBuf, File)> {
            self.layout
                .shared_incremental_state(&self.build, &self.physical)
        }

        fn other_layout(&self, name: &str) -> Layout {
            Layout {
                physical_workspace: self.root.join(format!("ws-{name}")),
                stage: self.root.join(format!("stage-{name}")),
                logical: self.layout.logical.clone(),
                vendor_config: PathBuf::from("/unused"),
                cargo: PathBuf::from("cargo"),
                packages: Vec::new(),
                physical_target: None,
            }
        }

        fn save_build(&self) {
            fs::write(
                self.layout.stage.join("build-directory.json"),
                serde_json::to_vec(&self.build).unwrap(),
            )
            .unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    /// Other tests fork concurrently; a child briefly shares every open file
    /// description until it execs, so a released lock may lag for a moment.
    fn eventually_unlocked(file: &File) {
        for _ in 0..250 {
            match file.try_lock() {
                Ok(()) => return,
                Err(fs::TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(20)),
                Err(fs::TryLockError::Error(error)) => panic!("{error}"),
            }
        }
        panic!("lock was not released");
    }

    #[test]
    fn shared_root_sits_beside_external_hybrid_build_dirs_only() {
        let fixture = Fixture::new();
        assert_eq!(
            fixture.shared(),
            fixture.root.join("cache/5f/shared-incremental")
        );
        assert!(
            fixture
                .physical
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("hybrid-")
        );
        // Staged (in-logical) build dirs keep private incremental state.
        let staged = fixture.layout.stage.join("build");
        assert!(
            fixture
                .build
                .shared_incremental(&fixture.layout, &staged)
                .is_err()
        );
        // A physical dir that is not beside the logical build dir is refused.
        let elsewhere = fixture
            .root
            .join(format!("other/hybrid-{}", "a".repeat(64)));
        assert!(
            fixture
                .build
                .shared_incremental(&fixture.layout, &elsewhere)
                .is_err()
        );
        let short = fixture.root.join("cache/5f/hybrid-abc");
        assert!(
            fixture
                .build
                .shared_incremental(&fixture.layout, &short)
                .is_err()
        );
        assert_eq!(shared_incremental_sibling(&short), None);
    }

    #[test]
    fn mount_creates_a_private_root_and_holds_a_shared_lock() {
        let fixture = Fixture::new();
        let (root, lock) = fixture.state().unwrap();
        assert_eq!(root, fixture.shared());
        let info = root.symlink_metadata().unwrap();
        assert!(info.is_dir());
        assert_eq!(info.mode() & 0o777, 0o700);
        let pruner = OpenOptions::new()
            .read(true)
            .open(Layout::lock_path(&root))
            .unwrap();
        assert!(matches!(
            pruner.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(lock);
        eventually_unlocked(&pruner);
        // While a pruner holds the root, builds keep private state instead of
        // waiting or failing.
        assert!(fixture.state().is_none());
    }

    /// `mount()` itself enters a mount namespace and requires a single-threaded
    /// process, so the tests drive `lock_mounted_outputs`, which is everything
    /// `mount()` does between computing the physical build dir and creating or
    /// binding any directory.
    #[test]
    fn mount_refuses_targets_overlapping_shared_state_with_sharing_on_or_off() {
        let mut fixture = Fixture::new();
        let shared = fixture.shared();
        let shared_lock = Layout::lock_path(&shared);
        let build_lock = Layout::lock_path(&fixture.physical);
        let refused = |fixture: &Fixture, target: &Path, sharing: bool| {
            let error = fixture
                .layout
                .lock_mounted_outputs(&fixture.build, &fixture.physical, sharing)
                .map(|_| ())
                .unwrap_err();
            let context = format!("{} sharing={sharing}: {error}", target.display());
            assert!(error.to_string().contains("refuse"), "{context}");
            // Refused before any lock file or directory was created.
            assert!(!build_lock.exists(), "{context}");
            assert!(!Layout::lock_path(target).exists(), "{context}");
            assert!(!fixture.physical.exists(), "{context}");
        };
        for target in [
            shared.clone(),
            shared.join("nested"),
            shared_lock.clone(),
            fixture.root.join("cache/5f"),
            fixture.root.join("cache"),
        ] {
            fixture.layout.physical_target = Some(target.clone());
            // The root validation refuses overlapping directories as well; the
            // lock file is covered by the refusal in `lock_mounted_outputs`.
            assert!(
                target == shared_lock
                    || fixture
                        .build
                        .shared_incremental(&fixture.layout, &fixture.physical)
                        .is_err(),
                "{}",
                target.display()
            );
            for sharing in [false, true] {
                refused(&fixture, &target, sharing);
                assert!(!shared.exists(), "{}", target.display());
                assert!(!shared_lock.exists(), "{}", target.display());
            }
        }

        // A canonical target that the shared root resolves into through a
        // symlink is refused as well.
        let elsewhere = fixture.root.join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fixture.layout.physical_target = Some(elsewhere.clone());
        symlink(&elsewhere, &shared).unwrap();
        for sharing in [false, true] {
            refused(&fixture, &elsewhere, sharing);
        }
        fs::remove_file(&shared).unwrap();
        // So is one that the shared lock resolves into.
        fs::write(elsewhere.join("planted.lock"), b"").unwrap();
        symlink(elsewhere.join("planted.lock"), &shared_lock).unwrap();
        for sharing in [false, true] {
            refused(&fixture, &elsewhere, sharing);
        }
        fs::remove_file(&shared_lock).unwrap();
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 1);

        // A separate target mounts, with or without the shared root.
        fixture.layout.physical_target = Some(fixture.root.join("target"));
        let (locks, root) = fixture
            .layout
            .lock_mounted_outputs(&fixture.build, &fixture.physical, false)
            .unwrap();
        assert_eq!((locks.len(), root), (2, None));
        assert!(!shared.exists() && !shared_lock.exists());
        let (locks, root) = fixture
            .layout
            .lock_mounted_outputs(&fixture.build, &fixture.physical, true)
            .unwrap();
        assert_eq!((locks.len(), root), (3, Some(shared.clone())));
    }

    #[test]
    fn hybrid_clean_never_removes_shared_incremental_state() {
        // `hybrid-clean` never consults CARGO_DYNDRV_SHARED_INCREMENTAL: the
        // refusal holds whether or not sharing was ever enabled.
        let mut fixture = Fixture::new();
        fixture.save_build();
        let shared = fixture.shared();
        let session = shared.join("partition/debug/incremental/demo-1/s-1");
        fs::create_dir_all(&session).unwrap();
        fs::write(session.join("cgu.o"), b"object").unwrap();
        let lock = Layout::lock_path(&shared);
        fs::write(&lock, b"").unwrap();
        fs::create_dir_all(fixture.physical.join("debug/deps")).unwrap();
        for target in [
            shared.clone(),
            shared.join("partition"),
            lock.clone(),
            fixture.root.join("cache/5f"),
            fixture.root.join("cache"),
        ] {
            fixture.layout.physical_target = Some(target.clone());
            let error = clean_outputs(&fixture.layout).unwrap_err();
            assert!(
                error.to_string().contains("refuses"),
                "{}: {error}",
                target.display()
            );
            assert_eq!(fs::read(session.join("cgu.o")).unwrap(), b"object");
            assert!(lock.exists());
            assert!(fixture.physical.exists());
        }
    }

    #[test]
    fn unusable_shared_locks_fall_back_to_private_incremental() {
        let fixture = Fixture::new();
        let shared = fixture.shared();
        let lock = Layout::lock_path(&shared);
        let outside = fixture.root.join("outside.lock");
        fs::write(&outside, b"").unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o600)).unwrap();
        let fifo =
            std::ffi::CString::new(fixture.root.join("fifo").as_os_str().as_bytes()).unwrap();
        // SAFETY: the path is NUL terminated.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let missing = fixture.root.join("missing.lock");
        let cases: [(&str, &dyn Fn()); 5] = [
            ("symlink", &|| symlink(&outside, &lock).unwrap()),
            ("dangling symlink", &|| symlink(&missing, &lock).unwrap()),
            ("hardlink", &|| fs::hard_link(&outside, &lock).unwrap()),
            ("fifo", &|| {
                fs::rename(fixture.root.join("fifo"), &lock).unwrap()
            }),
            ("directory", &|| fs::create_dir(&lock).unwrap()),
        ];
        for (name, setup) in cases {
            setup();
            // The required output locks still succeed, and the build proceeds
            // with private incremental state, or mounts normally without it.
            for sharing in [false, true] {
                let (locks, root) = fixture
                    .layout
                    .lock_mounted_outputs(&fixture.build, &fixture.physical, sharing)
                    .unwrap();
                assert_eq!((locks.len(), root), (2, None), "{name} sharing={sharing}");
            }
            assert!(fixture.state().is_none(), "{name}");
            assert!(!shared.exists(), "{name}");
            match fs::symlink_metadata(&lock) {
                Ok(info) if info.is_dir() => fs::remove_dir(&lock).unwrap(),
                _ => fs::remove_file(&lock).unwrap(),
            }
        }
        assert_eq!(fs::read(&outside).unwrap(), b"");
        assert!(!missing.exists());
        assert!(fixture.state().is_some());
    }

    /// A dangling symlink at the shared root or its lock cannot be written
    /// through, so it must not block unrelated mounts. A target at, inside or
    /// above the symlink entry, or at, inside or above the path it names, is
    /// still refused, as is any target while the symlinks form a cycle.
    #[test]
    fn dangling_shared_symlinks_refuse_only_overlapping_targets() {
        let mut fixture = Fixture::new();
        let shared = fixture.shared();
        let shared_lock = Layout::lock_path(&shared);
        let build_lock = Layout::lock_path(&fixture.physical);
        let separate = fixture.root.join("target");
        let refused = |fixture: &Fixture, target: &Path, context: &str| {
            for sharing in [false, true] {
                let context = format!("{context} {} sharing={sharing}", target.display());
                let error = fixture
                    .layout
                    .lock_mounted_outputs(&fixture.build, &fixture.physical, sharing)
                    .map(|_| ())
                    .unwrap_err();
                // A target through the dangling entry itself does not resolve,
                // so target validation rejects it first.
                assert!(
                    error.to_string().contains("refuse")
                        || resolve_target_directory(target).is_err(),
                    "{context}: {error}"
                );
                assert!(!build_lock.exists(), "{context}");
                assert!(!Layout::lock_path(target).exists(), "{context}");
            }
        };
        let far = fixture.root.join("far");
        let hop = fixture.root.join("hop");
        // (link destination, the path it names, targets overlapping only it)
        let destinations = [
            (
                fixture.root.join("missing/destination"),
                fixture.root.join("missing/destination"),
            ),
            // Relative to the entry's parent, `<root>/cache/5f`.
            (
                PathBuf::from("../missing-relative"),
                fixture.root.join("cache/missing-relative"),
            ),
            // Through a second dangling symlink.
            (hop.join("destination"), far.join("destination")),
        ];
        symlink(&far, &hop).unwrap();
        for entry in [&shared_lock, &shared] {
            for (link, named) in &destinations {
                let context = format!("{} -> {}", entry.display(), link.display());
                symlink(link, entry).unwrap();
                for target in [
                    (*entry).clone(),
                    entry.join("nested"),
                    fixture.root.join("cache/5f"),
                    named.clone(),
                    named.join("nested"),
                    named.parent().unwrap().to_owned(),
                ] {
                    fixture.layout.physical_target = Some(target.clone());
                    refused(&fixture, &target, &context);
                }

                // An unrelated target mounts normally with sharing off and
                // keeps private incremental state with sharing on.
                fixture.layout.physical_target = Some(separate.clone());
                for sharing in [false, true] {
                    let (locks, root) = fixture
                        .layout
                        .lock_mounted_outputs(&fixture.build, &fixture.physical, sharing)
                        .unwrap();
                    assert_eq!(
                        (locks.len(), root),
                        (2, None),
                        "{context} sharing={sharing}"
                    );
                }
                assert!(!named.exists(), "{context}");
                assert!(entry.symlink_metadata().unwrap().is_symlink(), "{context}");
                for path in [&build_lock, &Layout::lock_path(&separate), entry] {
                    fs::remove_file(path).unwrap();
                }
            }
        }

        // A cycle names no path, so every target is refused.
        symlink(&shared_lock, &shared_lock).unwrap();
        fixture.layout.physical_target = Some(separate.clone());
        refused(&fixture, &separate, "cycle");
        fs::remove_file(&shared_lock).unwrap();

        let (locks, root) = fixture
            .layout
            .lock_mounted_outputs(&fixture.build, &fixture.physical, true)
            .unwrap();
        assert_eq!((locks.len(), root), (3, Some(shared)));
    }

    /// What a nested launcher sees when an outer launcher's Cargo spawned it:
    /// lock descriptors with close-on-exec cleared. With sharing off (no
    /// shared root lock of its own), its Cargo must inherit its own output
    /// locks and no outer `.dyndrv.lock` descriptor. Other files, flocked or
    /// not, are not the launcher's and pass through.
    #[test]
    fn nested_launchers_do_not_pass_inherited_lock_descriptors() {
        let fixture = Fixture::new();
        let inheritable = |name: &str, lock: bool| {
            let file = File::create(fixture.root.join(name)).unwrap();
            if lock {
                file.lock_shared().unwrap();
            }
            // SAFETY: F_SETFD only changes this descriptor's flags.
            assert_eq!(
                unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) },
                0
            );
            file
        };
        let outer_root = inheritable("shared-incremental.dyndrv.lock", true);
        let outer_named = inheritable("target.dyndrv.lock", false);
        let other_flock = inheritable("other.lock", true);
        let unrelated = inheritable("unrelated", false);
        let own = fixture
            .layout
            .lock_outputs(&fixture.physical, LockMode::Shared)
            .unwrap();
        let own_fds: Vec<_> = own.iter().map(AsRawFd::as_raw_fd).collect();

        let inherited = inherited_lock_descriptors(&own_fds).unwrap();
        for file in [&outer_root, &outer_named] {
            assert!(inherited.contains(&file.as_raw_fd()), "{inherited:?}");
        }
        // The same scan through an explicit procfs path, and without procfs:
        // a launch without `/proc` strips nothing instead of failing.
        assert_eq!(
            inherited_lock_descriptors_in(Path::new("/proc/self/fd"), &own_fds).unwrap(),
            inherited
        );
        let missing = fixture.root.join("no-proc/self/fd");
        assert_eq!(
            inherited_lock_descriptors_in(&missing, &own_fds).unwrap(),
            Vec::<RawFd>::new()
        );
        // Other failures to list descriptors still abort the launch.
        let not_a_directory = fixture.root.join("unrelated");
        assert!(inherited_lock_descriptors_in(&not_a_directory, &own_fds).is_err());
        let passed = [
            other_flock.as_raw_fd(),
            unrelated.as_raw_fd(),
            libc::STDIN_FILENO,
            libc::STDOUT_FILENO,
            libc::STDERR_FILENO,
        ];
        for fd in own_fds.iter().chain(&passed) {
            assert!(!inherited.contains(fd), "{inherited:?}");
        }

        let probed: Vec<_> = [&outer_root, &outer_named, &other_flock, &unrelated]
            .into_iter()
            .map(AsRawFd::as_raw_fd)
            .chain(own_fds.iter().copied())
            .collect();
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(r#"for fd; do if [ -e "/proc/self/fd/$fd" ]; then echo "$fd"; fi; done"#)
            .arg("sh")
            .args(probed.iter().map(ToString::to_string));
        pass_only_own_locks(&mut command, &own).unwrap();
        let output = command.output().unwrap();
        assert!(output.status.success());
        let open: Vec<RawFd> = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|fd| fd.parse().unwrap())
            .collect();
        let mut expected = own_fds.clone();
        expected.extend([other_flock.as_raw_fd(), unrelated.as_raw_fd()]);
        expected.sort();
        let mut open = open;
        open.sort();
        assert_eq!(open, expected);

        // The launcher's own copy keeps the outer lock held.
        let pruner = File::open(fixture.root.join("shared-incremental.dyndrv.lock")).unwrap();
        assert!(matches!(
            pruner.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
    }

    /// A launcher started with stdout and stderr redirected to flocked files
    /// (as under `flock out.log sh -c 'cargo ... >out.log'`) and another user
    /// flock inherited above the standard streams. It runs in a child process;
    /// its Cargo must still write to both streams and keep the user's flock,
    /// and only the outer `.dyndrv.lock` is stripped.
    #[test]
    fn locked_standard_streams_and_user_flocks_reach_cargo() {
        let fixture = Fixture::new();
        let create = |name: &str| File::create(fixture.root.join(name)).unwrap();
        let stdout = create("stdout.log");
        stdout.lock().unwrap();
        let stderr = create("stderr.log");
        stderr.lock_shared().unwrap();
        let user = create("user.flock");
        user.lock_shared().unwrap();
        let outer = create("outer.dyndrv.lock");
        outer.lock_shared().unwrap();
        let inherit = [user.as_raw_fd(), outer.as_raw_fd()];

        let name = module_path!()
            .split_once("::")
            .map_or(module_path!(), |(_, rest)| rest);
        let mut command = Command::new(env::current_exe().unwrap());
        command
            .args([
                "--exact",
                &format!("{name}::locked_standard_streams_child_process"),
                "--include-ignored",
                "--test-threads=1",
            ])
            .env("CARGO_DYNDRV_TEST_LOCKED_STREAMS", &fixture.root)
            .env("CARGO_DYNDRV_TEST_USER_FD", inherit[0].to_string())
            .env("CARGO_DYNDRV_TEST_OUTER_FD", inherit[1].to_string())
            .stdout(stdout.try_clone().unwrap())
            .stderr(stderr.try_clone().unwrap());
        // SAFETY: the descriptors stay open in the parent through spawn, and
        // the callback only calls fcntl after fork.
        unsafe {
            command.pre_exec(move || {
                for fd in inherit {
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        let status = command.status().unwrap();
        let stdout = fs::read_to_string(fixture.root.join("stdout.log")).unwrap();
        let stderr = fs::read_to_string(fixture.root.join("stderr.log")).unwrap();
        assert!(status.success(), "{stdout}\n{stderr}");
        assert!(
            stdout.contains("cargo-stdout user own|"),
            "{stdout}\n{stderr}"
        );
        assert!(stderr.contains("cargo-stderr|"), "{stdout}\n{stderr}");
    }

    #[test]
    #[ignore = "run by locked_standard_streams_and_user_flocks_reach_cargo"]
    fn locked_standard_streams_child_process() {
        let Some(root) = env::var_os("CARGO_DYNDRV_TEST_LOCKED_STREAMS") else {
            return;
        };
        let fd = |name: &str| -> RawFd { env::var(name).unwrap().parse().unwrap() };
        let (user, outer) = (
            fd("CARGO_DYNDRV_TEST_USER_FD"),
            fd("CARGO_DYNDRV_TEST_OUTER_FD"),
        );
        let own = File::create(Path::new(&root).join("own.dyndrv.lock")).unwrap();
        own.lock_shared().unwrap();
        let own_fd = own.as_raw_fd();

        let inherited = inherited_lock_descriptors(&[own_fd]).unwrap();
        assert!(inherited.contains(&outer), "{inherited:?}");
        for fd in [0, 1, 2, user, own_fd] {
            assert!(!inherited.contains(&fd), "{inherited:?}");
        }
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(concat!(
                "printf cargo-stdout || exit 1; printf 'cargo-stderr|' >&2 || exit 1; ",
                r#"for arg; do if [ -e "/proc/self/fd/${arg#*=}" ]; then printf ' %s' "${arg%%=*}"; fi; done; "#,
                "printf '|'",
            ))
            .arg("sh")
            .args([
                format!("user={user}"),
                format!("outer={outer}"),
                format!("own={own_fd}"),
            ]);
        let own = [own];
        pass_only_own_locks(&mut command, &own).unwrap();
        assert!(command.status().unwrap().success());
    }

    #[test]
    fn shared_root_lock_admits_concurrent_launchers_and_blocks_pruning() {
        let fixture = Fixture::new();
        let (shared, first) = fixture.state().unwrap();
        let lock_path = Layout::lock_path(&shared);
        // A second worktree's launcher must not wait on the first.
        let (sender, receiver) = mpsc::channel();
        let layout = fixture.other_layout("other");
        let build = BuildDirectory {
            cargo: fixture.build.cargo.clone(),
            template: fixture.build.template.clone(),
            cli_configs: Vec::new(),
            signatures: BTreeMap::new(),
            build_directory: fixture.build.build_directory.clone(),
        };
        let other_physical = fixture
            .physical
            .with_file_name(format!("hybrid-{}", "b".repeat(64)));
        thread::spawn(move || {
            let required = layout
                .lock_outputs(&other_physical, LockMode::Shared)
                .unwrap();
            let state = layout.shared_incremental_state(&build, &other_physical);
            sender.send(state.map(|(root, _)| root)).unwrap();
            drop(required);
        });
        assert_eq!(
            receiver.recv_timeout(Duration::from_secs(10)).unwrap(),
            Some(shared.clone())
        );

        // cargo-cache-prune takes LOCK_EX | LOCK_NB and must be refused.
        let pruner = OpenOptions::new().read(true).open(&lock_path).unwrap();
        assert!(matches!(
            pruner.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        // A blocking exclusive locker waits until every build releases it.
        let (sender, receiver) = mpsc::channel();
        let blocking = lock_path.clone();
        let waiter = thread::spawn(move || {
            let file = OpenOptions::new().read(true).open(blocking).unwrap();
            file.lock().unwrap();
            sender.send(()).unwrap();
        });
        assert!(receiver.recv_timeout(Duration::from_millis(300)).is_err());
        drop(first);
        receiver.recv_timeout(Duration::from_secs(10)).unwrap();
        waiter.join().unwrap();
        eventually_unlocked(&pruner);
    }

    #[test]
    fn hybrid_clean_preserves_shared_incremental_state() {
        let fixture = Fixture::new();
        fixture.save_build();
        let (shared, own) = fixture.state().unwrap();
        drop(own);
        let session = shared.join("partition/debug/incremental/demo-1/s-1");
        fs::create_dir_all(&session).unwrap();
        fs::write(session.join("cgu.o"), b"object").unwrap();
        fs::create_dir_all(fixture.physical.join("debug/deps")).unwrap();
        let target = fixture.layout.physical_target();
        fs::create_dir_all(target.join("debug")).unwrap();
        // Builds of other worktrees may hold the shared root concurrently.
        let other_layout = fixture.other_layout("other");
        let other_physical = fixture
            .physical
            .with_file_name(format!("hybrid-{}", "c".repeat(64)));
        let other = other_layout
            .shared_incremental_state(&fixture.build, &other_physical)
            .unwrap();
        clean_outputs(&fixture.layout).unwrap();
        drop(other);
        assert!(!fixture.physical.exists());
        assert!(!target.exists());
        assert_eq!(fs::read(session.join("cgu.o")).unwrap(), b"object");
    }
}
