//! Workspace sources retain their layout while mutable Cargo state is snapshotted separately.
use cargo_metadata::camino::Utf8Path;
use color_eyre::eyre::{self, Context};
use nix_nar::{FileSystem, FileSystemMetadata, NativeFileSystem};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
#[cfg(target_os = "linux")]
use std::ffi::{CStr, CString};
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, FromRawFd};
#[cfg(target_os = "linux")]
use std::os::unix::fs::OpenOptionsExt;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Component, Path, PathBuf},
    process::Command,
};

pub const LOGICAL_ROOT: &str = "/build/source";

pub(crate) const CARGO_CONFIG_NAMES: [&str; 2] = ["config", "config.toml"];

pub(crate) fn cargo_config_has_environment(bytes: &[u8]) -> io::Result<bool> {
    fn alias_uses_config(alias: &toml::Value) -> bool {
        let Some(table) = alias.as_table() else {
            return true;
        };
        table.values().any(|entry| match entry {
            toml::Value::String(command) => command.contains("--config"),
            toml::Value::Array(parts) => parts.iter().any(|part| {
                part.as_str()
                    .is_none_or(|arg| arg == "--config" || arg.starts_with("--config="))
            }),
            _ => true,
        })
    }

    let config = std::str::from_utf8(bytes)
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .ok_or_else(|| io::Error::other("could not parse Cargo configuration"))?;
    // Included configs and alias --config flags may supply environment bindings too.
    Ok(config.contains_key("include")
        || config
            .get("env")
            .is_some_and(|env| !env.as_table().is_some_and(toml::Table::is_empty))
        || config.get("alias").is_some_and(alias_uses_config))
}

pub struct WorkspaceSource {
    pub root: PathBuf,
    compiler_state: BTreeSet<PathBuf>,
    excluded: BTreeSet<PathBuf>,
    hybrid_files: Option<TrackedFiles>,
    synthetic: bool,
    #[cfg(target_os = "linux")]
    hybrid_root: Option<fs::File>,
}

pub struct PackageSource {
    pub manifest: PathBuf,
    pub directory: PathBuf,
    pub compiler_input: PathBuf,
}

/// A temporary checkout whose top-level sources link to the declared workspace.
/// Validate the live links, but encode the already captured immutable source.
pub(crate) struct WorkspaceAlias {
    root: PathBuf,
    immutable: PathBuf,
    markers: BTreeSet<String>,
    local: BTreeSet<String>,
}

impl WorkspaceAlias {
    pub(crate) fn new(
        root: &Path,
        source: &Path,
        target: &Path,
        immutable: &Path,
    ) -> eyre::Result<Self> {
        if root.canonicalize()? != root
            || source.starts_with(root)
            || root == target
            || (root.starts_with(source) && !root.starts_with(target))
        {
            eyre::bail!("workspace mirror must be normalized and outside captured source state");
        }
        let mut expected = NativeFileSystem {}
            .read_dir(
                Utf8Path::from_path(immutable)
                    .ok_or_else(|| eyre::eyre!("non-UTF8 immutable source"))?,
            )?
            .into_iter()
            .collect::<BTreeSet<_>>();
        expected.remove("target");
        let mut markers = BTreeSet::new();
        let mut local = BTreeSet::new();
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| eyre::eyre!("non-UTF8 workspace mirror entry"))?;
            let kind = entry.file_type()?;
            if name == "target" && kind.is_dir() {
                // This checkout's runtime output is not a compiler source.
                continue;
            }
            if matches!(name.as_str(), ".git" | ".jj")
                && kind.is_dir()
                && fs::read_dir(entry.path())?.next().is_none()
            {
                markers.insert(name);
                continue;
            }
            if expected.remove(&name) {
                if kind.is_symlink() && fs::read_link(entry.path())? == source.join(&name) {
                    continue;
                }
                eyre::bail!("workspace mirror contains an unbound source entry: {name}");
            }
            // Nested tools may create auxiliary inputs beside the source links.
            // Bind their actual bytes; never silently omit runtime-created files.
            if matches!(name.as_str(), ".git" | ".jj" | "target")
                || (!kind.is_file() && !kind.is_dir())
            {
                eyre::bail!("workspace mirror contains unsupported local state: {name}");
            }
            if kind.is_dir() {
                source_wrap::validate_tree(&entry.path())?;
            }
            local.insert(name);
        }
        if !expected.is_empty() {
            eyre::bail!("workspace mirror omits declared source entries");
        }
        Ok(Self {
            root: root.to_path_buf(),
            immutable: immutable.to_path_buf(),
            markers,
            local,
        })
    }

    fn input(&self, path: &Utf8Path) -> io::Result<PathBuf> {
        let relative = path
            .as_std_path()
            .strip_prefix(&self.root)
            .map_err(|_| io::Error::other("path escapes workspace mirror"))?;
        if relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err(io::Error::other("workspace mirror path is not normalized"));
        }
        let local = relative
            .iter()
            .next()
            .is_some_and(|name| name.to_str().is_some_and(|name| self.local.contains(name)));
        Ok(if local { &self.root } else { &self.immutable }.join(relative))
    }

    fn marker(&self, path: &Utf8Path) -> bool {
        path.parent().map(Utf8Path::as_std_path) == Some(self.root.as_path())
            && path
                .file_name()
                .is_some_and(|name| self.markers.contains(name))
    }

    pub(crate) fn nar(&self) -> eyre::Result<Vec<u8>> {
        let mut encoder = nix_nar::Encoder::new_with_filesystem(&self.root, self)?;
        let mut bytes = Vec::new();
        io::copy(&mut encoder, &mut bytes)?;
        Ok(bytes)
    }
}

