//! Native Cargo owns the mutable target. Only the promoter writes to Nix.
use super::*;
use crate::source::{WorkspaceFiles, resolve_target_directory};
use serde_json::Value;
use std::os::unix::{fs::DirBuilderExt, process::CommandExt};
#[cfg(target_os = "linux")]
use std::time::Instant;
use std::time::{SystemTime, UNIX_EPOCH};
use stock_compile::{DEPENDENCIES, GENERATED_OUT, safe_artifacts};

pub(in crate::stock_cargo) const WRAPPER: &str = "dyndrv-hybrid-rustc";
pub(in crate::stock_cargo) const SYNCHRONOUS: &str = "CARGO_DYNDRV_HYBRID_SYNCHRONOUS";
mod batch;
mod dep_info;
mod shared_incremental;
mod spool_invocation;
pub(in crate::stock_cargo) use batch::{promote, prune_state};
use shared_incremental::SharedIncremental;
pub(in crate::stock_cargo) use shared_incremental::{
    ROOT_NAME as SHARED_INCREMENTAL_ROOT_NAME, private_root as shared_incremental_root,
    shared_incremental_requested,
};

const SESSION: &str = "CARGO_DYNDRV_HYBRID_SESSION";
const CONFIG: &str = "CARGO_DYNDRV_HYBRID_CONFIG";
const TARGET: &str = "/build/.cargo-dyndrv-target";
const DEP_ROOT: &str = "/build/.cargo-dyndrv-target/deps";
const TRACKED_VIEW: &str = "CARGO_DYNDRV_HYBRID_TRACKED_VIEW";
pub(in crate::stock_cargo) const BUILD_DIR: &str = "CARGO_DYNDRV_HYBRID_BUILD_DIR";
pub(in crate::stock_cargo) const INTERMEDIATE_DIR: &str = "CARGO_DYNDRV_HYBRID_PHYSICAL_BUILD_DIR";
pub(in crate::stock_cargo) const PHYSICAL_TARGET: &str = "CARGO_DYNDRV_HYBRID_PHYSICAL_TARGET";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::stock_cargo) struct Settings {
    socket: PathBuf,
    real_store: PathBuf,
    nix: PathBuf,
    workspace: PathBuf,
    logical_workspace: PathBuf,
    inputs: BTreeSet<PathBuf>,
    #[serde(default)]
    package_store_inputs: BTreeMap<PathBuf, PathBuf>,
    #[serde(default)]
    omitted_names: BTreeSet<String>,
    #[serde(default)]
    omitted_prefixes: Vec<String>,
    #[serde(default)]
    included_names: BTreeSet<String>,
    #[serde(default)]
    allow_untracked_workspace: bool,
}

#[derive(Deserialize, Serialize)]
struct Source {
    path: PathBuf,
    kind: SourceKind,
    expected: StorePath,
}

#[derive(Deserialize, Serialize)]
enum SourceKind {
    Workspace(WorkspaceFiles),
    Generated,
}

pub(in crate::stock_cargo) struct SessionDirectory(PathBuf);

impl Drop for SessionDirectory {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if let Ok(target) = CString::new(self.0.join("ws-tracked").as_os_str().as_bytes()) {
            // SAFETY: the path is NUL terminated and belongs to this session.
            unsafe { libc::umount2(target.as_ptr(), libc::MNT_DETACH) };
        }
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl SessionDirectory {
    /// Lets the wrapper use a shared incremental root that the launcher has
    /// validated and locked for the lifetime of this session.
    pub(in crate::stock_cargo) fn authorize_shared_incremental(
        &self,
        root: &Path,
    ) -> eyre::Result<()> {
        shared_incremental::authorize(&self.0, root)
    }
}

#[derive(Deserialize, Serialize)]
struct Promotion {
    socket: PathBuf,
    real_store: PathBuf,
    nix: PathBuf,
    builder: PathBuf,
    inputs: BTreeSet<StorePath>,
    #[serde(with = "spool_invocation")]
    invocation: Invocation,
    sources: Vec<Source>,
    dependency_drvs: DependencyDrvs,
    provisional_producers: BTreeSet<ProducerReceipt>,
}

#[derive(Debug)]
struct ChangedSource;

impl std::fmt::Display for ChangedSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("source changed before promotion")
    }
}

impl std::error::Error for ChangedSource {}

#[derive(Debug)]
struct CompileFailed;

impl std::fmt::Display for CompileFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("compiler failed in the promotion sandbox")
    }
}

impl std::error::Error for CompileFailed {}

type Dependencies = BTreeMap<PathBuf, PathBuf>;

#[derive(Clone, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
struct ProducerReceipt {
    session: PathBuf,
    owner: StorePath,
}

impl ProducerReceipt {
    fn path(&self, state: &Path) -> eyre::Result<PathBuf> {
        let key = Backend::digest(&serde_json::to_vec(self)?);
        Ok(state.join("confirmed-producers").join(key))
    }

    fn save(&self, state: &Path) -> eyre::Result<()> {
        let path = self.path(state)?;
        owned_directory(path.parent().expect("confirmation has a parent"))?;
        save(&path, self)
    }

