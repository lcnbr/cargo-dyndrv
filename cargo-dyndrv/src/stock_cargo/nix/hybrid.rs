//! Native Cargo owns the mutable target. Only the promoter writes to Nix.
use super::*;
use serde_json::Value;
use std::os::unix::{fs::DirBuilderExt, process::CommandExt};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(in crate::stock_cargo) const WRAPPER: &str = "dyndrv-hybrid-rustc";
pub(super) const DEPENDENCIES: &str = "hybrid-dependencies.json";
pub(in crate::stock_cargo) const SYNCHRONOUS: &str = "CARGO_DYNDRV_HYBRID_SYNCHRONOUS";
mod dep_info;
mod spool_invocation;

const SESSION: &str = "CARGO_DYNDRV_HYBRID_SESSION";
const CONFIG: &str = "CARGO_DYNDRV_HYBRID_CONFIG";
const TARGET: &str = "/build/.cargo-dyndrv-target";
const DEP_ROOT: &str = "/build/.cargo-dyndrv-target/deps";
const GENERATED_OUT: &str = "/build/.cargo-dyndrv-target/generated-out";
const BUILD_DIR: &str = "CARGO_DYNDRV_HYBRID_BUILD_DIR";
const INTERMEDIATE_DIR: &str = "CARGO_DYNDRV_HYBRID_PHYSICAL_BUILD_DIR";
const PHYSICAL_TARGET: &str = "CARGO_DYNDRV_HYBRID_PHYSICAL_TARGET";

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
}

#[derive(Deserialize, Serialize)]
struct Source {
    path: PathBuf,
    kind: SourceKind,
    expected: StorePath,
}

#[derive(Deserialize, Serialize)]
enum SourceKind {
    Workspace { outputs: Vec<PathBuf> },
    Generated,
}

pub(in crate::stock_cargo) struct SessionDirectory(PathBuf);

impl Drop for SessionDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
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

struct Origin;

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
    pub(in crate::stock_cargo) fn environment(&self) -> BTreeMap<OsString, OsString> {
        std::env::vars_os()
            .filter(|(name, _)| {
                let Some(name) = name.to_str() else {
                    return false;
                };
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
                ) || [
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
            })
            .collect()
    }

    pub(in crate::stock_cargo) fn apply(
        command: &mut Command,
        config: &Path,
        state: &Path,
        environment: &BTreeMap<OsString, OsString>,
    ) -> eyre::Result<SessionDirectory> {
        owned_directory(state)?;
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
        // Values are needed only for equality checks, so keep hashes in the
        // private session directory and never copy the snapshot to the store.
        let snapshot: BTreeMap<_, _> = environment
            .iter()
            .filter_map(|(name, value)| {
                name.to_str()
                    .map(|name| (name, Backend::digest(value.as_bytes())))
            })
            .collect();
        save(&session.0.join("environment.json"), &snapshot)?;
        command
            .env_clear()
            .envs(environment)
            .env("RUSTC_WRAPPER", wrapper)
            .env(CONFIG, config)
            .env(SESSION, &session.0)
            .env("CARGO_DYNDRV_STATE", state);
        Ok(session)
    }

    fn physical_source(&self, path: &Path) -> PathBuf {
        if let Ok(relative) = path.strip_prefix(&self.logical_workspace) {
            self.workspace.join(relative)
        } else {
            path.to_path_buf()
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
            SourceKind::Workspace { outputs } => WorkspaceSource::hybrid_workspace(path, outputs),
            SourceKind::Generated => Ok(WorkspaceSource::generated_dir(path)),
        }
    }

    fn workspace(settings: &Settings, state: &Path, session: &Path) -> eyre::Result<Self> {
        let cached = session.join("workspace.json");
        if let Ok(bytes) = fs::read(&cached) {
            return Ok(serde_json::from_slice(&bytes)?);
        }
        let lock = state_lock(&session.join("workspace.lock"))?;
        lock.lock()?;
        if let Ok(bytes) = fs::read(&cached) {
            return Ok(serde_json::from_slice(&bytes)?);
        }
        let outputs = [
            "CARGO_TARGET_DIR",
            BUILD_DIR,
            INTERMEDIATE_DIR,
            PHYSICAL_TARGET,
            "CARGO_DYNDRV_STATE",
        ]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(|path| settings.physical_source(Path::new(&path)))
        .collect();
        let source = Self::capture(
            settings.workspace.clone(),
            SourceKind::Workspace { outputs },
            state,
        )?;
        save(&cached, &source)?;
        Ok(source)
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

    fn store(path: &Path) -> eyre::Result<StorePath> {
        let body = fs::read(Self::sidecar(path))?;
        let body = body
            .strip_prefix(b"store:")
            .ok_or_else(|| eyre::eyre!("local dependency"))?;
        let mut records = body.splitn(2, |b| *b == b'\n');
        let owner = Backend::store_path(Path::new(OsStr::from_bytes(records.next().unwrap())))?;
        let receipt = records
            .next()
            .ok_or_else(|| eyre::eyre!("missing artifact stamp"))?;
        // Check that Cargo hasn't replaced a copied artifact since delivery.
        if serde_json::from_slice::<[i128; 5]>(receipt)? != stamp(path)? {
            bail!("artifact was replaced");
        }
        Ok(owner)
    }

    fn write(path: &Path, owner: Option<&StorePath>) -> eyre::Result<()> {
        let mut bytes = b"local\n".to_vec();
        if let Some(owner) = owner {
            bytes = format!(
                "store:{}\n",
                owner.to_absolute_path(&StoreDir::default()).display()
            )
            .into_bytes();
            serde_json::to_writer(&mut bytes, &stamp(path)?)?;
        }
        atomic(&Self::sidecar(path), |tmp| Ok(fs::write(tmp, bytes)?))
    }
}