impl FileSystem for &WorkspaceAlias {
    type File = fs::File;

    fn metadata(&self, path: &Utf8Path) -> io::Result<FileSystemMetadata> {
        if self.marker(path) {
            return Ok(FileSystemMetadata::Directory);
        }
        let input = self.input(path)?;
        match (NativeFileSystem {}).metadata(Utf8Path::from_path(&input).unwrap())? {
            info @ (FileSystemMetadata::Directory | FileSystemMetadata::File { .. }) => Ok(info),
            _ => Err(io::Error::other(
                "workspace mirror contains a symlink or special file",
            )),
        }
    }

    fn read_dir(&self, path: &Utf8Path) -> io::Result<Vec<String>> {
        if self.marker(path) {
            return Ok(Vec::new());
        }
        let input = self.input(path)?;
        let mut names = NativeFileSystem {}.read_dir(Utf8Path::from_path(&input).unwrap())?;
        if path.as_std_path() == self.root {
            names.extend(self.markers.iter().cloned());
            names.extend(self.local.iter().cloned());
            names.sort();
        }
        Ok(names)
    }

    fn open(&self, path: &Utf8Path) -> io::Result<Self::File> {
        fs::File::open(self.input(path)?)
    }
}

type TrackedFiles = BTreeMap<PathBuf, BTreeSet<String>>;

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct WorkspaceFiles {
    tracked: Option<TrackedFiles>,
    outputs: BTreeSet<PathBuf>,
    pub(crate) clean: bool,
    directories: BTreeMap<PathBuf, [i64; 4]>,
}

