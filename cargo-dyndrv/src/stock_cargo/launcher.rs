//! Establish stable source paths without staging the working tree.
use super::{Session, hybrid};
use crate::source::{CARGO_CONFIG_NAMES, cargo_config_has_environment, resolve_target_directory};
use color_eyre::eyre::{self, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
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
        let build = BuildDirectory::read(self, &workspace, &target, environment, program, args)?;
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
        _program: &OsStr,
        _args: &[OsString],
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
    let environment = settings.environment();
    let mut command = Command::new(program);
    command.args(args).env_clear().envs(&environment);
    let state = hybrid::state()?;
    let (cwd, outputs, locks, mounted) = if let Some(layout) = layout {
        let (build, physical_build, locks) = layout.mount(&environment, program, args)?;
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
