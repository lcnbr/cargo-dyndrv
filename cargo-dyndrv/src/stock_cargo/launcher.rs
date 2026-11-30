//! Establish stable source paths without staging the working tree.
use super::hybrid;
use color_eyre::eyre::{self, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    fs,
    os::unix::{fs::MetadataExt, process::CommandExt},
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

    fn read(layout: &Layout, workspace: &Path, target: &Path) -> eyre::Result<Self> {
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
        let output = Command::new(&layout.cargo)
            .args([
                "metadata",
                "--format-version=1",
                "--no-deps",
                "--offline",
                "--config",
            ])
            .arg(&layout.vendor_config)
            .env("CARGO_TARGET_DIR", target)
            .current_dir(workspace)
            .output()?;
        if !output.status.success() {
            bail!(
                "Cargo could not locate its build directory: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let metadata: Workspace = serde_json::from_slice(&output.stdout)?;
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
            return Ok(layout.stage.join("target"));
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
    fn bind(&self, layout: &Layout, target: &Path) -> eyre::Result<PathBuf> {
        let physical = self.physical(layout, target)?;
        if self.build_directory != target {
            fs::create_dir_all(&physical)?;
            fs::create_dir_all(&self.build_directory)?;
            source_wrap::overlay::bind_directory(&physical, &self.build_directory)?;
        }
        Ok(physical)
    }
}

impl Layout {
    #[cfg(target_os = "linux")]
    fn mount(&self) -> eyre::Result<(BuildDirectory, PathBuf)> {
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
        let build = BuildDirectory::read(self, &workspace, &target)?;
        let physical = build.bind(self, &target)?;
        Ok((build, physical))
    }

    #[cfg(not(target_os = "linux"))]
    fn mount(&self) -> eyre::Result<(BuildDirectory, PathBuf)> {
        bail!("hybrid workspace mounts require Linux")
    }
}

pub(super) fn clean(arguments: &[OsString]) -> eyre::Result<()> {
    let [layout] = arguments else {
        bail!("usage: cargo-dyndrv hybrid-clean LAYOUT");
    };
    let layout: Layout = serde_json::from_slice(&fs::read(layout)?)?;
    let build: BuildDirectory =
        serde_json::from_slice(&fs::read(layout.stage.join("build-directory.json"))?)?;
    let physical = build.physical(&layout, &layout.logical.join("target"))?;
    for path in [physical, layout.stage.join("target")] {
        match fs::remove_dir_all(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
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
    let mut command = Command::new(program);
    command.args(args);
    hybrid::Settings::apply(&mut command, &config, &hybrid::state()?)?;
    if synchronous {
        command.env(hybrid::SYNCHRONOUS, "1");
    } else {
        command.env_remove(hybrid::SYNCHRONOUS);
    }
    if let Some(layout) = layout {
        let (build, physical_build) = layout.mount()?;
        command
            .current_dir(layout.logical.join("ws"))
            .env("CARGO_TARGET_DIR", layout.logical.join("target"))
            .env("CARGO_DYNDRV_HYBRID_BUILD_DIR", build.build_directory)
            .env("CARGO_DYNDRV_HYBRID_PHYSICAL_BUILD_DIR", physical_build)
            .env(
                "CARGO_DYNDRV_HYBRID_PHYSICAL_TARGET",
                layout.stage.join("target"),
            );
    }
    Err(command.exec().into())
}