impl WorkspaceFiles {
    pub(crate) fn scan(
        root: &Path,
        outputs: &[PathBuf],
        allow_untracked: bool,
    ) -> eyre::Result<Option<Self>> {
        let outputs: BTreeSet<_> = outputs
            .iter()
            .filter_map(|path| path.strip_prefix(root).ok())
            .filter(|path| !path.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .chain([PathBuf::from("target")])
            .collect();
        let excluded = |path: &Path| {
            [".git", ".jj"].iter().any(|name| path.starts_with(name))
                || outputs.iter().any(|output| path.starts_with(output))
        };
        let git = || Self::command(option_env!("CARGO_DYNDRV_GIT").unwrap_or("git"));
        let marker = root.ancestors().find_map(|directory| {
            [".git", ".jj"]
                .into_iter()
                .find(|name| directory.join(name).symlink_metadata().is_ok())
                .map(|name| (directory, name))
        });
        let (tracked, others) = match marker {
            Some((_, ".git")) => {
                let mut command = git();
                command.arg("-C").arg(root);
                let top = Self::list(command.args(["rev-parse", "--show-toplevel"]))?;
                root.strip_prefix(Self::path_line(&top))?;
                let listing = |options: &[&str]| {
                    Self::list(
                        git()
                            .arg("-C")
                            .arg(root)
                            .args(["ls-files", "-z"])
                            .args(options),
                    )
                };
                (
                    listing(&["--cached"])?,
                    Some(listing(&[
                        "--others",
                        "--exclude-standard",
                        "--exclude=.jj/",
                    ])?),
                )
            }
            Some((directory, ".jj")) => {
                let listing = Self::list(
                    Self::command(option_env!("CARGO_DYNDRV_JJ").unwrap_or("jj"))
                        .args(["--no-pager", "--ignore-working-copy", "-R"])
                        .arg(directory)
                        .args(["file", "list", "-T", r#"path ++ "\0""#]),
                )?;
                let prefix = root.strip_prefix(directory)?;
                let mut tracked = Vec::new();
                for path in Self::paths(&listing).filter_map(|path| path.strip_prefix(prefix).ok())
                {
                    tracked.extend(path.as_os_str().as_bytes());
                    tracked.push(0);
                }
                let repo = directory.join(".jj/repo");
                let repo = if repo.is_dir() {
                    repo
                } else {
                    directory
                        .join(".jj")
                        .join(Self::path_line(&fs::read(&repo)?))
                };
                let store = repo.join("store");
                let target = store.join("git_target");
                let others = if target.is_file() {
                    let backing = store
                        .join(Self::path_line(&fs::read(target)?))
                        .canonicalize()?;
                    let listing = Self::list(
                        git()
                            // A colocated backing store may have a different workspace's
                            // index. Treat Git's worktree listing as unindexed, then
                            // subtract the JJ working-copy commit's file list below.
                            .env("GIT_INDEX_FILE", "/proc/self/cargo-dyndrv-index")
                            .arg("--git-dir")
                            .arg(backing)
                            .arg("--work-tree")
                            .arg(directory)
                            .arg("-C")
                            .arg(root)
                            .args([
                                "ls-files",
                                "-z",
                                "--others",
                                "--exclude-standard",
                                "--exclude=.jj/",
                            ]),
                    )?;
                    Some(listing)
                } else {
                    None
                };
                (tracked, others)
            }
            _ if allow_untracked => {
                return Ok(Some(Self {
                    tracked: None,
                    outputs,
                    clean: true,
                    directories: BTreeMap::new(),
                }));
            }
            _ => return Ok(None),
        };
        let tracked: BTreeSet<_> = Self::paths(&tracked).collect();
        let mut clean = others.is_some_and(|others| {
            Self::paths(&others).all(|path| excluded(path) || tracked.contains(path))
        });
        let mut files = TrackedFiles::new();
        let mut directories = BTreeMap::from([(PathBuf::new(), Self::directory_stamp(root)?)]);
        for path in tracked {
            if excluded(path)
                || !path
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
            {
                continue;
            }
            let mut directory = PathBuf::new();
            let mut entries = Vec::new();
            let mut components = path.iter().peekable();
            while let Some(name) = components.next() {
                let child = directory.join(name);
                let is_directory = components.peek().is_some();
                if !(is_directory && directories.contains_key(&child)) {
                    let info = match root.join(&child).symlink_metadata() {
                        Ok(info) => info,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                        Err(error) => return Err(error.into()),
                    };
                    if info.file_type().is_symlink() {
                        clean = false;
                        break;
                    }
                    if is_directory && info.is_dir() {
                        directories.insert(child.clone(), Self::times(&info));
                    } else if is_directory || !info.is_file() {
                        break;
                    }
                }
                entries.push((
                    directory,
                    name.to_str()
                        .ok_or_else(|| eyre::eyre!("non-UTF8 workspace path"))?
                        .to_owned(),
                ));
                directory = child;
            }
            if directory == path {
                for (parent, name) in entries {
                    files.entry(parent).or_default().insert(name);
                }
            }
        }
        Ok(Some(Self {
            tracked: Some(files),
            outputs,
            clean,
            directories,
        }))
    }

    fn command(binary: &str) -> Command {
        let mut command = Command::new(binary);
        command.env_clear();
        for name in ["PATH", "HOME", "XDG_CONFIG_HOME"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
    }

    fn list(command: &mut Command) -> eyre::Result<Vec<u8>> {
        let output = command.output()?;
        if !output.status.success() {
            eyre::bail!(
                "could not list hybrid workspace sources: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(output.stdout)
    }

    fn paths(bytes: &[u8]) -> impl Iterator<Item = &Path> {
        bytes
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .map(|path| Path::new(OsStr::from_bytes(path)))
    }

    fn path_line(bytes: &[u8]) -> &Path {
        Path::new(OsStr::from_bytes(
            bytes.strip_suffix(b"\n").unwrap_or(bytes),
        ))
    }

    fn times(info: &fs::Metadata) -> [i64; 4] {
        [
            info.mtime(),
            info.mtime_nsec(),
            info.ctime(),
            info.ctime_nsec(),
        ]
    }

    fn directory_stamp(path: &Path) -> io::Result<[i64; 4]> {
        let info = path.symlink_metadata()?;
        if !info.is_dir() {
            return Err(io::Error::other("expected a tracked directory"));
        }
        Ok(Self::times(&info))
    }

    pub(crate) fn unchanged(&self, root: &Path) -> bool {
        self.clean
            && self.directories.iter().all(|(path, stamp)| {
                Self::directory_stamp(&root.join(path)).is_ok_and(|actual| actual == *stamp)
            })
    }

    pub(crate) fn is_tracked(&self) -> bool {
        self.tracked.is_some()
    }

    pub(crate) fn for_capture(mut self) -> Self {
        self.directories.clear();
        self
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn prepare_mask(&self, lower: &Path, mask: &Path) -> io::Result<std::ffi::OsString> {
        fn attribute(path: &Path, name: &CStr, value: &[u8]) -> io::Result<()> {
            let path = CString::new(path.as_os_str().as_bytes())?;
            // SAFETY: both paths are NUL terminated and value is live for its stated length.
            if unsafe {
                libc::setxattr(
                    path.as_ptr(),
                    name.as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                )
            } == 0
            {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }

        fs::create_dir(mask)?;
        let tracked = self.tracked.as_ref().expect("mask requires tracked files");
        // Even an empty tracked listing must hide all entries in the root.
        let empty = BTreeSet::new();
        let root = PathBuf::new();
        let directories = tracked
            .iter()
            .chain((!tracked.contains_key(&root)).then_some((&root, &empty)));
        for (relative, names) in directories {
            let directory = mask.join(relative);
            fs::create_dir_all(&directory)?;
            // A missing or replaced directory invalidates the view.
            let path = lower.join(relative);
            if !path.symlink_metadata()?.is_dir() {
                return Err(io::Error::other("expected a tracked directory"));
            }
            attribute(&directory, c"user.overlay.opaque", b"x")?;
            for entry in fs::read_dir(path)? {
                let name = entry?.file_name();
                if !name.to_str().is_some_and(|name| names.contains(name)) {
                    let whiteout = directory.join(name);
                    fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&whiteout)?;
                    attribute(&whiteout, c"user.overlay.whiteout", b"")?;
                }
            }
        }
        let root_tracked = tracked.get(&root);
        let probe = (0u64..)
            .map(|index| format!(".cargo-dyndrv-whiteout-probe-{index}"))
            .find(|name| {
                !root_tracked.is_some_and(|names| names.contains(name))
                    && lower.join(name).symlink_metadata().is_err()
            })
            .expect("probe index is unbounded");
        let sentinel = mask.join(&probe);
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&sentinel)?;
        attribute(&sentinel, c"user.overlay.whiteout", b"")?;
        Ok(probe.into())
    }
}

impl WorkspaceSource {
    pub fn new(explicit_root: &Path, cargo_root: &Path, target_dir: &Path) -> eyre::Result<Self> {
        let root = explicit_root
            .canonicalize()
            .wrap_err("workspace source root")?;
        if root != cargo_root.canonicalize()? {
            eyre::bail!("explicit workspace source must match Cargo workspace_root");
        }
        if !root.is_dir()
            || resolve_target_directory(target_dir)? != target_dir
            || root.starts_with(target_dir)
        {
            eyre::bail!(
                "target must be normalized, must not traverse symlinks, and cannot contain the source"
            );
        }
        for name in [".git", ".jj"] {
            if root.join(name).symlink_metadata().is_ok() {
                eyre::bail!("workspace source contains VCS state: {name}");
            }
        }
        // Nextest also writes root/target reports when Cargo's target is external.
        // Empty directory placeholders keep the source identity stable before and
        // after either owner creates state, without copying artifacts or reports.
        let mut compiler_state = BTreeSet::from([root.join("target")]);
        if target_dir.starts_with(&root) {
            compiler_state.insert(target_dir.to_path_buf());
        }
        let source = Self {
            root,
            compiler_state,
            excluded: BTreeSet::new(),
            hybrid_files: None,
            synthetic: false,
            #[cfg(target_os = "linux")]
            hybrid_root: None,
        };
        source.validate(
            Utf8Path::from_path(&source.root).ok_or_else(|| eyre::eyre!("non-UTF8 source root"))?,
        )?;
        Ok(source)
    }

    pub(crate) fn generated_dir(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            compiler_state: BTreeSet::new(),
            excluded: BTreeSet::new(),
            hybrid_files: None,
            synthetic: false,
            #[cfg(target_os = "linux")]
            hybrid_root: None,
        }
    }

    pub(crate) fn hybrid_workspace(root: &Path, files: &WorkspaceFiles) -> eyre::Result<Self> {
        let mut source = Self::generated_dir(root);
        #[cfg(target_os = "linux")]
        {
            source.hybrid_root = Some(
                fs::OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                    .open(root)?,
            );
        }
        source.excluded = files.outputs.iter().map(|path| root.join(path)).collect();
        source.synthetic = files.tracked.is_none();
        source.hybrid_files = files.tracked.clone();
        Ok(source)
    }

    pub(crate) fn signature(&self) -> eyre::Result<Vec<(PathBuf, [i128; 5])>> {
        fn visit(
            source: &WorkspaceSource,
            path: &Utf8Path,
            entries: &mut Vec<(PathBuf, [i128; 5])>,
        ) -> io::Result<()> {
            let info = fs::symlink_metadata(path)?;
            let nanos =
                |seconds: i64, nanos: i64| i128::from(seconds) * 1_000_000_000 + i128::from(nanos);
            entries.push((
                path.as_std_path()
                    .strip_prefix(&source.root)
                    .unwrap()
                    .into(),
                [
                    info.dev().into(),
                    info.ino().into(),
                    info.size().into(),
                    nanos(info.mtime(), info.mtime_nsec()),
                    nanos(info.ctime(), info.ctime_nsec()),
                ],
            ));
            if info.is_dir() {
                for name in source.read_dir(path)? {
                    visit(source, &path.join(name), entries)?;
                }
            } else if !info.is_file() {
                return Err(io::Error::other("unsupported compilation input"));
            }
            Ok(())
        }
        let root =
            Utf8Path::from_path(&self.root).ok_or_else(|| eyre::eyre!("non-UTF8 package root"))?;
        let mut entries = Vec::new();
        visit(self, root, &mut entries)?;
        Ok(entries)
    }

    fn validate(&self, path: &Utf8Path) -> io::Result<()> {
        if matches!(
            FileSystem::metadata(&self, path)?,
            FileSystemMetadata::Directory
        ) {
            for name in FileSystem::read_dir(&self, path)? {
                self.validate(&path.join(name))?;
            }
        }
        Ok(())
    }

    pub fn nar(&self) -> eyre::Result<Vec<u8>> {
        let mut encoder = nix_nar::Encoder::new_with_filesystem(&self.root, self)?;
        let mut bytes = Vec::new();
        io::copy(&mut encoder, &mut bytes)?;
        Ok(bytes)
    }

    pub fn package(&self, manifest: &Path, compiler_input: &Path) -> eyre::Result<PackageSource> {
        let relative = |path: &Path| -> eyre::Result<PathBuf> {
            let canonical = path.canonicalize()?;
            if self
                .compiler_state
                .iter()
                .any(|state| canonical.starts_with(state))
            {
                eyre::bail!("package source belongs to excluded compiler state");
            }
            Ok(canonical
                .strip_prefix(&self.root)
                .wrap_err("local package or target escapes workspace source")?
                .to_path_buf())
        };
        let manifest = relative(manifest)?;
        let directory = manifest
            .parent()
            .ok_or_else(|| eyre::eyre!("manifest has no parent"))?
            .to_path_buf();
        Ok(PackageSource {
            manifest,
            directory,
            compiler_input: relative(compiler_input)?,
        })
    }
}

// Use the NAR encoder's filesystem view, so filtering requires no intermediate
// source copy and never walks or reads the mutable target payload.
impl FileSystem for &WorkspaceSource {
    type File = Box<dyn io::Read>;

    fn metadata(&self, path: &Utf8Path) -> io::Result<FileSystemMetadata> {
        let placeholder = self
            .compiler_state
            .iter()
            .any(|state| state.starts_with(path));
        match (NativeFileSystem {}).metadata(path) {
            Ok(FileSystemMetadata::Directory) => Ok(FileSystemMetadata::Directory),
            Ok(info @ FileSystemMetadata::File { .. }) if !placeholder => Ok(info),
            Err(error) if error.kind() == io::ErrorKind::NotFound && placeholder => {
                Ok(FileSystemMetadata::Directory)
            }
            Err(error) => Err(error),
            _ => Err(io::Error::other(
                "workspace source contains a symlink, special file or non-directory target ancestor",
            )),
        }
    }

    fn read_dir(&self, path: &Utf8Path) -> io::Result<Vec<String>> {
        if let Some(files) = &self.hybrid_files {
            return Ok(files
                .get(path.as_std_path().strip_prefix(&self.root).unwrap())
                .into_iter()
                .flatten()
                .cloned()
                .collect());
        }
        if self.synthetic {
            let mut names = Vec::new();
            for entry in fs::read_dir(path)? {
                let entry = entry?;
                let name = entry.file_name();
                if !name.as_bytes().starts_with(b".") && !self.excluded.contains(&entry.path()) {
                    let kind = entry.file_type()?;
                    if kind.is_file() || kind.is_dir() {
                        names.push(
                            name.into_string()
                                .map_err(|_| io::Error::other("non-UTF8 workspace path"))?,
                        );
                    }
                }
            }
            names.sort();
            return Ok(names);
        }
        let mut names = if self
            .compiler_state
            .iter()
            .any(|state| path.starts_with(state))
            || !path.exists()
        {
            BTreeSet::new()
        } else {
            NativeFileSystem {}.read_dir(path)?.into_iter().collect()
        };
        for state in &self.compiler_state {
            if let Ok(relative) = state.strip_prefix(path)
                && let Some(Component::Normal(name)) = relative.components().next()
            {
                names.insert(
                    name.to_str()
                        .ok_or_else(|| io::Error::other("non-UTF8 target component"))?
                        .to_owned(),
                );
            }
        }
        names.retain(|name| !self.excluded.contains(path.join(name).as_std_path()));
        Ok(names.into_iter().collect())
    }

    fn open(&self, path: &Utf8Path) -> io::Result<Self::File> {
        let file = self.open_input(path)?;
        if path.parent().and_then(Utf8Path::file_name) == Some(".cargo")
            && path
                .file_name()
                .is_some_and(|name| CARGO_CONFIG_NAMES.contains(&name))
        {
            // Validate exactly the bytes the encoder will read.
            let mut bytes = Vec::new();
            io::Read::read_to_end(&mut &file, &mut bytes)?;
            if cargo_config_has_environment(&bytes)? {
                return Err(io::Error::other(
                    "Cargo configuration with environment bindings, --config aliases, or includes cannot be archived",
                ));
            }
            return Ok(Box::new(io::Cursor::new(bytes)));
        }
        Ok(Box::new(file))
    }
}

impl WorkspaceSource {
    fn open_input(&self, path: &Utf8Path) -> io::Result<fs::File> {
        #[cfg(target_os = "linux")]
        if let Some(root) = &self.hybrid_root {
            let relative = path
                .as_std_path()
                .strip_prefix(&self.root)
                .map_err(|_| io::Error::other("path escapes workspace source"))?;
            let relative = CString::new(relative.as_os_str().as_bytes())?;
            // SAFETY: open_how consists of integer fields and accepts zero
            // for unused fields such as the mode of an existing file.
            let mut how: libc::open_how = unsafe { std::mem::zeroed() };
            how.flags = (libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NONBLOCK) as u64;
            how.resolve = libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS;
            // SAFETY: root remains open and both arguments point to live values
            // with the layout and size required by openat2.
            let fd = unsafe {
                libc::syscall(
                    libc::SYS_openat2,
                    root.as_raw_fd(),
                    relative.as_ptr(),
                    &how,
                    std::mem::size_of_val(&how),
                )
            };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: a successful openat2 returns a newly owned descriptor.
            let file = unsafe { fs::File::from_raw_fd(fd as libc::c_int) };
            if !file.metadata()?.is_file() {
                return Err(io::Error::other(
                    "workspace input is no longer a regular file",
                ));
            }
            return Ok(file);
        }
        NativeFileSystem {}.open(path)
    }
}

// Canonicalize existing components, including symlink parents, while allowing a
// not-yet-created target directory. Resolve .. after its preceding component.
pub(crate) fn resolve_target_directory(path: &Path) -> eyre::Result<PathBuf> {
    if !path.is_absolute() {
        eyre::bail!("Cargo target directory must be absolute");
    }
    let mut resolved = PathBuf::new();
    for part in path.components() {
        match part {
            Component::RootDir => resolved.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => {
                resolved.push(name);
                match resolved.symlink_metadata() {
                    Ok(_) => resolved = resolved.canonicalize()?,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            Component::Prefix(_) => eyre::bail!("unsupported target path prefix"),
        }
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, time::SystemTime};
    #[test]
    fn archive_rejects_nested_tracked_cargo_environment() {
        let root = std::env::temp_dir().join(format!(
            "dyndrv-config-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let directory = root.join("member/.cargo");
        fs::create_dir_all(&directory).unwrap();
        for name in CARGO_CONFIG_NAMES {
            let path = directory.join(name);
            fs::write(&path, "[env]\n").unwrap();
            let files = WorkspaceFiles {
                tracked: Some(BTreeMap::from([
                    (PathBuf::new(), BTreeSet::from(["member".into()])),
                    ("member".into(), BTreeSet::from([".cargo".into()])),
                    ("member/.cargo".into(), BTreeSet::from([name.into()])),
                ])),
                outputs: BTreeSet::new(),
                clean: true,
                directories: BTreeMap::new(),
            };
            let view = WorkspaceSource::hybrid_workspace(&root, &files).unwrap();
            assert!(view.nar().is_ok());
            fs::write(&path, "env.SECRET = { value = 'private', force = true }\n").unwrap();
            assert!(
                view.nar()
                    .unwrap_err()
                    .to_string()
                    .contains("cannot be archived")
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn workspace_mirrors_bind_only_declared_sources_and_empty_vcs_markers() {
        let root = std::env::temp_dir().join(format!(
            "dyndrv-mirror-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = root.join("source");
        let target = root.join("target");
        let immutable = root.join("immutable");
        let mirror = root.join("mirror");
        fs::create_dir_all(source.join("src")).unwrap();
        fs::write(source.join("Cargo.toml"), "original manifest").unwrap();
        fs::write(source.join("src/lib.rs"), "original source").unwrap();
        let nar = WorkspaceSource::new(&source, &source, &target)
            .unwrap()
            .nar()
            .unwrap();
        nix_nar::Decoder::new(nar.as_slice())
            .unwrap()
            .unpack(&immutable)
            .unwrap();
        fs::create_dir(&mirror).unwrap();
        for name in ["Cargo.toml", "src"] {
            std::os::unix::fs::symlink(source.join(name), mirror.join(name)).unwrap();
        }
        let make_alias = || WorkspaceAlias::new(&mirror, &source, &target, &immutable);
        assert_eq!(make_alias().unwrap().nar().unwrap(), nar);
        // Live source changes cannot become undeclared bytes in the alias input.
        fs::write(source.join("src/lib.rs"), "later source").unwrap();
        fs::create_dir(mirror.join("target")).unwrap();
        fs::write(mirror.join("target/runtime"), "excluded runtime output").unwrap();
        assert_eq!(make_alias().unwrap().nar().unwrap(), nar);
        for marker in [".git", ".jj"] {
            fs::create_dir(mirror.join(marker)).unwrap();
        }
        let alias = make_alias().unwrap();
        let decoded = root.join("decoded");
        nix_nar::Decoder::new(alias.nar().unwrap().as_slice())
            .unwrap()
            .unpack(&decoded)
            .unwrap();
        assert_eq!(
            fs::read(decoded.join("src/lib.rs")).unwrap(),
            b"original source"
        );
        for empty in ["target", ".git", ".jj"] {
            assert_eq!(fs::read_dir(decoded.join(empty)).unwrap().count(), 0);
        }
        assert!(
            alias
                .input(Utf8Path::from_path(&mirror.join("../source")).unwrap())
                .is_err()
        );
        assert!(alias.input(Utf8Path::from_path(&source).unwrap()).is_err());
        fs::write(mirror.join(".jj/private"), "VCS state").unwrap();
        assert!(make_alias().is_err());
        fs::remove_file(mirror.join(".jj/private")).unwrap();
        let before = make_alias().unwrap().nar().unwrap();
        fs::write(mirror.join("extra"), "auxiliary compiler input").unwrap();
        let with_extra = make_alias().unwrap().nar().unwrap();
        assert_ne!(with_extra, before);
        let extra_copy = root.join("extra-copy");
        nix_nar::Decoder::new(with_extra.as_slice())
            .unwrap()
            .unpack(&extra_copy)
            .unwrap();
        assert_eq!(
            fs::read(extra_copy.join("extra")).unwrap(),
            b"auxiliary compiler input"
        );
        fs::remove_file(mirror.join("extra")).unwrap();
        std::os::unix::fs::symlink(&source, mirror.join("extra")).unwrap();
        assert!(make_alias().is_err());
        fs::remove_file(mirror.join("extra")).unwrap();
        fs::create_dir(mirror.join("extra")).unwrap();
        fs::write(mirror.join("extra/input"), "nested input").unwrap();
        assert!(make_alias().unwrap().nar().is_ok());
        std::os::unix::fs::symlink(&source, mirror.join("extra/link")).unwrap();
        assert!(make_alias().is_err());
        fs::remove_dir_all(mirror.join("extra")).unwrap();
        fs::remove_file(mirror.join("src")).unwrap();
        assert!(make_alias().is_err());
        std::os::unix::fs::symlink(immutable.join("src"), mirror.join("src")).unwrap();
        assert!(make_alias().is_err());
        fs::remove_file(mirror.join("src")).unwrap();
        fs::create_dir(mirror.join("src")).unwrap();
        assert!(make_alias().is_err());
        fs::remove_dir(mirror.join("src")).unwrap();
        std::os::unix::fs::symlink(source.join("src"), mirror.join("src")).unwrap();
        assert!(make_alias().is_ok());
        fs::remove_dir_all(mirror.join("target")).unwrap();
        std::os::unix::fs::symlink(&source, mirror.join("target")).unwrap();
        assert!(make_alias().is_err());
        std::os::unix::fs::symlink(&mirror, root.join("mirror-link")).unwrap();
        assert!(
            WorkspaceAlias::new(&root.join("mirror-link"), &source, &target, &immutable).is_err()
        );
        assert!(WorkspaceAlias::new(&source, &source, &target, &immutable).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn workspace_mirrors_inside_target_bind_the_immutable_source() {
        let temporary = std::env::temp_dir().join(format!(
            "dyndrv-target-mirror-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = temporary.join("source");
        fs::create_dir_all(source.join("src")).unwrap();
        fs::write(source.join("Cargo.toml"), "original manifest").unwrap();
        fs::write(source.join("src/lib.rs"), "original source").unwrap();
        for name in ["target", "build-state"] {
            let target = source.join(name);
            let immutable = temporary.join(format!("immutable-{name}"));
            let nar = WorkspaceSource::new(&source, &source, &target)
                .unwrap()
                .nar()
                .unwrap();
            nix_nar::Decoder::new(nar.as_slice())
                .unwrap()
                .unpack(&immutable)
                .unwrap();
            let mirror = target.join("temporary/checkout");
            fs::create_dir_all(&mirror).unwrap();
            for entry in fs::read_dir(&source).unwrap() {
                let entry = entry.unwrap();
                if entry.file_name() != "target" {
                    std::os::unix::fs::symlink(entry.path(), mirror.join(entry.file_name()))
                        .unwrap();
                }
            }
            let alias = WorkspaceAlias::new(&mirror, &source, &target, &immutable).unwrap();
            assert_eq!(alias.nar().unwrap(), nar);
            assert!(
                WorkspaceAlias::new(&mirror, &source, &source.join("other"), &immutable).is_err()
            );
            assert!(WorkspaceAlias::new(&target, &source, &target, &immutable).is_err());
            fs::remove_file(mirror.join("src")).unwrap();
            std::os::unix::fs::symlink(&immutable, mirror.join("src")).unwrap();
            assert!(WorkspaceAlias::new(&mirror, &source, &target, &immutable).is_err());
            fs::remove_dir_all(target).unwrap();
        }
        fs::remove_dir_all(temporary).unwrap();
    }

    #[test]
    fn snapshots_exclude_target_payload_but_preserve_layout_and_source_identity() {
        let root = std::env::temp_dir().join(format!(
            "dyndrv-snapshot-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = root.join("source");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("Cargo.toml"), "source manifest").unwrap();
        let target = source.join("build/cargo-target");
        let clean = WorkspaceSource::new(&source, &source, &target)
            .unwrap()
            .nar()
            .unwrap();
        fs::create_dir_all(&target).unwrap();
        fs::create_dir(source.join("target")).unwrap();
        fs::write(source.join("target/report"), "runtime report").unwrap();
        fs::write(
            target.join("private-state"),
            "compiler state must not enter source",
        )
        .unwrap();
        std::os::unix::fs::symlink("/unavailable", target.join("ignored-link")).unwrap();
        let layout = WorkspaceSource::new(&source, &source, &target).unwrap();
        assert_eq!(layout.nar().unwrap(), clean);
        let copy = root.join("decoded");
        nix_nar::Decoder::new(clean.as_slice())
            .unwrap()
            .unpack(&copy)
            .unwrap();
        assert!(copy.join("target").is_dir());
        assert!(copy.join("build/cargo-target").is_dir());
        assert_eq!(fs::read_dir(copy.join("target")).unwrap().count(), 0);
        assert_eq!(
            fs::read_dir(copy.join("build/cargo-target"))
                .unwrap()
                .count(),
            0
        );
        assert_eq!(
            fs::read(copy.join("Cargo.toml")).unwrap(),
            b"source manifest"
        );
        fs::write(source.join("Cargo.toml"), "changed source").unwrap();
        assert_ne!(layout.nar().unwrap(), clean);
        assert!(
            layout
                .package(&target.join("private-state"), &source.join("Cargo.toml"))
                .is_err()
        );
        std::os::unix::fs::symlink("Cargo.toml", source.join("source-link")).unwrap();
        assert!(WorkspaceSource::new(&source, &source, &target).is_err());
        fs::remove_file(source.join("source-link")).unwrap();
        fs::remove_dir_all(source.join("target")).unwrap();
        std::os::unix::fs::symlink(&target, source.join("target")).unwrap();
        assert!(WorkspaceSource::new(&source, &source, &target).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn mapping_uses_workspace_relative_paths_and_rejects_escapes_and_state() {
        let root = std::env::temp_dir().join(format!(
            "dyndrv-layout-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let source = root.join("source");
        fs::create_dir_all(source.join("crates/a")).unwrap();
        fs::write(source.join("crates/a/Cargo.toml"), "").unwrap();
        fs::write(source.join("shared.rs"), "").unwrap();
        fs::write(root.join("outside.rs"), "").unwrap();
        let layout = WorkspaceSource::new(&source, &source, &root.join("target")).unwrap();
        let package = layout
            .package(
                &source.join("crates/a/Cargo.toml"),
                &source.join("shared.rs"),
            )
            .unwrap();
        assert_eq!(package.directory, Path::new("crates/a"));
        assert_eq!(package.compiler_input, Path::new("shared.rs"));
        assert!(
            layout
                .package(
                    &source.join("crates/a/Cargo.toml"),
                    &root.join("outside.rs")
                )
                .is_err()
        );
        assert!(WorkspaceSource::new(&root, &source, &root.join("target")).is_err());
        assert!(WorkspaceSource::new(&source, &source, &source.join("target")).is_ok());
        assert!(WorkspaceSource::new(&source, &source, &source).is_err());
        std::os::unix::fs::symlink(&source, root.join("source-alias")).unwrap();
        assert!(
            WorkspaceSource::new(&source, &source, &root.join("source-alias/missing/target"))
                .is_err()
        );
        fs::create_dir(root.join("outside")).unwrap();
        assert!(
            WorkspaceSource::new(
                &source,
                &source,
                &root.join("outside/../source/missing/target")
            )
            .is_err()
        );
        assert!(
            WorkspaceSource::new(
                &source,
                &source,
                &root.join("source-alias/missing/../target")
            )
            .is_err()
        );
        assert!(
            WorkspaceSource::new(&source, &source, &root.join("outside/missing/target")).is_ok()
        );
        fs::create_dir(source.join(".jj")).unwrap();
        assert!(WorkspaceSource::new(&source, &source, &root.join("target")).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cargo_config_environment_check_rejects_env_includes_and_config_aliases() {
        assert!(!cargo_config_has_environment(b"[alias]\nb = \"build --release\"\n").unwrap());
        assert!(
            !cargo_config_has_environment(b"[alias]\nb = [\"build\", \"--release\"]\n").unwrap()
        );
        assert!(cargo_config_has_environment(b"[env]\nSECRET = \"1\"\n").unwrap());
        assert!(cargo_config_has_environment(b"include = [\"extra.toml\"]\n").unwrap());
        assert!(
            cargo_config_has_environment(b"[alias]\nb = \"build --config extra.toml\"\n").unwrap()
        );
        assert!(
            cargo_config_has_environment(b"[alias]\nb = [\"build\", \"--config=extra.toml\"]\n")
                .unwrap()
        );
    }
}
