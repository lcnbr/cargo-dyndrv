//! Establish stable source paths without staging the working tree.
use super::{Session, hybrid};
use crate::source::{CARGO_CONFIG_NAMES, cargo_config_has_environment, resolve_target_directory};
use color_eyre::eyre::{self, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    env,
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io,
    os::fd::AsRawFd,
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

impl Workspace {
    fn discover(
        cargo: &Path,
        workspace: &Path,
        target: &Path,
        vendor_config: Option<&Path>,
        environment: &BTreeMap<OsString, OsString>,
    ) -> eyre::Result<Self> {
        let mut command = Command::new(cargo);
        command.args(["metadata", "--format-version=1", "--no-deps", "--offline"]);
        if let Some(config) = vendor_config {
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

    fn read(
        layout: &Layout,
        workspace: &Path,
        target: &Path,
        environment: &BTreeMap<OsString, OsString>,
    ) -> eyre::Result<Self> {
        let cache = layout.logical.join("build-directory.json");
        let template = env::var_os("CARGO_BUILD_BUILD_DIR");
        if let Ok(bytes) = fs::read(&cache)
            && let Ok(saved) = serde_json::from_slice::<Self>(&bytes)
            && saved.cargo == layout.cargo
            && saved.template == template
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
        if let Some(home) = env::var_os("CARGO_HOME")
            .map(PathBuf::from)
            .or_else(|| env::home_dir().map(|p| p.join(".cargo")))
        {
            files.extend([home.join("config"), home.join("config.toml")]);
        }
        for root in workspace.ancestors() {
            files.extend([root.join(".cargo/config"), root.join(".cargo/config.toml")]);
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
        let parent = self
            .build_directory
            .parent()
            .ok_or_else(|| eyre::eyre!("invalid Cargo build directory"))?;
        // Cargo computes the logical path with its own template expansion. Keep
        // the exported template and put the physical intermediates beside it.
        if self
            .template
            .as_deref()
            .is_some_and(|value| value.to_string_lossy().ends_with("/{workspace-path-hash}"))
        {
            use harmonia_utils_hash::{Algorithm::SHA256, HashFormat};
            use std::os::unix::ffi::OsStrExt;
            let name = SHA256.digest(layout.physical_workspace.as_os_str().as_bytes());
            Ok(parent.join(format!("hybrid-{}", name.as_base16().as_bare())))
        } else if self.build_directory.starts_with(&layout.logical) {
            Ok(layout.stage.join("build"))
        } else {
            bail!("hybrid mode requires a workspace-specific Cargo build-dir template");
        }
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
    ) -> eyre::Result<(BuildDirectory, PathBuf, Vec<File>)> {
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
        let build = BuildDirectory::read(self, &workspace, &target, environment)?;
        let physical = build.physical(self, &target)?;
        let physical_target = self.physical_target();
        self.validate_target(&physical_target)?;
        let locks = self.lock_outputs(&physical, LockMode::Shared)?;
        fs::create_dir_all(&physical_target)?;
        fs::create_dir_all(self.stage.join("target"))?;
        if physical_target != self.stage.join("target") {
            source_wrap::overlay::bind_directory(&physical_target, &target)?;
        }
        build.bind(&physical, &target)?;
        Ok((build, physical, locks))
    }

    #[cfg(not(target_os = "linux"))]
    fn mount(
        &self,
        _environment: &BTreeMap<OsString, OsString>,
    ) -> eyre::Result<(BuildDirectory, PathBuf, Vec<File>)> {
        bail!("hybrid workspace mounts require Linux")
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

    fn lock_outputs(&self, build: &Path, mode: LockMode) -> eyre::Result<Vec<File>> {
        let mut paths = [
            resolve_target_directory(build)?,
            resolve_target_directory(&self.physical_target())?,
        ];
        paths.sort();
        let mut locks = Vec::new();
        for (index, path) in paths.iter().enumerate() {
            if index > 0 && path == &paths[0] {
                continue;
            }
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
}

enum LockMode {
    Shared,
    Exclusive,
}

pub(super) fn clean(arguments: &[OsString]) -> eyre::Result<()> {
    let [layout] = arguments else {
        bail!("usage: cargo-dyndrv hybrid-clean LAYOUT");
    };
    let layout: Layout = serde_json::from_slice(&fs::read(layout)?)?;
    let build: BuildDirectory =
        serde_json::from_slice(&fs::read(layout.stage.join("build-directory.json"))?)?;
    let physical = build.physical(&layout, &layout.logical.join("target"))?;
    let target = layout.physical_target();
    layout.validate_target(&target)?;
    let _locks = layout.lock_outputs(&physical, LockMode::Exclusive)?;
    for path in [physical, target] {
        match fs::remove_dir_all(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    hybrid::prune_state()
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
    let cargo_home = environment
        .get(OsStr::new("CARGO_HOME"))
        .map(|path| cwd.join(path))
        .or_else(|| env::home_dir().map(|home| home.join(".cargo")));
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
    let environment = settings.environment();
    let mut command = Command::new(program);
    command.args(args).env_clear().envs(&environment);
    let state = hybrid::state()?;
    let (cwd, outputs, locks, mounted) = if let Some(layout) = layout {
        let (build, physical_build, locks) = layout.mount(&environment)?;
        let target = layout.physical_target();
        let cwd = layout.logical.join("ws");
        let outputs = vec![
            Layout::lock_path(&target),
            Layout::lock_path(&physical_build),
            target.clone(),
            physical_build.clone(),
            state.clone(),
        ];
        command
            .current_dir(&cwd)
            .env("CARGO_TARGET_DIR", layout.logical.join("target"))
            .env(hybrid::BUILD_DIR, build.build_directory)
            .env(hybrid::INTERMEDIATE_DIR, physical_build)
            .env(hybrid::PHYSICAL_TARGET, target);
        (cwd, outputs, locks, true)
    } else {
        let cwd = env::current_dir()?;
        let target = env::var_os("CARGO_TARGET_DIR").unwrap_or_else(|| "target".into());
        let target = resolve_target_directory(&std::path::absolute(target)?)?;
        command
            .env("CARGO_TARGET_DIR", &target)
            .env(hybrid::PHYSICAL_TARGET, &target);
        let mut outputs = vec![target.clone(), state.clone()];
        let cargo = Path::new(program);
        if cargo.file_name().is_some_and(|name| name == "cargo")
            && let Ok(metadata) = Workspace::discover(cargo, &cwd, &target, None, &environment)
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
            let session = hybrid::Settings::apply(&mut command, &config, &state)?;
            if synchronous {
                command.env(hybrid::SYNCHRONOUS, "1");
            } else {
                command.env_remove(hybrid::SYNCHRONOUS);
            }
            settings.workspace_files(&session, &mut command, &outputs, mounted);
            Some(session)
        } else {
            hybrid::trace("Cargo configuration requires native compilation");
            None
        };
    if !locks.is_empty() {
        let descriptors: Vec<_> = locks.iter().map(AsRawFd::as_raw_fd).collect();
        // A surviving Cargo process must keep the locks if the launcher is
        // interrupted. Only the child clears close-on-exec on its copies.
        // SAFETY: the descriptors remain owned by locks through spawn, and
        // the callback uses only fcntl and errno after fork.
        unsafe {
            command.pre_exec(move || {
                for &fd in &descriptors {
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
    }
    let status = command.status()?;
    drop(locks);
    drop(session);
    Session::exit(status)
}