struct Rustc<'a> {
    program: &'a OsStr,
    args: &'a [OsString],
    out: PathBuf,
    externs: BTreeMap<PathBuf, StorePath>,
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
                        externs.insert(file.to_path_buf(), Origin::store(file)?);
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

    fn dependencies(&self, settings: &Settings) -> eyre::Result<BTreeMap<PathBuf, PathBuf>> {
        let mut files = BTreeMap::new();
        let mut loaded = BTreeSet::new();
        for (file, owner) in &self.externs {
            let root = owner.to_absolute_path(&StoreDir::default());
            let physical = settings.store_file(&root)?;
            if loaded.insert(owner) {
                let inherited: BTreeMap<PathBuf, PathBuf> =
                    serde_json::from_slice(&fs::read(physical.join(DEPENDENCIES))?)?;
                for (path, backing) in inherited {
                    Self::merge(&mut files, path, backing)?;
                }
                for artifact in fs::read_dir(physical.join("artifacts"))? {
                    let artifact = artifact?;
                    if artifact.file_type()?.is_file()
                        && matches!(
                            artifact.path().extension().and_then(OsStr::to_str),
                            Some("rlib" | "rmeta" | "so" | "dylib" | "dll")
                        )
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
            let name = file.file_name().unwrap();
            if files.get(&Path::new(DEP_ROOT).join(name))
                != Some(&root.join("artifacts").join(name))
            {
                bail!("store compiler result does not own its extern");
            }
        }
        Ok(files)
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

    fn plan(&self, settings: &Settings, state: &Path, session: &Path) -> eyre::Result<Promotion> {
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
        let builder = std::env::current_exe()?;
        let store_dir = StoreDir::default();
        Tool::bound(&store_dir, &builder)?;
        let dependencies = self.dependencies(settings)?;
        let args = self.arguments()?;
        let target = PathBuf::from(TARGET);
        let output = CompilerOutput::from_args(&args, &target)?;
        let incremental = incremental::State::from_args(&args, &target, &output)?;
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
            } else if self.package.starts_with(&settings.logical_workspace) {
                let source = Source::workspace(settings, state, session)?;
                let input = source.expected.to_absolute_path(&store_dir);
                sources.push(source);
                (settings.logical_workspace.clone(), input)
            } else {
                let physical = self.package.canonicalize()?;
                Backend::store_path(&physical)?;
                (self.package.clone(), physical)
            };
        let mut trees = BTreeMap::from([(destination, input)]);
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
            let source = Source::capture(physical, SourceKind::Generated, state)?;
            trees.insert(
                PathBuf::from(GENERATED_OUT),
                source.expected.to_absolute_path(&store_dir),
            );
            sources.push(source);
        }
        let mut inputs = settings
            .inputs
            .iter()
            .map(|path| Backend::store_path(path))
            .collect::<eyre::Result<BTreeSet<_>>>()?;
        let snapshot: BTreeMap<String, String> =
            serde_json::from_slice(&fs::read(session.join("environment.json"))?)?;
        let mut environment = Vec::new();
        for (name, value) in std::env::vars_os() {
            let name = name
                .to_str()
                .ok_or_else(|| eyre::eyre!("non-UTF8 environment name"))?;
            let included = settings.included_names.contains(name);
            if settings.omitted_names.contains(name)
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
            let cargo_compiler = matches!(
                name,
                "CARGO_CRATE_NAME"
                    | "CARGO_BIN_NAME"
                    | "CARGO_PRIMARY_PACKAGE"
                    | "CARGO_MANIFEST_LINKS"
            ) || [
                "CARGO_PKG_",
                "CARGO_MANIFEST_",
                "CARGO_BIN_EXE_",
                "CARGO_CFG_",
                "CARGO_FEATURE_",
            ]
            .iter()
            .any(|prefix| name.starts_with(prefix));
            if !cargo_compiler
                && !matches!(
                    name,
                    "OUT_DIR"
                        | "LD_LIBRARY_PATH"
                        | "PATH"
                        | "RUSTC_BOOTSTRAP"
                        | "SOURCE_DATE_EPOCH"
                )
                && !included
                && snapshot
                    .get(name)
                    .is_some_and(|old| *old == Backend::digest(value.as_bytes()))
            {
                continue;
            }
            let mut value = value.into_vec();
            if name == "OUT_DIR" {
                value = GENERATED_OUT.as_bytes().to_vec();
            } else if name == "PATH" {
                value = std::env::join_paths(
                    std::env::split_paths(OsStr::from_bytes(&value))
                        .filter(|path| path.starts_with("/nix/store")),
                )?
                .into_vec();
            } else if name == "LD_LIBRARY_PATH" {
                let build = std::env::var_os(BUILD_DIR);
                let target = std::env::var_os("CARGO_TARGET_DIR");
                value = std::env::join_paths(
                    std::env::split_paths(OsStr::from_bytes(&value)).map(|path| {
                        if path == self.out
                            || [build.as_deref(), target.as_deref()]
                                .into_iter()
                                .flatten()
                                .any(|root| path.starts_with(Path::new(root)))
                        {
                            PathBuf::from(DEP_ROOT)
                        } else {
                            path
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
            builder,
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

    fn deliver(&self, path: &Path, owner: &StorePath, invocation: &Invocation) -> eyre::Result<()> {
        if serde_json::from_slice::<i32>(&fs::read(path.join("status.json"))?)? != 0 {
            bail!("the cached compiler exited unsuccessfully");
        }
        let output = path.join("artifacts");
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
        if artifacts.is_empty() {
            bail!("compiler result omitted artifacts");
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
            Origin::write(&target, Some(owner))?;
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

    fn can_spool(&self) -> bool {
        if !self.args.iter().any(|arg| arg == "--test")
            || std::env::var_os("OUT_DIR").is_none_or(|out| out == GENERATED_OUT)
        {
            return true;
        }
        // A test binary can use env!("OUT_DIR") at runtime. Its native
        // dep-info identifies units that cannot use a sandbox-only path.
        let name = [self.crate_name.as_bytes(), self.extra, b".d"].concat();
        fs::read(self.out.join(OsStr::from_bytes(&name))).is_ok_and(|bytes| {
            !bytes
                .split(|b| *b == b'\n')
                .any(|line| line.starts_with(b"# env-dep:OUT_DIR="))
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

impl Promotion {
    const MAX_ATTEMPTS: u8 = 2;

    fn attempts(path: &Path) -> u8 {
        fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or(0)
    }

    fn exhausted(path: &Path) -> bool {
        Self::attempts(path) >= Self::MAX_ATTEMPTS
    }

    fn recipe(&self) -> eyre::Result<CanonicalDrv> {
        CanonicalDrv::new(&self.invocation, &self.builder, self.inputs.clone())
    }

    fn transport_key(&self) -> String {
        Backend::digest(self.socket.as_os_str().as_bytes())
    }

    fn roots(&self, state: &Path) -> eyre::Result<PathBuf> {
        let roots = state.join("promotion-roots").join(self.transport_key());
        owned_directory(&roots)?;
        Ok(roots)
    }

    async fn build(&self, roots: &Path) -> eyre::Result<StorePath> {
        let recipe = self.recipe()?;
        let store_dir = StoreDir::default();
        let mut daemon = harmonia_store_remote::DaemonClientBuilder::new()
            .set_store_dir(&store_dir)
            .build_unix(&self.socket)
            .await?
            .handshake()
            .await?;
        if self.real_store != Path::new("/") {
            let mut immutable = self.inputs.clone();
            immutable.insert(Backend::store_path(&self.builder)?);
            let compiler = Path::new(OsStr::from_bytes(&self.invocation.program));
            immutable.insert(Backend::store_path(compiler)?);
            for input in self.invocation.trees.values() {
                let root = Backend::store_path(input)?;
                if !self.sources.iter().any(|source| source.expected == root) {
                    immutable.insert(root);
                }
            }
            let mut missing = Vec::new();
            for input in immutable {
                if !daemon.is_valid_path(&input).await? {
                    missing.push(input.to_absolute_path(&store_dir));
                }
            }
            if !missing.is_empty() {
                let status = Command::new(&self.nix)
                    .args(["copy", "--to"])
                    .arg(format!("unix://{}", self.socket.display()))
                    .args(missing)
                    .env(
                        "NIX_CONFIG",
                        "experimental-features = nix-command ca-derivations",
                    )
                    .env_remove("NIX_REMOTE")
                    .status()?;
                if !status.success() {
                    bail!("could not import immutable inputs into the private store");
                }
            }
        }
        for source in &self.sources {
            let nar = match Source::view(&source.path, &source.kind).and_then(|view| view.nar()) {
                Ok(nar) => nar,
                Err(error)
                    if error
                        .downcast_ref::<io::Error>()
                        .is_some_and(|e| e.kind() == ErrorKind::NotFound) =>
                {
                    return Err(ChangedSource.into());
                }
                Err(error) => return Err(error),
            };
            if store::prepared_nar_path(&nar) != source.expected {
                return Err(ChangedSource.into());
            }
            store::add_prepared_nar(&mut daemon, &nar).await?;
        }
        let expected = recipe
            .expected_out
            .clone()
            .ok_or_else(|| eyre::eyre!("promotion requires an input-addressed output"))?;
        let drv = recipe.register(&mut daemon).await?;
        daemon.add_temp_root(&drv).await?;
        let drv_path = drv.to_absolute_path(&store_dir);
        let drv_root = roots.join(drv.to_base_path());
        if let Err(error) = unix_fs::symlink(&drv_path, &drv_root)
            && (error.kind() != ErrorKind::AlreadyExists || fs::read_link(&drv_root)? != drv_path)
        {
            return Err(error.into());
        }
        daemon.add_indirect_root(&drv_root.into_bytes()).await?;
        let built = Command::new(&self.nix)
            .args(["build", "--offline", "--store"])
            .arg(format!("unix://{}", self.socket.display()))
            .args(["--option", "substitute", "false", "--json", "--out-link"])
            .arg(roots.join(format!("{}-out", drv.to_base_path())))
            .arg(format!("{}^out", drv_path.display()))
            .env(
                "NIX_CONFIG",
                "experimental-features = nix-command ca-derivations",
            )
            .env("NIX_USER_CONF_FILES", "")
            .output()?;
        if !built.status.success() {
            bail!(
                "Nix promotion failed: {}",
                String::from_utf8_lossy(&built.stderr)
            );
        }
        let result: serde_json::Value = serde_json::from_slice(&built.stdout)?;
        let output = result[0]["outputs"]["out"]
            .as_str()
            .ok_or_else(|| eyre::eyre!("Nix did not return a promotion output"))?;
        let output = Backend::store_path(Path::new(output))?;
        if output != expected {
            bail!("Nix realized a different compiler output address");
        }
        let status_path =
            Path::new(output.to_absolute_path(&store_dir).as_os_str()).join("status.json");
        let status_path = self.real_store.join(status_path.strip_prefix("/")?);
        if serde_json::from_slice::<i32>(&fs::read(status_path)?)? != 0 {
            return Err(CompileFailed.into());
        }
        Ok(output)
    }
}

fn lookup(
    settings: &Settings,
    expected: &StorePath,
    positive: &Path,
) -> eyre::Result<Option<StorePath>> {
    let status = settings
        .store_file(&expected.to_absolute_path(&StoreDir::default()))?
        .join("status.json");
    if fs::metadata(status).is_err() {
        return Ok(None);
    }
    if positive.is_file() {
        return Ok(Some(expected.clone()));
    }
    #[tokio::main(flavor = "current_thread")]
    async fn verify(socket: &Path, path: &StorePath) -> eyre::Result<bool> {
        store::verify_output(socket, path).await
    }
    if !verify(&settings.socket, expected)? {
        return Ok(None);
    }
    if let Some(parent) = positive.parent()
        && owned_directory(parent).is_ok()
    {
        let _ = save(positive, &());
    }
    Ok(Some(expected.clone()))
}

pub(in crate::stock_cargo) fn wrapper(arguments: &[OsString]) -> eyre::Result<()> {
    let (program, args) = arguments
        .split_first()
        .ok_or_else(|| eyre::eyre!("missing compiler"))?;
    let mut native = Command::new(program);
    native.args(args);
    if let Some(trace) = std::env::var_os("CARGO_DYNDRV_HYBRID_TRACE") {
        let _ = OpenOptions::new()
            .create(true)
            .append(true)
            .open(trace)
            .and_then(|mut f| f.write_all(b"wrapper\n"));
    }
    if Backend::is_probe(program, args)
        || Path::new(program).file_name() != Some(OsStr::new("rustc"))
        || args
            .iter()
            .any(|arg| arg == "-" || arg == "--print" || arg.as_bytes().starts_with(b"--print="))
    {
        return Err(native.exec().into());
    }
    let attempt = (|| -> eyre::Result<_> {
        let unit = Rustc::inspect(program, args)?;
        let state = state()?;
        let config =
            std::env::var_os(CONFIG).ok_or_else(|| eyre::eyre!("missing hybrid configuration"))?;
        let settings: Settings = serde_json::from_slice(&fs::read(config)?)?;
        let session =
            std::env::var_os(SESSION).ok_or_else(|| eyre::eyre!("missing hybrid session"))?;
        let promotion = unit.plan(&settings, &state, Path::new(&session))?;
        let recipe = promotion.recipe()?;
        let expected = recipe
            .expected_out
            .as_ref()
            .ok_or_else(|| eyre::eyre!("lookup requires an input-addressed output"))?;
        let positive = state
            .join("valid-outputs")
            .join(promotion.transport_key())
            .join(recipe.path.to_base_path());
        let deliver = |owner: &StorePath| {
            let result = settings.store_file(&owner.to_absolute_path(&StoreDir::default()))?;
            unit.deliver(&result, owner, &promotion.invocation)
        };
        if let Some(owner) = lookup(&settings, expected, &positive)? {
            // Failed validation falls back to native without requeueing the
            // same incompatible result.
            deliver(&owner)?;
            return Ok(None);
        } else if std::env::var_os(SYNCHRONOUS).is_some() {
            #[tokio::main(flavor = "current_thread")]
            async fn build(promotion: &Promotion, roots: &Path) -> eyre::Result<StorePath> {
                promotion.build(roots).await
            }
            let lock = state_lock(&state.join("promote.lock"))?;
            lock.lock_shared()?;
            let owner = build(&promotion, &promotion.roots(&state)?)?;
            deliver(&owner)?;
            return Ok(None);
        }
        Ok(Some((state, recipe.path, promotion, unit)))
    })();
    if matches!(attempt, Ok(None)) {
        return Ok(());
    }
    if let Some(trace) = std::env::var_os("CARGO_DYNDRV_HYBRID_TRACE") {
        let _ = OpenOptions::new()
            .create(true)
            .append(true)
            .open(trace)
            .and_then(|mut f| f.write_all(b"native\n"));
    }
    let status = native.status()?;
    if status.success() {
        Rustc::mark_local(args);
        if let Ok(Some((state, key, promotion, unit))) = attempt {
            let spool = state.join("spool");
            let name = format!("{}-{key}.json", promotion.transport_key());
            if !Promotion::exhausted(&state.join("failed-promotions").join(&name))
                && unit.can_spool()
                && owned_directory(&spool).is_ok()
            {
                let _ = save(&spool.join(name), &promotion);
            }
        }
    }
    super::super::Session::exit(status)
}

fn prune(state: &Path) -> eyre::Result<()> {
    const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);
    const MAX_RECORDS: usize = 8192;

    fn collect(directory: &Path, records: &mut Vec<(SystemTime, PathBuf)>) -> io::Result<()> {
        match directory.symlink_metadata() {
            Ok(info) if info.is_dir() => {}
            Ok(_) => return Err(io::Error::other("promotion state is not a directory")),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        }
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            if entry.path().extension() == Some(OsStr::new("tmp")) {
                continue;
            }
            let info = match entry.path().symlink_metadata() {
                Ok(info) => info,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if info.is_dir() {
                collect(&entry.path(), records)?;
            } else {
                records.push((info.modified()?, entry.path()));
            }
        }
        Ok(())
    }

    let now = SystemTime::now();
    for name in [
        "promotion-roots",
        "valid-outputs",
        "source-signatures",
        "failed-promotions",
        "spool",
    ] {
        let mut records = Vec::new();
        collect(&state.join(name), &mut records)?;
        records.sort_unstable_by(|a, b| b.cmp(a));
        for (index, (modified, path)) in records.into_iter().enumerate() {
            if index >= MAX_RECORDS || now.duration_since(modified).is_ok_and(|age| age >= MAX_AGE)
            {
                match fs::remove_file(path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
        }
    }
    Ok(())
}

pub(in crate::stock_cargo) fn prune_state() -> eyre::Result<()> {
    let state = state()?;
    if !state.exists() {
        return Ok(());
    }
    owned_directory(&state)?;
    let lock = state_lock(&state.join("promote.lock"))?;
    lock.lock()?;
    prune(&state)
}

#[tokio::main(flavor = "current_thread")]
pub(in crate::stock_cargo) async fn promote(arguments: &[OsString]) -> eyre::Result<()> {
    if !arguments.is_empty() {
        bail!("usage: cargo-dyndrv promote");
    }
    let state = state()?;
    owned_directory(&state)?;
    let spool = state.join("spool");
    owned_directory(&spool)?;
    let lock = state_lock(&state.join("promote.lock"))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    prune(&state)?;
    // SAFETY: only the standalone promoter's scheduling priority is changed.
    unsafe { libc::nice(19) };
    let failures = state.join("failed-promotions");
    owned_directory(&failures)?;
    let mut failed = 0;
    let mut records = BTreeMap::new();
    for entry in fs::read_dir(spool)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_file()
            && matches!(
                path.extension().and_then(OsStr::to_str),
                Some("json" | "pending")
            )
        {
            // A fresh submission supersedes a pending retry, but is still
            // subject to the same attempt limit.
            let pending = path.with_extension("pending");
            if path == pending {
                records.entry(pending).or_insert(path);
            } else {
                records.insert(pending, path);
            }
        }
    }
    for (path, queued) in records {
        let failure = failures
            .join(path.file_name().expect("spool record has a filename"))
            .with_extension("json");
        if queued != path {
            fs::rename(queued, &path)?;
        }
        if Promotion::exhausted(&failure) {
            fs::remove_file(&path)?;
            continue;
        }
        let (result, invalid_record) = match serde_json::from_slice::<Promotion>(&fs::read(&path)?)
        {
            Ok(promotion) => (
                async { promotion.build(&promotion.roots(&state)?).await }.await,
                false,
            ),
            Err(error) => (Err(error.into()), true),
        };
        match result {
            Ok(_) => {
                fs::remove_file(&path)?;
                let _ = fs::remove_file(failure);
            }
            Err(error) if error.is::<ChangedSource>() => fs::remove_file(&path)?,
            Err(error) => {
                failed += 1;
                let attempts = if invalid_record || error.is::<CompileFailed>() {
                    Promotion::MAX_ATTEMPTS
                } else {
                    Promotion::attempts(&failure) + 1
                };
                save(&failure, &attempts)?;
                if attempts >= Promotion::MAX_ATTEMPTS {
                    fs::remove_file(&path)?;
                }
                eprintln!("promotion {}: {error}", path.display());
            }
        }
    }
    prune(&state)?;
    if failed != 0 {
        bail!("{failed} promotion record(s) failed");
    }
    Ok(())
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
    fn lookup_ignores_unrelated_positive_cache_payload() {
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
        };
        let expected = store::prepared_nar_path(b"expected");
        let unrelated = store::prepared_nar_path(b"unrelated");
        let path =
            |identity: &StorePath| real_store.join("nix/store").join(identity.to_base_path());
        fs::create_dir_all(path(&unrelated)).unwrap();
        fs::write(path(&unrelated).join("status.json"), b"0").unwrap();
        let marker = root.join("positive");
        save(&marker, &unrelated).unwrap();
        assert!(lookup(&settings, &expected, &marker).unwrap().is_none());
        fs::create_dir_all(path(&expected)).unwrap();
        fs::write(path(&expected).join("status.json"), b"0").unwrap();
        assert_eq!(
            lookup(&settings, &expected, &marker).unwrap(),
            Some(expected)
        );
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
}