    fn validate_all(receipts: &BTreeSet<Self>, state: &Path) -> eyre::Result<()> {
        for receipt in receipts {
            if !receipt
                .path(state)?
                .symlink_metadata()
                .is_ok_and(|info| info.is_file())
            {
                return Err(ChangedSource.into());
            }
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
struct PendingUnit {
    pid: u32,
    receipt: ProducerReceipt,
    dependencies: Dependencies,
    drvs: DependencyDrvs,
    provisional_producers: BTreeSet<ProducerReceipt>,
}

enum Origin {
    Store(StorePath, DependencyDrvs),
    Spooled(
        StorePath,
        Dependencies,
        DependencyDrvs,
        BTreeSet<ProducerReceipt>,
    ),
    Pending(PendingUnit),
}

struct PendingFile(PathBuf);

impl Drop for PendingFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn stamp(path: &Path) -> io::Result<[i128; 5]> {
    let m = path.symlink_metadata()?;
    if !m.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    Ok([
        m.dev().into(),
        m.ino().into(),
        m.size().into(),
        i128::from(m.mtime()) * 1_000_000_000 + i128::from(m.mtime_nsec()),
        i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec()),
    ])
}

fn atomic(path: &Path, write: impl FnOnce(&Path) -> eyre::Result<()>) -> eyre::Result<()> {
    let tmp = path.with_extension(format!("dyndrv-{}.tmp", process::id()));
    let result = write(&tmp).and_then(|()| Ok(fs::rename(&tmp, path)?));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

fn save(path: &Path, value: &impl Serialize) -> eyre::Result<()> {
    atomic(path, |tmp| Backend::write_json(tmp, value))
}

pub(in crate::stock_cargo) fn state() -> eyre::Result<PathBuf> {
    let path = if let Some(path) = std::env::var_os("CARGO_DYNDRV_STATE").filter(|p| !p.is_empty())
    {
        PathBuf::from(path)
    } else {
        // Resolve the effective user rather than trusting a caller-supplied USER.
        let uid = unsafe { libc::geteuid() };
        // SAFETY: this single-threaded command copies the returned identity before another NSS call.
        let entry = unsafe { libc::getpwuid(uid) };
        let common = (!entry.is_null()).then(|| {
            let name = unsafe { std::ffi::CStr::from_ptr((*entry).pw_name) };
            Path::new("/common/build-cache").join(OsStr::from_bytes(name.to_bytes()))
        });
        if let Some(common) = common.filter(|p| {
            p.is_dir()
                && CString::new(p.as_os_str().as_bytes())
                    .is_ok_and(|p| unsafe { libc::access(p.as_ptr(), W_OK) } == 0)
        }) {
            common.join("cargo-dyndrv")
        } else {
            std::env::var_os("XDG_STATE_HOME")
                .map(PathBuf::from)
                .or_else(|| std::env::home_dir().map(|p| p.join(".local/state")))
                .ok_or_else(|| eyre::eyre!("cannot determine cargo-dyndrv state directory"))?
                .join("cargo-dyndrv")
        }
    };
    Ok(std::path::absolute(path)?)
}

fn state_lock(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(O_NOFOLLOW)
        .open(path)
}

fn owned_directory(path: &Path) -> eyre::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    jobserver::Broker::directory(path)?;
    Ok(())
}

impl Settings {
    fn allows_session_environment(&self, name: &str) -> bool {
        if Self::cargo_environment(name)
            || name.starts_with("CARGO_PKG_")
            || name.starts_with("CARGO_MANIFEST_")
        {
            return false;
        }
        matches!(
            name,
            "PATH"
                | "HOME"
                | "USER"
                | "LOGNAME"
                | "TMPDIR"
                | "TERM"
                | "LANG"
                | "SOURCE_DATE_EPOCH"
                | "EXTRA_MACOS_LIBS_FOR_GNU_GCC"
        ) || AMBIENT.contains(&name)
            || [
                "LC_",
                "CARGO",
                "RUST",
                "CC",
                "CXX",
                "AR",
                "RANLIB",
                "LD",
                "NM",
                "STRIP",
                "OBJCOPY",
                "CFLAGS",
                "CXXFLAGS",
                "CPPFLAGS",
                "LDFLAGS",
                "PKG_CONFIG",
                "OPENSSL_",
                "PYO3_",
                "PYTHON",
                "CMAKE_",
                "BINDGEN_",
                "LIBCLANG_",
                "PROTOC",
                "DEP_",
                "NIX_",
                "SYMBOLICA_LICENSE",
            ]
            .iter()
            .any(|prefix| name.starts_with(prefix))
            || self.included_names.contains(name)
            || self.omitted_names.contains(name)
            || self
                .omitted_prefixes
                .iter()
                .any(|prefix| name.starts_with(prefix))
    }

    pub(in crate::stock_cargo) fn environment(&self) -> BTreeMap<OsString, OsString> {
        std::env::vars_os()
            .filter(|(name, _)| {
                name.to_str()
                    .is_some_and(|name| self.allows_session_environment(name))
            })
            .collect()
    }

    pub(in crate::stock_cargo) fn apply(
        command: &mut Command,
        config: &Path,
        state: &Path,
        builder: &builder::Pin,
    ) -> eyre::Result<SessionDirectory> {
        owned_directory(state)?;
        // Cargo's wrapper is this driver, never the sandbox builder.
        let executable = std::env::current_exe()?;
        // Store paths already identify immutable binaries. Only a locally built
        // driver needs its executable contents hashed.
        let digest = if executable.starts_with("/nix/store") {
            Backend::digest(executable.as_os_str().as_bytes())
        } else {
            Backend::digest(&fs::read(&executable)?)
        };
        let wrapper = state.join(format!("{WRAPPER}-{}", &digest[..16]));
        if fs::read_link(&wrapper).ok().as_ref() != Some(&executable) {
            atomic(&wrapper, |tmp| Ok(unix_fs::symlink(executable, tmp)?))?;
        }
        let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path = state.join(format!("session-{}-{unique}", process::id()));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        let session = SessionDirectory(path);
        builder.save(&session.0)?;
        command
            .env("RUSTC_WRAPPER", wrapper)
            .env(CONFIG, config)
            .env(SESSION, &session.0)
            .env("CARGO_DYNDRV_STATE", state);
        Ok(session)
    }

    fn cargo_environment(name: &str) -> bool {
        matches!(
            name,
            "CARGO_CRATE_NAME"
                | "CARGO_BIN_NAME"
                | "CARGO_PRIMARY_PACKAGE"
                | "CARGO_MANIFEST_DIR"
                | "CARGO_MANIFEST_PATH"
                | "CARGO_MANIFEST_LINKS"
                | "CARGO_PKG_VERSION"
                | "CARGO_PKG_VERSION_MAJOR"
                | "CARGO_PKG_VERSION_MINOR"
                | "CARGO_PKG_VERSION_PATCH"
                | "CARGO_PKG_VERSION_PRE"
                | "CARGO_PKG_AUTHORS"
                | "CARGO_PKG_NAME"
                | "CARGO_PKG_DESCRIPTION"
                | "CARGO_PKG_HOMEPAGE"
                | "CARGO_PKG_REPOSITORY"
                | "CARGO_PKG_LICENSE"
                | "CARGO_PKG_LICENSE_FILE"
                | "CARGO_PKG_RUST_VERSION"
                | "CARGO_PKG_README"
        ) || ["CARGO_BIN_EXE_", "CARGO_CFG_", "CARGO_FEATURE_"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
    }

    pub(in crate::stock_cargo) fn workspace(&self) -> &Path {
        &self.workspace
    }

    pub(in crate::stock_cargo) fn workspace_files(
        &self,
        session: &SessionDirectory,
        command: &mut Command,
        outputs: &[PathBuf],
        mounted: bool,
    ) {
        command.env_remove(TRACKED_VIEW);
        let prepare = || -> eyre::Result<Option<PathBuf>> {
            let Some(files) =
                WorkspaceFiles::scan(&self.workspace, outputs, self.allow_untracked_workspace)?
            else {
                return Ok(None);
            };
            let mut view = None;
            if files.is_tracked() && files.clean {
                #[cfg(target_os = "linux")]
                {
                    if !mounted {
                        let physical = self.workspace.metadata()?;
                        let logical = self.logical_workspace.metadata()?;
                        if (physical.dev(), physical.ino()) != (logical.dev(), logical.ino()) {
                            bail!("hybrid workspace binding does not match its tracked source");
                        }
                        source_wrap::overlay::private_namespace()?;
                    }
                    let target = session.0.join("ws-tracked");
                    // The whiteout layer also suppresses names in readdir.
                    let mask = session.0.join("mask");
                    let started = Instant::now();
                    let probe = files.prepare_mask(&self.workspace, &mask)?;
                    source_wrap::overlay::mount_overlay(
                        &self.workspace,
                        &target,
                        &session.0,
                        Some(&mask),
                    )?;
                    match target.join(probe).symlink_metadata() {
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Ok(_) => {
                            bail!("kernel overlayfs does not hide lower-layer userxattr whiteouts")
                        }
                        Err(error) => return Err(error.into()),
                    }
                    trace(&format!(
                        "tracked view setup ns: {}",
                        started.elapsed().as_nanos()
                    ));
                    view = Some(target);
                }
            }
            save(&session.0.join("workspace-files.json"), &files)?;
            Ok(view)
        };
        match prepare() {
            Ok(Some(view)) => {
                command.env(TRACKED_VIEW, view);
            }
            Ok(None) => {}
            Err(error) => trace(&format!("workspace view unavailable: {error}")),
        }
    }

    fn store_file(&self, path: &Path) -> eyre::Result<PathBuf> {
        Backend::store_path(path)?;
        if path.components().any(|part| part == Component::ParentDir) {
            bail!("store path traversal");
        }
        Ok(self.real_store.join(path.strip_prefix("/")?))
    }
}

impl Source {
    fn view(path: &Path, kind: &SourceKind) -> eyre::Result<WorkspaceSource> {
        match kind {
            SourceKind::Workspace(files) => WorkspaceSource::hybrid_workspace(path, files),
            SourceKind::Generated => Ok(WorkspaceSource::generated_dir(path)),
        }
    }

    fn workspace(
        settings: &Settings,
        state: &Path,
        files: Option<&WorkspaceFiles>,
    ) -> eyre::Result<Self> {
        let files = files.ok_or_else(|| eyre::eyre!("missing hybrid workspace listing"))?;
        if !files.unchanged(&settings.workspace)
            || files.is_tracked() && std::env::var_os(TRACKED_VIEW).is_none()
        {
            bail!("workspace is not eligible for tracked-only compilation");
        }
        Self::capture(
            settings.workspace.clone(),
            SourceKind::Workspace(files.clone().for_capture()),
            state,
        )
    }

    fn capture(path: PathBuf, kind: SourceKind, state: &Path) -> eyre::Result<Self> {
        let capture_started = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as i128;
        let racy_threshold = capture_started - 1_000_000_000;
        let stable = |signature: &[(PathBuf, [i128; 5])]| {
            signature
                .iter()
                .all(|(_, info)| info[3] < racy_threshold && info[4] < racy_threshold)
        };
        let view = Self::view(&path, &kind)?;
        let signature = view.signature()?;
        let key = Backend::digest(&serde_json::to_vec(&(&path, &kind))?);
        let directory = state.join("source-signatures");
        owned_directory(&directory)?;
        let cache = directory.join(key);
        let digest = Backend::digest(&serde_json::to_vec(&signature)?);
        let expected = if stable(&signature)
            && let Ok(bytes) = fs::read(&cache)
            && let Ok((cached, expected)) = serde_json::from_slice::<(String, StorePath)>(&bytes)
            && cached == digest
        {
            expected
        } else {
            let expected = store::prepared_nar_path(&view.nar()?);
            let verified = Self::view(&path, &kind)?.signature()?;
            if signature != verified {
                bail!("source changed during compilation input capture");
            }
            if stable(&verified) {
                save(&cache, &(&digest, &expected))?;
            }
            expected
        };
        Ok(Self {
            path,
            kind,
            expected,
        })
    }
}

impl Origin {
    fn sidecar(path: &Path) -> PathBuf {
        let mut name = path.as_os_str().to_owned();
        name.push(".dyndrv-origin");
        name.into()
    }

    fn read(path: &Path) -> eyre::Result<Self> {
        let read = || -> eyre::Result<Self> {
            let body = fs::read(Self::sidecar(path))?;
            let mut records = body.splitn(2, |b| *b == b'\n');
            let address = records.next().unwrap_or_default();
            let receipt = records
                .next()
                .ok_or_else(|| eyre::eyre!("missing artifact stamp"))?;
            let (owner, spooled) = if let Some(owner) = address.strip_prefix(b"store:") {
                (owner, false)
            } else if let Some(owner) = address.strip_prefix(b"spooled:") {
                (owner, true)
            } else {
                bail!("local dependency");
            };
            let owner = Backend::store_path(Path::new(OsStr::from_bytes(owner)))?;
            if spooled {
                let (saved, dependencies, drvs, producers): (
                    [i128; 5],
                    Dependencies,
                    DependencyDrvs,
                    BTreeSet<ProducerReceipt>,
                ) = serde_json::from_slice(receipt)?;
                if saved != stamp(path)? {
                    bail!("artifact was replaced");
                }
                Ok(Self::Spooled(owner, dependencies, drvs, producers))
            } else {
                let (saved, drvs): ([i128; 5], DependencyDrvs) = serde_json::from_slice(receipt)?;
                if saved != stamp(path)? {
                    bail!("artifact was replaced");
                }
                Ok(Self::Store(owner, drvs))
            }
        };
        read().or_else(|error| Self::pending(path).ok_or(error))
    }

    fn pending_path(directory: &Path, stem: &[u8]) -> PathBuf {
        directory.join(OsStr::from_bytes(
            &[b".dyndrv-pending-", stem, b".json"].concat(),
        ))
    }

    fn pending(path: &Path) -> Option<Self> {
        let directory = path.parent()?;
        let stem = path.file_stem()?.as_bytes();
        let name = path.file_name()?;
        let session = PathBuf::from(std::env::var_os(SESSION)?);
        stamp(path).ok()?;
        for stem in [Some(stem), stem.strip_prefix(b"lib")]
            .into_iter()
            .flatten()
        {
            let Ok(bytes) = fs::read(Self::pending_path(directory, stem)) else {
                continue;
            };
            let Ok(unit) = serde_json::from_slice::<PendingUnit>(&bytes) else {
                continue;
            };
            if unit.receipt.session != session || unit.pid <= 1 || unit.pid > i32::MAX as u32 {
                continue;
            }
            let address = unit
                .receipt
                .owner
                .to_absolute_path(&StoreDir::default())
                .join("artifacts")
                .join(name);
            // SAFETY: signal 0 only checks whether the positive PID is live.
            if unsafe { libc::kill(unit.pid as i32, 0) } == 0
                && unit.dependencies.get(&Path::new(DEP_ROOT).join(name)) == Some(&address)
            {
                return Some(Self::Pending(unit));
            }
        }
        None
    }

    fn write(path: &Path, origin: Option<&Self>) -> eyre::Result<()> {
        let mut bytes = if let Some(origin) = origin {
            let (prefix, owner) = match origin {
                Self::Store(owner, _) => ("store", owner),
                Self::Spooled(owner, ..) => ("spooled", owner),
                Self::Pending(_) => bail!("cannot stamp an unconfirmed producer"),
            };
            format!(
                "{prefix}:{}\n",
                owner.to_absolute_path(&StoreDir::default()).display()
            )
            .into_bytes()
        } else {
            b"local\n".to_vec()
        };
        match origin {
            Some(Self::Store(_, drvs)) => serde_json::to_writer(&mut bytes, &(stamp(path)?, drvs))?,
            Some(Self::Spooled(_, dependencies, drvs, producers)) => {
                serde_json::to_writer(&mut bytes, &(stamp(path)?, dependencies, drvs, producers))?
            }
            Some(Self::Pending(_)) | None => {}
        }
        atomic(&Self::sidecar(path), |tmp| Ok(fs::write(tmp, bytes)?))
    }
}

struct Rustc<'a> {
    program: &'a OsStr,
    args: &'a [OsString],
    out: PathBuf,
    externs: BTreeMap<PathBuf, Origin>,
    search: Vec<PathBuf>,
    package: PathBuf,
    crate_name: &'a OsStr,
    extra: &'a [u8],
}

impl<'a> Rustc<'a> {
    fn inspect(program: &'a OsStr, args: &'a [OsString]) -> eyre::Result<Self> {
        Self::store_compiler(program)?;
        let package = PathBuf::from(
            std::env::var_os("CARGO_MANIFEST_DIR").ok_or_else(|| eyre::eyre!("missing package"))?,
        );
        let mut out = None;
        let mut crate_name = None;
        let mut extra = b"".as_slice();
        let mut search = Vec::new();
        let mut externs = BTreeMap::new();
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            match arg.as_bytes() {
                b"--out-dir" => out = iter.next().map(PathBuf::from),
                b"--crate-name" => crate_name = iter.next().map(OsString::as_os_str),
                b"--extern" => {
                    if let Some((_, file)) = Self::extern_file(iter.next())? {
                        externs.insert(file.to_path_buf(), Origin::read(file)?);
                    }
                }
                b"-L" => {
                    let path = iter
                        .next()
                        .and_then(|v| v.as_bytes().strip_prefix(b"dependency="))
                        .ok_or_else(|| eyre::eyre!("non-Rust library search path"))?;
                    search.push(PathBuf::from(OsStr::from_bytes(path)));
                }
                b"-C" => {
                    if let Some(value) = iter
                        .next()
                        .and_then(|v| v.as_bytes().strip_prefix(b"extra-filename="))
                    {
                        extra = value;
                    }
                }
                b"-o" | b"-" => bail!("non-Cargo artifact layout"),
                other
                    if other.starts_with(b"-L")
                        || other.starts_with(b"@")
                        || other.starts_with(b"--extern=")
                        || other.starts_with(b"--out-dir=")
                        || other
                            .strip_prefix(b"--emit=")
                            .is_some_and(|emit| emit.contains(&b'=')) =>
                {
                    bail!("unsupported compiler argument layout")
                }
                _ => {}
            }
        }
        let out = out
            .filter(|p| p.is_absolute())
            .ok_or_else(|| eyre::eyre!("missing absolute out-dir"))?;
        if search.iter().any(|path| !path.is_absolute()) {
            bail!("relative dependency search");
        }
        Ok(Self {
            program,
            args,
            out,
            externs,
            search,
            package,
            crate_name: crate_name.ok_or_else(|| eyre::eyre!("missing crate name"))?,
            extra,
        })
    }

    fn store_compiler(program: &OsStr) -> eyre::Result<()> {
        if Path::new(program).file_name() != Some(OsStr::new("rustc")) {
            bail!("compiler driver runs natively");
        }
        Tool::bound(&StoreDir::default(), Path::new(program))?;
        Ok(())
    }

    fn extern_file(value: Option<&OsString>) -> eyre::Result<Option<(&[u8], &Path)>> {
        let value = value
            .ok_or_else(|| eyre::eyre!("missing extern"))?
            .as_bytes();
        if value == b"proc_macro" {
            return Ok(None);
        }
        let at = value
            .iter()
            .position(|b| *b == b'=')
            .ok_or_else(|| eyre::eyre!("extern without artifact"))?;
        let (name, file) = (&value[..at], &value[at + 1..]);
        let file = Path::new(OsStr::from_bytes(file));
        if !file.is_absolute() || file.file_name().is_none() {
            bail!("invalid extern artifact");
        }
        Ok(Some((name, file)))
    }

    fn dependencies(
        &self,
        settings: &Settings,
    ) -> eyre::Result<(Dependencies, DependencyDrvs, BTreeSet<ProducerReceipt>)> {
        let mut drvs = BTreeMap::new();
        let mut files = BTreeMap::new();
        let mut loaded = BTreeSet::new();
        let mut producers = BTreeSet::new();
        for (file, origin) in &self.externs {
            let (owner, provenance, dependencies) = match origin {
                Origin::Store(owner, drvs) => (owner, drvs, None),
                Origin::Spooled(owner, dependencies, drvs, inherited) => {
                    producers.extend(inherited.iter().cloned());
                    (owner, drvs, Some(dependencies))
                }
                Origin::Pending(unit) => {
                    producers.insert(unit.receipt.clone());
                    producers.extend(unit.provisional_producers.iter().cloned());
                    (&unit.receipt.owner, &unit.drvs, Some(&unit.dependencies))
                }
            };
            let root = owner.to_absolute_path(&StoreDir::default());
            if loaded.insert(owner) {
                for (output, drv) in provenance {
                    if drvs
                        .insert(output.clone(), drv.clone())
                        .is_some_and(|old| old != *drv)
                    {
                        bail!("conflicting dependency derivation identities");
                    }
                }
                match dependencies {
                    Some(dependencies) => {
                        for (path, backing) in dependencies {
                            Self::merge(&mut files, path.clone(), backing.clone())?;
                        }
                    }
                    None => {
                        let physical = settings.store_file(&root)?;
                        let inherited: Dependencies =
                            serde_json::from_slice(&fs::read(physical.join(DEPENDENCIES))?)?;
                        for (path, backing) in inherited {
                            Self::merge(&mut files, path, backing)?;
                        }
                        for artifact in fs::read_dir(physical.join("artifacts"))? {
                            let artifact = artifact?;
                            if artifact.file_type()?.is_file()
                                && Self::extern_artifact(&artifact.path())
                            {
                                let name = artifact.file_name();
                                Self::merge(
                                    &mut files,
                                    Path::new(DEP_ROOT).join(&name),
                                    root.join("artifacts").join(name),
                                )?;
                            }
                        }
                    }
                }
            }
            let name = file.file_name().unwrap();
            if files.get(&Path::new(DEP_ROOT).join(name))
                != Some(&root.join("artifacts").join(name))
            {
                bail!("compiler result does not own its extern");
            }
        }
        let owners = files
            .values()
            .map(|input| Backend::store_path(input))
            .collect::<eyre::Result<BTreeSet<_>>>()?;
        if owners.iter().any(|owner| !drvs.contains_key(owner)) {
            bail!("missing dependency derivation identity");
        }
        drvs.retain(|output, _| owners.contains(output));
        Ok((files, drvs, producers))
    }

    fn extern_artifact(path: &Path) -> bool {
        matches!(
            path.extension().and_then(OsStr::to_str),
            Some("rlib" | "rmeta" | "so" | "dylib" | "dll")
        )
    }

    fn has_spooled_externs(&self) -> bool {
        self.externs
            .values()
            .any(|origin| matches!(origin, Origin::Spooled(..) | Origin::Pending(_)))
    }

    fn emits(&self, kind: &[u8]) -> bool {
        self.args
            .iter()
            .filter_map(|arg| arg.as_bytes().strip_prefix(b"--emit="))
            .flat_map(|emit| emit.split(|byte| *byte == b','))
            .any(|emit| emit == kind)
    }

    fn artifact_names(&self) -> eyre::Result<BTreeSet<OsString>> {
        let mut names = BTreeSet::new();
        let mut add = |prefix: &[u8], suffix: &[u8]| {
            names.insert(OsString::from_vec(
                [prefix, self.crate_name.as_bytes(), self.extra, suffix].concat(),
            ));
        };
        for emit in self
            .args
            .iter()
            .filter_map(|arg| arg.as_bytes().strip_prefix(b"--emit="))
            .flat_map(|emit| emit.split(|byte| *byte == b','))
        {
            match emit {
                b"dep-info" => {
                    add(b"", b".d");
                }
                b"metadata" => {
                    add(b"lib", b".rmeta");
                }
                b"link" => {}
                _ => bail!("unsupported compiler emit kind"),
            }
        }
        if self.emits(b"link") {
            let target = self
                .args
                .windows(2)
                .find(|pair| pair[0] == "--target")
                .map(|pair| pair[1].to_string_lossy());
            let windows = target
                .as_ref()
                .is_some_and(|target| target.contains("-windows"));
            let apple = target
                .as_ref()
                .map_or(cfg!(target_vendor = "apple"), |target| {
                    target.contains("-apple-")
                });
            let types: Vec<_> = self
                .args
                .windows(2)
                .filter(|pair| pair[0] == "--crate-type")
                .flat_map(|pair| pair[1].as_bytes().split(|byte| *byte == b','))
                .collect();
            let types = if types.is_empty() || self.args.iter().any(|arg| arg == "--test") {
                vec![b"bin".as_slice()]
            } else {
                types
            };
            for kind in types {
                match kind {
                    b"bin" => {
                        add(b"", if windows { b".exe" } else { b"" });
                    }
                    b"lib" | b"rlib" => {
                        add(b"lib", b".rlib");
                    }
                    b"proc-macro" | b"dylib" | b"cdylib" if windows => {
                        add(b"", b".dll");
                    }
                    b"proc-macro" | b"dylib" | b"cdylib" => {
                        add(b"lib", if apple { b".dylib" } else { b".so" });
                    }
                    b"staticlib" if !windows => {
                        add(b"lib", b".a");
                    }
                    _ => bail!("unsupported compiler crate type"),
                }
            }
        }
        if names.is_empty()
            || names
                .iter()
                .any(|name| Path::new(name).file_name() != Some(name))
        {
            bail!("compiler has no supported outputs");
        }
        Ok(names)
    }

    fn pending_unit(
        &self,
        promotion: &Promotion,
        owner: StorePath,
        drvs: DependencyDrvs,
        session: PathBuf,
    ) -> eyre::Result<(PendingUnit, PendingFile)> {
        let root = owner
            .to_absolute_path(&StoreDir::default())
            .join("artifacts");
        let mut dependencies = promotion.invocation.dependencies.clone();
        for name in self.artifact_names()? {
            let artifact = Path::new(DEP_ROOT).join(&name);
            if Self::extern_artifact(&artifact) {
                Self::merge(&mut dependencies, artifact, root.join(&name))?;
            }
            match fs::remove_file(Origin::sidecar(&self.out.join(name))) {
                Ok(()) => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        let base = [self.crate_name.as_bytes(), self.extra].concat();
        let path = Origin::pending_path(&self.out, &base);
        let unit = PendingUnit {
            pid: process::id(),
            receipt: ProducerReceipt { session, owner },
            dependencies,
            drvs,
            provisional_producers: promotion.provisional_producers.clone(),
        };
        fs::create_dir_all(&self.out)?;
        save(&path, &unit)?;
        Ok((unit, PendingFile(path)))
    }

    fn merge(
        files: &mut BTreeMap<PathBuf, PathBuf>,
        path: PathBuf,
        backing: PathBuf,
    ) -> eyre::Result<()> {
        if let Some(previous) = files.insert(path, backing.clone())
            && previous != backing
        {
            bail!("conflicting extern artifact owners");
        }
        Ok(())
    }

    fn arguments(&self) -> eyre::Result<Vec<OsString>> {
        let mut normalized = Vec::new();
        let mut iter = self.args.iter();
        let keep_linker = Backend::links_dependencies(self.args);
        while let Some(arg) = iter.next() {
            match arg.as_bytes() {
                b"--diagnostic-width" | b"--color" => {
                    iter.next();
                }
                flag if flag.starts_with(b"--diagnostic-width=")
                    || flag.starts_with(b"--color=") => {}
                b"--out-dir" => {
                    iter.next();
                    normalized.extend(["--out-dir".into(), DEP_ROOT.into()]);
                }
                b"--extern" => {
                    let value = iter.next();
                    let normalized_value = if let Some((name, path)) = Self::extern_file(value)? {
                        let file = Path::new(DEP_ROOT).join(path.file_name().unwrap());
                        OsString::from_vec([name, b"=", file.as_os_str().as_bytes()].concat())
                    } else {
                        value.unwrap().clone()
                    };
                    normalized.extend(["--extern".into(), normalized_value]);
                }
                b"-L" => {
                    iter.next();
                    // The complete dependency closure is made available in a single directory.
                    if !normalized
                        .iter()
                        .any(|v| v == concat!("dependency=", "/build/.cargo-dyndrv-target/deps"))
                    {
                        normalized.extend(["-L".into(), format!("dependency={DEP_ROOT}").into()]);
                    }
                }
                codegen => {
                    let value = if matches!(codegen, b"-C" | b"--codegen") {
                        iter.next().map(|v| v.as_bytes())
                    } else {
                        codegen
                            .strip_prefix(b"-C")
                            .or_else(|| codegen.strip_prefix(b"--codegen="))
                    };
                    if let Some(value) = value {
                        if let Some(path) = value.strip_prefix(b"incremental=") {
                            if path.is_empty() {
                                bail!("missing incremental directory");
                            }
                            normalized.extend([
                                "-C".into(),
                                format!("incremental={TARGET}/incremental").into(),
                            ]);
                        } else if keep_linker
                            || !(value.starts_with(b"linker=") || value.starts_with(b"link-arg="))
                        {
                            normalized.extend(["-C".into(), OsString::from_vec(value.to_vec())]);
                        }
                    } else {
                        normalized.push(arg.clone());
                    }
                }
            }
        }
        Ok(normalized)
    }

    fn is_workspace_unit(&self, settings: &Settings) -> bool {
        self.package.starts_with(&settings.logical_workspace)
            && !settings.package_store_inputs.contains_key(&self.package)
    }

    fn validate_tracked_io(&self, workspace: &Path) -> eyre::Result<()> {
        let directories = [BUILD_DIR, "CARGO_TARGET_DIR", "OUT_DIR"]
            .into_iter()
            .filter_map(std::env::var_os)
            .map(PathBuf::from);
        let incremental = self.args.iter().filter_map(|arg| {
            let bytes = arg.as_bytes();
            let value = bytes
                .strip_prefix(b"-C")
                .or_else(|| bytes.strip_prefix(b"--codegen="))
                .unwrap_or(bytes);
            value
                .strip_prefix(b"incremental=")
                .map(OsStr::from_bytes)
                .map(PathBuf::from)
        });
        let writable: Vec<_> = directories.chain(incremental).collect();
        for path in std::iter::once(&self.out)
            .chain(&self.search)
            .chain(self.externs.keys())
            .chain(&writable)
        {
            let absolute = std::path::absolute(path)?;
            if absolute.starts_with(workspace)
                || absolute
                    .canonicalize()
                    .or_else(|error| {
                        if error.kind() == ErrorKind::NotFound {
                            resolve_target_directory(&absolute)
                        } else {
                            Err(error.into())
                        }
                    })?
                    .starts_with(workspace)
            {
                bail!("compiler inputs or outputs overlap the tracked workspace view");
            }
        }
        Ok(())
    }

    fn plan(
        &self,
        settings: &Settings,
        state: &Path,
        files: Option<&WorkspaceFiles>,
        builder: Option<&Path>,
        driver: Option<&StorePath>,
    ) -> eyre::Result<Promotion> {
        self.artifact_names()?;
        let cwd = std::env::current_dir()?;
        Backend::scratch(&self.package).or_else(|error| {
            if self.package.starts_with("/nix/store") {
                Ok(())
            } else {
                Err(error)
            }
        })?;
        if !(cwd == self.package
            || cwd == settings.logical_workspace && self.package.starts_with(&cwd))
            || !self.package.join("Cargo.toml").is_file()
        {
            bail!("compiler must run at its package or workspace root");
        }
        let builder = builder.ok_or_else(|| {
            eyre::eyre!("a driver outside the Nix store needs a configured sandbox builder")
        })?;
        let store_dir = StoreDir::default();
        let (dependencies, dependency_drvs, provisional_producers) = self.dependencies(settings)?;
        let mut args = self.arguments()?;
        let target = PathBuf::from(TARGET);
        let output = CompilerOutput::from_args(&args, &target)?;
        let mut sources = Vec::new();
        let (destination, input) =
            if let Some(input) = settings.package_store_inputs.get(&self.package) {
                let source = self.package.metadata()?;
                let input_stat = input.metadata()?;
                if source.dev() != input_stat.dev() || source.ino() != input_stat.ino() {
                    bail!("vendor binding does not match the immutable package");
                }
                Backend::store_path(input)?;
                (self.package.clone(), input.clone())
            } else if self.is_workspace_unit(settings) {
                if files.is_some_and(WorkspaceFiles::is_tracked) {
                    self.validate_tracked_io(&settings.logical_workspace)?;
                }
                let source = Source::workspace(settings, state, files)?;
                let input = source.expected.to_absolute_path(&store_dir);
                sources.push(source);
                (settings.logical_workspace.clone(), input)
            } else {
                let physical = self.package.canonicalize()?;
                Backend::store_path(&physical)?;
                (self.package.clone(), physical)
            };
        let mut trees = BTreeMap::from([(destination, input)]);
        let mut script_environment = BTreeMap::new();
        if let Some(out) = std::env::var_os("OUT_DIR").map(PathBuf::from) {
            let physical = [
                (BUILD_DIR, INTERMEDIATE_DIR),
                ("CARGO_TARGET_DIR", PHYSICAL_TARGET),
            ]
            .iter()
            .find_map(|(logical, physical)| {
                let logical = std::env::var_os(logical)?;
                let prefix = out.strip_prefix(logical).ok()?;
                let physical = std::env::var_os(physical)?;
                Some(PathBuf::from(physical).join(prefix))
            })
            .ok_or_else(|| eyre::eyre!("OUT_DIR lies outside the owned build directory"))?;
            if out.canonicalize()? != out || physical.canonicalize()? != physical {
                bail!("OUT_DIR must be a real directory in the owned build directory");
            }
            let script_output = physical.parent().unwrap().join("output");
            if let Ok(bytes) = fs::read(script_output) {
                for line in bytes.split(|byte| *byte == b'\n') {
                    let line = line.strip_suffix(b"\r").unwrap_or(line);
                    if let Some(pair) = line
                        .strip_prefix(b"cargo:rustc-env=")
                        .or_else(|| line.strip_prefix(b"cargo::rustc-env="))
                        && let Some(index) = pair.iter().position(|byte| *byte == b'=')
                    {
                        script_environment
                            .insert(pair[..index].to_vec(), pair[index + 1..].to_vec());
                    }
                }
            }
            args.push(format!("--remap-path-prefix={GENERATED_OUT}=/cargo-dyndrv-out").into());
            let source = Source::capture(physical, SourceKind::Generated, state)?;
            trees.insert(
                PathBuf::from(GENERATED_OUT),
                source.expected.to_absolute_path(&store_dir),
            );
            sources.push(source);
        }
        let incremental = incremental::State::from_args(&args, &target, &output)?;
        let mut inputs = settings
            .inputs
            .iter()
            .map(|path| Backend::store_path(path))
            .collect::<eyre::Result<BTreeSet<_>>>()?;
        let mut environment = Vec::new();
        for (name, value) in std::env::vars_os() {
            let name = name
                .to_str()
                .ok_or_else(|| eyre::eyre!("non-UTF8 environment name"))?;
            let included = settings.included_names.contains(name);
            if AMBIENT.contains(&name)
                || settings.omitted_names.contains(name)
                || !included
                    && (OMITTED.contains(&name)
                        || settings
                            .omitted_prefixes
                            .iter()
                            .any(|prefix| name.starts_with(prefix)))
                || CARGO_SESSION_ENVIRONMENT.contains(&name)
                || name.starts_with("CARGO_DYNDRV_")
                || name.starts_with("SYMBOLICA_LICENSE")
                || name.ends_with("_RUNNER") && name.starts_with("CARGO_TARGET_")
            {
                continue;
            }
            if !Settings::cargo_environment(name)
                && !matches!(
                    name,
                    "OUT_DIR"
                        | "LD_LIBRARY_PATH"
                        | "PATH"
                        | "RUSTC_BOOTSTRAP"
                        | "SOURCE_DATE_EPOCH"
                )
                && !included
                && !script_environment
                    .get(name.as_bytes())
                    .is_some_and(|printed| printed == value.as_bytes())
            {
                continue;
            }
            let mut value = value.into_vec();
            if name == "OUT_DIR" {
                value = GENERATED_OUT.as_bytes().to_vec();
            } else if name == "PATH" {
                let path = std::env::join_paths(
                    std::env::split_paths(OsStr::from_bytes(&value))
                        .filter(|path| path.starts_with("/nix/store")),
                )?;
                let required = [builder, Path::new(self.program)];
                value = builder::compiler_path(&path, driver, required)?.into_vec();
            } else if name == "LD_LIBRARY_PATH" {
                let build = std::env::var_os(BUILD_DIR);
                let target = std::env::var_os("CARGO_TARGET_DIR");
                value = std::env::join_paths(
                    std::env::split_paths(OsStr::from_bytes(&value)).filter_map(|path| {
                        if path == self.out
                            || [build.as_deref(), target.as_deref()]
                                .into_iter()
                                .flatten()
                                .any(|root| path.starts_with(Path::new(root)))
                        {
                            PathBuf::from(DEP_ROOT).into()
                        } else {
                            path.starts_with("/nix/store").then_some(path)
                        }
                    }),
                )?
                .into_vec();
            }
            Self::references(&value, &mut inputs)?;
            environment.push((name.as_bytes().to_vec(), value));
        }
        environment.sort();
        for value in &args {
            Self::references(value.as_bytes(), &mut inputs)?;
        }
        Ok(Promotion {
            socket: settings.socket.clone(),
            real_store: settings.real_store.clone(),
            nix: settings.nix.clone(),
            builder: builder.to_path_buf(),
            inputs,
            invocation: Invocation {
                trees,
                source: self.package.clone(),
                target,
                cwd,
                output,
                incremental,
                hybrid: true,
                jobserver: false,
                source_overlay: false,
                private_target: false,
                program: self.program.as_bytes().to_vec(),
                arguments: args.into_iter().map(OsString::into_vec).collect(),
                stdin: None,
                environment,
                dependencies,
            },
            sources,
            dependency_drvs,
            provisional_producers,
        })
    }

    fn references(bytes: &[u8], output: &mut BTreeSet<StorePath>) -> eyre::Result<()> {
        for value in bytes.split(|b| {
            matches!(
                *b,
                b'=' | b':' | b' ' | b'\n' | b'\t' | b'"' | b'\'' | b';' | b','
            )
        }) {
            if value.starts_with(b"/nix/store/") {
                output.insert(Backend::store_path(Path::new(OsStr::from_bytes(value)))?);
            }
        }
        Ok(())
    }

    fn deliver(&self, path: &Path, origin: &Origin, invocation: &Invocation) -> eyre::Result<()> {
        if serde_json::from_slice::<i32>(&fs::read(path.join("status.json"))?)? != 0 {
            bail!("the cached compiler exited unsuccessfully");
        }
        let output = path.join("artifacts");
        let expected = self.artifact_names()?;
        let mut artifacts = Vec::new();
        for entry in fs::read_dir(&output)? {
            let entry = entry?;
            if !entry.file_type()?.is_file()
                || !Self::owned_name(&entry.file_name(), self.crate_name, self.extra)
            {
                bail!("unexpected compiler output");
            }
            artifacts.push(entry.path());
        }
        if expected
            .iter()
            .any(|name| !artifacts.iter().any(|path| path.file_name() == Some(name)))
        {
            bail!("compiler result omitted artifacts");
        }
        if !safe_artifacts(&output)? {
            return Err(CompileFailed.into());
        }
        for input in &artifacts {
            if input.extension() == Some(OsStr::new("d")) {
                self.validate_environment_dependencies(&fs::read(input)?)?;
            }
        }
        let stdout = fs::read(path.join("stdout"))?;
        let stderr = self.rewrite_stderr(&fs::read(path.join("stderr"))?, invocation)?;
        for input in artifacts {
            let target = self.out.join(input.file_name().unwrap());
            atomic(&target, |temporary| {
                if input.extension() == Some(OsStr::new("d")) {
                    let contents = fs::read(&input)?;
                    fs::write(
                        temporary,
                        dep_info::rewrite(&contents, |path| self.rewrite(path, invocation))?,
                    )?;
                } else {
                    fs::copy(&input, temporary)?;
                    fs::set_permissions(
                        temporary,
                        Permissions::from_mode(input.metadata()?.mode() & 0o777 | 0o200),
                    )?;
                }
                Ok(())
            })?;
            Origin::write(&target, Some(origin))?;
        }
        std::io::stdout().write_all(&stdout)?;
        std::io::stderr().write_all(&stderr)?;
        Ok(())
    }

    fn validate_environment_dependencies(&self, dep_info: &[u8]) -> eyre::Result<()> {
        for line in dep_info.split(|b| *b == b'\n') {
            let Some(dep_info::EnvironmentDependency { name, value }) =
                dep_info::environment(line)?
            else {
                continue;
            };
            let actual = std::env::var_os(OsStr::from_bytes(&name));
            let actual = match actual.as_deref() {
                Some(_) if name == b"OUT_DIR" && !self.args.iter().any(|arg| arg == "--test") => {
                    if !Self::out_dir_is_include_only(
                        dep_info,
                        Path::new(GENERATED_OUT),
                        actual.as_deref().unwrap().as_ref(),
                    )? {
                        bail!("cannot validate cached OUT_DIR use");
                    }
                    Some(GENERATED_OUT.as_bytes())
                }
                value => value.map(OsStrExt::as_bytes),
            };
            if actual != value.as_deref() {
                bail!("cached compiler result reads a normalized or omitted environment value");
            }
        }
        Ok(())
    }

    fn out_dir_is_include_only(
        contents: &[u8],
        dep_out: &Path,
        actual_out: &Path,
    ) -> eyre::Result<bool> {
        dep_info::out_dir_is_include_only(contents, dep_out, |file| {
            if let Ok(relative) = file.strip_prefix(GENERATED_OUT) {
                Ok(fs::read(actual_out.join(relative))?)
            } else {
                Ok(fs::read(file)?)
            }
        })
    }

    fn can_spool(&self, invocation: &Invocation) -> bool {
        if !self.emits(b"dep-info") {
            return false;
        }
        let name = [self.crate_name.as_bytes(), self.extra, b".d"].concat();
        fs::read(self.out.join(OsStr::from_bytes(&name))).is_ok_and(|bytes| {
            bytes
                .split(|b| *b == b'\n')
                .all(|line| match dep_info::environment(line) {
                    Ok(None) => true,
                    Ok(Some(dep)) if dep.name == b"OUT_DIR" => {
                        !self.args.iter().any(|arg| arg == "--test")
                            && std::env::var_os("OUT_DIR").is_some_and(|out| {
                                let out = Path::new(&out);
                                dep.value.as_deref() == Some(out.as_os_str().as_bytes())
                                    && Self::out_dir_is_include_only(&bytes, out, out)
                                        .unwrap_or(false)
                            })
                    }
                    Ok(Some(dep)) => {
                        dep.value.as_deref()
                            == invocation
                                .environment
                                .iter()
                                .find(|(name, _)| *name == dep.name)
                                .map(|(_, value)| value.as_slice())
                    }
                    Err(_) => false,
                })
        })
    }

    fn rewrite_stderr(&self, bytes: &[u8], invocation: &Invocation) -> eyre::Result<Vec<u8>> {
        fn rewrite_value(value: &mut Value, rewrite: &impl Fn(&[u8]) -> Vec<u8>) {
            match value {
                Value::String(text) => {
                    *text = String::from_utf8_lossy(&rewrite(text.as_bytes())).into_owned()
                }
                Value::Object(object) => {
                    for value in object.values_mut() {
                        rewrite_value(value, rewrite);
                    }
                }
                Value::Array(array) => {
                    for value in array {
                        rewrite_value(value, rewrite);
                    }
                }
                _ => {}
            }
        }
        let mut output = Vec::new();
        for line in bytes.split_inclusive(|b| *b == b'\n') {
            if let Ok(mut value @ Value::Object(_)) = serde_json::from_slice::<Value>(line) {
                rewrite_value(&mut value, &|path| self.rewrite(path, invocation));
                output.extend(serde_json::to_vec(&value)?);
                if line.ends_with(b"\n") {
                    output.push(b'\n');
                }
            } else {
                output.extend(self.rewrite(line, invocation));
            }
        }
        Ok(output)
    }

    fn rewrite(&self, bytes: &[u8], invocation: &Invocation) -> Vec<u8> {
        let mut result = bytes.to_vec();
        if let Some(out) = std::env::var_os("OUT_DIR") {
            result = Self::replace(&result, GENERATED_OUT.as_bytes(), out.as_bytes());
        }
        if let Some(directory) = invocation.output.directory() {
            result = Self::replace(
                &result,
                directory.as_os_str().as_bytes(),
                self.out.as_os_str().as_bytes(),
            );
        }
        result
    }

    fn replace(bytes: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
        let mut result = Vec::new();
        let mut rest = bytes;
        while let Some(offset) = rest.windows(from.len()).position(|window| window == from) {
            result.extend_from_slice(&rest[..offset]);
            result.extend_from_slice(to);
            rest = &rest[offset + from.len()..];
        }
        result.extend_from_slice(rest);
        result
    }

    fn owned_name(name: &OsStr, crate_name: &OsStr, extra: &[u8]) -> bool {
        let name = name.as_bytes();
        let base = [crate_name.as_bytes(), extra].concat();
        let library = [b"lib", base.as_slice()].concat();
        name.strip_prefix(base.as_slice())
            .or_else(|| name.strip_prefix(library.as_slice()))
            .is_some_and(|suffix| {
                matches!(
                    suffix,
                    b"" | b".d"
                        | b".rlib"
                        | b".rmeta"
                        | b".so"
                        | b".a"
                        | b".dll"
                        | b".dylib"
                        | b".exe"
                )
            })
    }

    fn mark_local(args: &[OsString]) {
        let Some((out, name)) = args
            .windows(2)
            .find(|pair| pair[0] == "--out-dir")
            .zip(args.windows(2).find(|pair| pair[0] == "--crate-name"))
        else {
            return;
        };
        let extra = args
            .iter()
            .find_map(|v| v.as_bytes().strip_prefix(b"extra-filename="))
            .unwrap_or_default();
        let out = Path::new(&out[1]);
        // Cargo's ordinary output filenames are known. Avoid traversing a large deps directory on misses.
        for prefix in [b"".as_slice(), b"lib"] {
            for suffix in [
                b"".as_slice(),
                b".d",
                b".rlib",
                b".rmeta",
                b".so",
                b".a",
                b".dll",
                b".dylib",
                b".exe",
            ] {
                let path = out.join(OsStr::from_bytes(
                    &[prefix, name[1].as_bytes(), extra, suffix].concat(),
                ));
                if path.is_file() {
                    let _ = Origin::write(&path, None);
                }
            }
        }
    }
}

const AMBIENT: &[&str] = &[
    "SSH_AUTH_SOCK",
    "VIRTUAL_ENV",
    "CONDA_PREFIX",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
];

const OMITTED: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "PWD",
    "OLDPWD",
    "TMPDIR",
    "TERM",
    "SHLVL",
    "_",
    "NIX_REMOTE",
    "NIX_CONFIG",
    "NIX_CONF_DIR",
    "NIX_USER_CONF_FILES",
    "LD_PRELOAD",
];

const CARGO_SESSION_ENVIRONMENT: &[&str] = &[
    "CARGO",
    "CARGO_HOME",
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_BUILD_DIR",
    "CARGO_MAKEFLAGS",
    "RUSTC_WRAPPER",
    "RUSTDOC",
    // Cargo has already translated these into the compiler command.
    "RUSTFLAGS",
    "CARGO_ENCODED_RUSTFLAGS",
    "CARGO_BUILD_RUSTFLAGS",
];

pub(in crate::stock_cargo) fn trace(message: &str) {
    if let Some(path) = std::env::var_os("CARGO_DYNDRV_HYBRID_TRACE") {
        let _ = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut file| file.write_all(format!("{message}\n").as_bytes()));
    }
}

fn lookup(
    settings: &Settings,
    expected: &StorePath,
    deliver: impl FnOnce(&Path) -> eyre::Result<()>,
) -> eyre::Result<bool> {
    let result = settings.store_file(&expected.to_absolute_path(&StoreDir::default()))?;
    if fs::metadata(result.join("status.json")).is_err() {
        return Ok(false);
    }
    #[tokio::main(flavor = "current_thread")]
    async fn verify(
        socket: &Path,
        path: &StorePath,
        deliver: impl FnOnce() -> eyre::Result<()>,
    ) -> eyre::Result<bool> {
        store::with_valid_output(socket, path, deliver).await
    }
    verify(&settings.socket, expected, || deliver(&result))
}

pub(in crate::stock_cargo) fn wrapper(arguments: &[OsString]) -> eyre::Result<()> {
    let (program, args) = arguments
        .split_first()
        .ok_or_else(|| eyre::eyre!("missing compiler"))?;
    trace("wrapper");
    if Backend::is_probe(program, args)
        || Path::new(program).file_name() != Some(OsStr::new("rustc"))
        || args
            .iter()
            .any(|arg| arg == "-" || arg == "--print" || arg.as_bytes().starts_with(b"--print="))
    {
        return Err(Command::new(program).args(args).exec().into());
    }
    let session = std::env::var_os(SESSION)
        .map(PathBuf::from)
        .ok_or_else(|| eyre::eyre!("missing hybrid session"))?;
    let config =
        std::env::var_os(CONFIG).ok_or_else(|| eyre::eyre!("missing hybrid configuration"))?;
    let settings: Settings = serde_json::from_slice(&fs::read(config)?)?;
    let workspace_files: Option<WorkspaceFiles> = fs::read(session.join("workspace-files.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    // A failed attempt compiles natively, so resolve the builder outside it.
    let builder = builder::Pin::load(&session)?;
    let driver = builder::driver_store()?;
    let attempt = (|| -> eyre::Result<_> {
        let unit = Rustc::inspect(program, args)?;
        let state = state()?;
        let promotion = unit.plan(
            &settings,
            &state,
            workspace_files.as_ref(),
            builder.as_deref(),
            driver.as_ref(),
        )?;
        let recipe = promotion.recipe()?;
        let expected = recipe
            .expected_out
            .ok_or_else(|| eyre::eyre!("lookup requires an input-addressed output"))?;
        let mut drvs = promotion.dependency_drvs.clone();
        drvs.insert(
            expected.clone(),
            RecipeIdentity {
                drv: recipe.path.clone(),
                hash: *recipe
                    .hash
                    .expect("input-addressed recipe has a hash")
                    .digest_bytes(),
            },
        );
        let origin = Origin::Store(expected.clone(), drvs);
        let deliver = |result: &Path| {
            unit.deliver(result, &origin, &promotion.invocation)?;
            promotion.renew_roots(&state, &recipe.path);
            Ok(())
        };
        if !unit.has_spooled_externs() {
            if lookup(&settings, &expected, deliver)? {
                return Ok(None);
            }
            if std::env::var_os(SYNCHRONOUS).is_some() {
                #[tokio::main(flavor = "current_thread")]
                async fn build(promotion: &Promotion, roots: &Path) -> eyre::Result<StorePath> {
                    promotion.build(roots).await
                }
                let lock = state_lock(&state.join("promote.lock"))?;
                lock.lock_shared()?;
                let owner = build(&promotion, &promotion.roots(&state)?)?;
                if lookup(&settings, &owner, deliver)? {
                    return Ok(None);
                }
                bail!("promoted result disappeared before delivery");
            }
        }
        let spool = state.join("spool");
        let name = format!("{}-{}.json", promotion.transport_key(), recipe.path);
        if Promotion::exhausted(&state.join("failed-promotions").join(&name)) {
            bail!("promotion attempts exhausted");
        }
        owned_directory(&spool)?;
        let Origin::Store(_, drvs) = origin else {
            unreachable!()
        };
        let pending = unit.pending_unit(&promotion, expected, drvs, session.clone())?;
        Ok(Some((state, spool.join(name), promotion, unit, pending)))
    })();
    if matches!(attempt, Ok(None)) {
        return Ok(());
    }
    // Only the native compiler sees shared incremental state, through a
    // private staging directory seeded from the shared baseline. Planning, Nix
    // keys and local markers keep using Cargo's own arguments.
    let build_dir = std::env::var_os(BUILD_DIR).map(PathBuf::from);
    let shared = SharedIncremental::native(
        program,
        args,
        &session,
        build_dir.as_deref(),
        &settings.workspace,
        &settings.logical_workspace,
    );
    let native_args = shared.as_ref().map_or(args, |shared| shared.args());
    // Both spawn paths below hand the compiler the staging lock, so it keeps
    // its staging directory locked against reapers until it exits itself,
    // even if this wrapper is killed while it runs. `shared` stays alive
    // until after `status()`.
    let native_command = || {
        let mut command = Command::new(program);
        command.args(native_args);
        if let Some(shared) = &shared {
            shared.inherit_staging_lock(&mut command);
        }
        command
    };
    let mut native = native_command();
    let workspace_unit =
        matches!(&attempt, Ok(Some((_, _, _, unit, _))) if unit.is_workspace_unit(&settings));
    let mut tracked_view = true;
    let mut bind_view = false;
    #[cfg(target_os = "linux")]
    if workspace_unit && let Some(tracked) = std::env::var_os(TRACKED_VIEW) {
        tracked_view = workspace_files
            .as_ref()
            .is_some_and(|files| files.unchanged(&settings.workspace));
        if tracked_view {
            bind_view = std::env::current_dir()
                .and_then(|cwd| {
                    source_wrap::overlay::bind_for_command(
                        &mut native,
                        Path::new(&tracked),
                        &settings.logical_workspace,
                        &cwd,
                    )
                })
                .is_ok();
            tracked_view = bind_view;
        }
    }
    trace("native");
    let status = match native.status() {
        Err(error) if bind_view => {
            trace(&format!("tracked compiler mount unavailable: {error}"));
            tracked_view = false;
            native_command().status()?
        }
        result => result?,
    };
    // Publish and delete the staging directory now: `Session::exit` below
    // skips destructors.
    if let Some(shared) = shared {
        shared.finish(status.success());
    }
    Rustc::mark_local(args);
    if let Ok(Some((state, record, promotion, unit, (pending, receipt)))) = attempt {
        let eligible_view = !workspace_unit
            || tracked_view
                && workspace_files
                    .as_ref()
                    .is_some_and(|files| files.unchanged(&settings.workspace));
        if status.success()
            && eligible_view
            && unit.can_spool(&promotion.invocation)
            && save(&record, &promotion).is_ok()
            && pending.receipt.save(&state).is_ok()
        {
            let origin = Origin::Spooled(
                pending.receipt.owner,
                pending.dependencies,
                pending.drvs,
                pending.provisional_producers,
            );
            for name in unit.artifact_names()? {
                let path = unit.out.join(name);
                let _ = Origin::write(&path, Some(&origin));
            }
        }
        drop(receipt);
    }
    super::super::Session::exit(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temporary() -> SessionDirectory {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("dyndrv-test-{}-{unique}", process::id()));
        fs::create_dir(&path).unwrap();
        SessionDirectory(path)
    }

    #[test]
    fn lookup_requires_live_daemon_for_present_output() {
        let temporary = temporary();
        let root = &temporary.0;
        let real_store = root.join("store-root");
        let settings = Settings {
            socket: root.join("nonexistent.sock"),
            real_store: real_store.clone(),
            nix: "nix".into(),
            workspace: root.clone(),
            logical_workspace: "/build/ws".into(),
            inputs: BTreeSet::new(),
            package_store_inputs: BTreeMap::new(),
            omitted_names: BTreeSet::new(),
            omitted_prefixes: Vec::new(),
            included_names: BTreeSet::new(),
            allow_untracked_workspace: false,
        };
        let expected = store::prepared_nar_path(b"expected");
        let unrelated = store::prepared_nar_path(b"unrelated");
        let path =
            |identity: &StorePath| real_store.join("nix/store").join(identity.to_base_path());
        fs::create_dir_all(path(&unrelated)).unwrap();
        fs::write(path(&unrelated).join("status.json"), b"0").unwrap();
        assert!(!lookup(&settings, &expected, |_| panic!("unexpected delivery")).unwrap());
        fs::create_dir_all(path(&expected)).unwrap();
        fs::write(path(&expected).join("status.json"), b"0").unwrap();
        assert!(lookup(&settings, &expected, |_| panic!("unexpected delivery")).is_err());
    }

    #[test]
    fn recent_signatures_are_never_reused_or_persisted() {
        let temporary = temporary();
        let root = &temporary.0;
        let source = root.join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("file"), b"new").unwrap();
        let kind = SourceKind::Generated;
        let view = Source::view(&source, &kind).unwrap();
        let digest = Backend::digest(&serde_json::to_vec(&view.signature().unwrap()).unwrap());
        let key = Backend::digest(&serde_json::to_vec(&(&source, &kind)).unwrap());
        let directory = root.join("source-signatures");
        owned_directory(&directory).unwrap();
        let cache = directory.join(key);
        let wrong = store::prepared_nar_path(b"old");
        save(&cache, &(&digest, &wrong)).unwrap();
        let old_cache = fs::read(&cache).unwrap();
        let capture = Source::capture(source, kind, root).unwrap();
        assert_ne!(capture.expected, wrong);
        assert_eq!(
            capture.expected,
            store::prepared_nar_path(&view.nar().unwrap())
        );
        assert_eq!(fs::read(cache).unwrap(), old_cache);
    }

    fn arguments(
        crate_type: &str,
        directory: &str,
        incremental: bool,
        linker: &str,
    ) -> Vec<OsString> {
        let mut args: Vec<OsString> = [
            "--crate-type".into(),
            crate_type.into(),
            "--emit=dep-info,metadata,link".into(),
            "--error-format=json".into(),
            "--json=artifacts".into(),
            "--out-dir".into(),
            format!("{directory}/deps").into(),
            "-L".into(),
            format!("dependency={directory}/deps").into(),
            "--extern".into(),
            format!("dependency={directory}/deps/libdep-123.rlib").into(),
            "-C".into(),
            format!("linker={linker}").into(),
            "-C".into(),
            "link-arg=-v".into(),
        ]
        .into();
        if directory == "/tmp/a" {
            args.extend([
                "--diagnostic-width=137".into(),
                "--color".into(),
                "auto".into(),
            ]);
        } else {
            args.extend([
                "--diagnostic-width".into(),
                "80".into(),
                "--color=never".into(),
            ]);
        }
        if incremental {
            args.extend([
                "-C".into(),
                format!("incremental={directory}/incremental").into(),
            ]);
        }
        Rustc {
            program: "rustc".as_ref(),
            args: &args,
            out: PathBuf::from(directory).join("deps"),
            externs: BTreeMap::new(),
            search: Vec::new(),
            package: "/build/ws".into(),
            crate_name: "test".as_ref(),
            extra: b"-123",
        }
        .arguments()
        .unwrap()
    }

    #[test]
    fn canonical_arguments_preserve_incremental_mode_and_linking_inputs() {
        let library = arguments("rlib", "/tmp/a", true, "gcc");
        assert!(library.iter().any(|arg| arg == "--error-format=json"));
        assert!(library.iter().any(|arg| arg == "--json=artifacts"));
        assert_eq!(library, arguments("rlib", "/tmp/b", true, "clang"));
        assert_ne!(library, arguments("rlib", "/tmp/a", false, "gcc"));
        for kind in ["bin", "proc-macro", "dylib", "cdylib"] {
            assert_ne!(
                arguments(kind, "/tmp/a", true, "gcc"),
                arguments(kind, "/tmp/b", true, "clang")
            );
        }
    }

    #[test]
    fn session_environment_retains_runtime_and_forwarded_variables() {
        let settings = Settings {
            socket: "/tmp/sock".into(),
            real_store: "/tmp/store".into(),
            nix: "nix".into(),
            workspace: "/tmp/ws".into(),
            logical_workspace: "/build/ws".into(),
            inputs: BTreeSet::new(),
            package_store_inputs: BTreeMap::new(),
            omitted_names: BTreeSet::from(["SYMBOLICA_DATA_DIRECTORY".into()]),
            omitted_prefixes: vec!["GL_".into(), "GAMMALOOP_".into()],
            included_names: BTreeSet::from([
                "GAMMALOOP_WORKSPACE_ROOT".into(),
                "NO_SYMBOLICA_OEM_LICENSE".into(),
            ]),
            allow_untracked_workspace: false,
        };
        assert!(settings.allows_session_environment("SYMBOLICA_DATA_DIRECTORY"));
        assert!(settings.allows_session_environment("GL_LOG"));
        assert!(settings.allows_session_environment("GAMMALOOP_TESTS_NO_CLEAN_STATE"));
        assert!(settings.allows_session_environment("NO_SYMBOLICA_OEM_LICENSE"));
        assert!(!settings.allows_session_environment("UNRELATED_HOST_VAR"));
        assert!(!settings.allows_session_environment("CARGO_PKG_NAME"));
    }

    // Planning reads the process environment and directory, so each plan runs
    // in its own process, as it does under Cargo.
    #[cfg(target_os = "linux")]
    #[test]
    fn plan_child() {
        let Some(result) = std::env::var_os("DYNDRV_TEST_PLAN_RESULT") else {
            return;
        };
        let workspace = std::env::current_dir().unwrap();
        let state = workspace.with_file_name("state");
        let settings = Settings {
            socket: "/nonexistent/socket".into(),
            real_store: "/".into(),
            nix: "nix".into(),
            workspace: workspace.clone(),
            logical_workspace: workspace.clone(),
            inputs: BTreeSet::new(),
            package_store_inputs: BTreeMap::new(),
            omitted_names: BTreeSet::new(),
            omitted_prefixes: Vec::new(),
            included_names: BTreeSet::new(),
            allow_untracked_workspace: true,
        };
        let files = WorkspaceFiles::scan(&workspace, &[], true).unwrap();
        let driver = std::env::var_os("DYNDRV_TEST_PLAN_DRIVER")
            .map(|path| Backend::store_path(Path::new(&path)).unwrap());
        let rustc = std::env::var_os("DYNDRV_TEST_PLAN_RUSTC").unwrap();
        let out = workspace.with_file_name("target").join("deps");
        let args = [
            "--crate-name",
            "fixture",
            "src/lib.rs",
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link",
            "-C",
            "extra-filename=-1",
            "--out-dir",
            out.to_str().unwrap(),
        ]
        .map(OsString::from);
        let promotion = Rustc::inspect(&rustc, &args)
            .unwrap()
            .plan(
                &settings,
                &state,
                files.as_ref(),
                Some(Path::new(env!("BUILD_WRAP"))),
                driver.as_ref(),
            )
            .unwrap();
        let recipe = promotion.recipe().unwrap();
        let path = promotion
            .invocation
            .environment
            .iter()
            .find(|(name, _)| name == b"PATH")
            .map(|(_, value)| String::from_utf8(value.clone()).unwrap());
        let plan = serde_json::json!({
            "path": path,
            "inputs": promotion.inputs,
            "request": String::from_utf8(recipe.request).unwrap(),
            "drv": recipe.path,
            "expected_out": recipe.expected_out.unwrap(),
        });
        fs::write(result, serde_json::to_vec(&plan).unwrap()).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn plans_do_not_depend_on_the_driver_in_the_compiler_path() {
        const DRIVERS: [&str; 2] = [
            "/nix/store/00000000000000000000000000000000-cargo-dyndrv-0.1.0",
            "/nix/store/11111111111111111111111111111111-cargo-dyndrv-0.1.0",
        ];
        const TOOLS: &str = "/nix/store/22222222222222222222222222222222-tools/bin";
        let temporary = temporary();
        let root = temporary.0.canonicalize().unwrap();
        let workspace = root.join("workspace");
        fs::create_dir_all(workspace.join("src")).unwrap();
        fs::write(workspace.join("Cargo.toml"), "[package]\n").unwrap();
        fs::write(workspace.join("src/lib.rs"), "").unwrap();
        let rustc = which::which("rustc").unwrap().canonicalize().unwrap();
        let compiler = rustc.parent().unwrap().to_str().unwrap();
        let result = root.join("plan.json");
        let plan = |path: &str, driver: Option<&str>| -> Value {
            let mut command = Command::new(std::env::current_exe().unwrap());
            if let Some(driver) = driver {
                command.env("DYNDRV_TEST_PLAN_DRIVER", driver);
            } else {
                command.env_remove("DYNDRV_TEST_PLAN_DRIVER");
            }
            let output = command
                .args(["--exact", "stock_cargo::nix::hybrid::tests::plan_child"])
                .env_remove("OUT_DIR")
                .env("PATH", path)
                .env("CARGO_MANIFEST_DIR", &workspace)
                .env("DYNDRV_TEST_PLAN_RUSTC", &rustc)
                .env("DYNDRV_TEST_PLAN_RESULT", &result)
                .current_dir(&workspace)
                .output()
                .unwrap();
            assert!(output.status.success(), "{output:?}");
            let plan = serde_json::from_slice(&fs::read(&result).unwrap()).unwrap();
            fs::remove_file(&result).unwrap();
            plan
        };
        let paths = DRIVERS.map(|driver| format!("{compiler}:{driver}/bin:{TOOLS}"));
        let [first, second] = [0, 1].map(|index| plan(&paths[index], Some(DRIVERS[index])));
        assert_eq!(first, second);
        assert_eq!(first["path"], format!("{compiler}:{TOOLS}"));
        // The driver leaves no trace: the key equals one planned without it.
        assert_eq!(
            first,
            plan(&format!("{compiler}:{TOOLS}"), Some(DRIVERS[0]))
        );
        let text = first.to_string();
        assert!(text.contains("22222222222222222222222222222222-tools"));
        for driver in DRIVERS {
            let name = driver.strip_prefix("/nix/store/").unwrap();
            assert!(!text.contains(name), "{text}");
        }
        // Without the removal, these paths do change every key.
        let [first, second] = [0, 1].map(|index| plan(&paths[index], None));
        for key in ["path", "inputs", "request", "drv", "expected_out"] {
            assert_ne!(first[key], second[key], "{key}");
        }
    }
}
