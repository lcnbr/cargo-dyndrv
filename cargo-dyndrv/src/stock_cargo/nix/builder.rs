//! Select the executable that Nix runs for every compiler derivation.
//!
//! Its store path is part of every cached compiler key. The packaged driver
//! therefore names the separately built `cargo-dyndrv-builder`, whose inputs
//! exclude the driver, instead of its own frequently changing executable.
use super::Backend;
use crate::tools::Tool;
use color_eyre::eyre::{self, Context, bail};
use harmonia_store_path::{StoreDir, StorePath};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::{env, fs, io};

/// Overrides the packaged builder at run time. The Nix package sets the same
/// name at compile time to supply the default.
pub(super) const VARIABLE: &str = "CARGO_DYNDRV_BUILDER";
const PACKAGED: Option<&str> = option_env!("CARGO_DYNDRV_BUILDER");
/// Records a launcher's selection in its private session directory.
const PIN: &str = "builder.json";

pub(super) fn builder_executable() -> eyre::Result<PathBuf> {
    select(env::var_os(VARIABLE), PACKAGED, env::current_exe)
}

fn select(
    runtime: Option<OsString>,
    packaged: Option<&str>,
    driver: impl FnOnce() -> io::Result<PathBuf>,
) -> eyre::Result<PathBuf> {
    // Plain Cargo builds have no packaged builder. The driver implements the
    // same command, but its path changes with every driver build.
    configured(runtime, packaged)?.map_or_else(|| Ok(driver()?), Ok)
}

fn configured(runtime: Option<OsString>, packaged: Option<&str>) -> eyre::Result<Option<PathBuf>> {
    // A broken selection must not silently change every compiler key.
    runtime
        .filter(|path| !path.is_empty())
        .or_else(|| packaged.filter(|path| !path.is_empty()).map(OsString::from))
        .map(|path| validate(Path::new(&path)))
        .transpose()
}

fn validate(path: &Path) -> eyre::Result<PathBuf> {
    let resolve = || {
        if !path.is_absolute() {
            bail!("the path must be absolute");
        }
        // Profile and result links name the same builder. Resolve them so that
        // the key holds the builder's own store path, not one that changes
        // around it.
        let resolved = path.canonicalize()?;
        Tool::bound(&StoreDir::default(), &resolved)?;
        Ok(resolved)
    };
    resolve().wrap_err_with(|| {
        format!(
            "{VARIABLE} does not name a usable sandbox builder: {}",
            path.display()
        )
    })
}

/// One launcher's builder selection, resolved once for all of its compilers.
pub(in crate::stock_cargo) struct Pin(Option<PathBuf>);

impl Pin {
    pub(in crate::stock_cargo) fn select() -> eyre::Result<Self> {
        configured(env::var_os(VARIABLE), PACKAGED).map(Self)
    }

    pub(super) fn save(&self, session: &Path) -> eyre::Result<()> {
        Backend::write_json(&session.join(PIN), &self.0)
    }

    /// Returns the session's builder, or `None` if none was configured and the
    /// driver itself cannot be one. Only that case may compile natively: an
    /// unreadable pin or an unusable pinned builder is an error.
    pub(super) fn load(session: &Path) -> eyre::Result<Option<PathBuf>> {
        let pinned: Option<PathBuf> = fs::read(session.join(PIN))
            .map_err(eyre::Report::from)
            .and_then(|bytes| Ok(serde_json::from_slice(&bytes)?))
            .wrap_err_with(|| format!("this session has no readable {VARIABLE} selection"))?;
        match pinned {
            Some(path) => validate(&path).map(Some),
            None => {
                let driver = env::current_exe()?;
                Ok(Tool::bound(&StoreDir::default(), &driver)
                    .is_ok()
                    .then_some(driver))
            }
        }
    }
}

/// The running driver's own store path, if it is installed in the store.
pub(super) fn driver_store() -> io::Result<Option<StorePath>> {
    Ok(Backend::store_path(&env::current_exe()?).ok())
}

/// Removes the running driver's directories from a compiler's `PATH`.
///
/// Development shells put the driver there. Compilers never run it, but its
/// store path would give every driver build its own compiler keys. A store path
/// that also supplies one of the `required` executables is kept.
pub(super) fn compiler_path<'a>(
    path: &OsStr,
    driver: Option<&StorePath>,
    required: impl IntoIterator<Item = &'a Path>,
) -> eyre::Result<OsString> {
    let Some(driver) = driver else {
        return Ok(path.to_owned());
    };
    // Entries can be missing or reach the driver through links.
    let inside = |path: &Path| {
        let owned = |path: &Path| Backend::store_path(path).is_ok_and(|root| root == *driver);
        owned(path) || path.canonicalize().is_ok_and(|path| owned(&path))
    };
    if required
        .into_iter()
        .any(|program| inside(program) || program.parent().is_some_and(inside))
    {
        return Ok(path.to_owned());
    }
    Ok(env::join_paths(
        env::split_paths(path).filter(|entry| !inside(entry)),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs as unix_fs;
    use std::process;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TemporaryDirectory(PathBuf);

    impl TemporaryDirectory {
        fn new() -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = env::temp_dir().join(format!("dyndrv-builder-{}-{unique}", process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TemporaryDirectory {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    // Two distinct packaged executables. Selection only inspects the files.
    const FIRST: &str = env!("BUILD_WRAP");
    const SECOND: &str = env!("COMPILE_WRAP");

    fn unused() -> io::Result<PathBuf> {
        panic!("a configured builder must not fall back to the driver")
    }

    #[test]
    fn runtime_builder_overrides_the_packaged_builder() {
        assert_ne!(FIRST, SECOND);
        assert_eq!(
            select(Some(FIRST.into()), Some(SECOND), unused).unwrap(),
            Path::new(FIRST)
        );
        assert_eq!(
            select(Some(FIRST.into()), None, unused).unwrap(),
            Path::new(FIRST)
        );
    }

    #[test]
    fn unset_or_empty_runtime_builder_uses_the_packaged_builder() {
        for runtime in [None, Some(OsString::new())] {
            assert_eq!(
                select(runtime, Some(SECOND), unused).unwrap(),
                Path::new(SECOND)
            );
        }
    }

    #[test]
    fn unpackaged_driver_falls_back_to_its_own_executable() {
        let driver = PathBuf::from("/build/target/debug/cargo-dyndrv");
        for (runtime, packaged) in [(None, None), (Some(OsString::new()), Some(""))] {
            assert_eq!(
                select(runtime, packaged, || Ok(driver.clone())).unwrap(),
                driver
            );
        }
    }

    #[test]
    fn invalid_configured_builders_fail_without_any_fallback() {
        let root = TemporaryDirectory::new();
        let local = root.0.join("local-builder");
        fs::copy(FIRST, &local).unwrap();
        let store_directory = Path::new(FIRST).parent().unwrap();
        for path in [
            PathBuf::from("cargo-dyndrv-builder"),
            root.0.join("missing"),
            local,
            store_directory.to_path_buf(),
            "/nix/store/00000000000000000000000000000000-missing/bin/builder".into(),
        ] {
            let error = select(Some(path.clone().into()), Some(SECOND), unused).unwrap_err();
            assert!(
                error.to_string().contains(VARIABLE),
                "{}: {error}",
                path.display()
            );
            // A stale packaged default is just as explicit as an override.
            assert!(select(None, path.to_str(), unused).is_err());
        }
    }

    #[test]
    fn builder_links_resolve_to_the_store_executable() {
        let root = TemporaryDirectory::new();
        let link = root.0.join("cargo-dyndrv-builder");
        unix_fs::symlink(FIRST, &link).unwrap();
        assert_eq!(
            select(Some(link.into()), Some(SECOND), unused).unwrap(),
            Path::new(FIRST)
        );
    }

    #[test]
    fn pinned_builder_outlives_the_link_that_selected_it() {
        let root = TemporaryDirectory::new();
        let link = root.0.join("cargo-dyndrv-builder");
        unix_fs::symlink(FIRST, &link).unwrap();
        let pin = Pin(configured(Some(link.clone().into()), None).unwrap());
        pin.save(&root.0).unwrap();
        fs::remove_file(link).unwrap();
        assert_eq!(
            Pin::load(&root.0).unwrap().as_deref(),
            Some(Path::new(FIRST))
        );
    }

    #[test]
    fn unusable_pins_are_errors_and_only_unconfigured_sessions_have_no_builder() {
        let root = TemporaryDirectory::new();
        let error = |root: &Path| Pin::load(root).unwrap_err().to_string();
        assert!(error(&root.0).contains(VARIABLE), "a missing pin");
        fs::write(root.0.join(PIN), "{").unwrap();
        assert!(error(&root.0).contains(VARIABLE), "a malformed pin");
        fs::remove_file(root.0.join(PIN)).unwrap();
        let collected = "/nix/store/00000000000000000000000000000000-gone/bin/builder";
        Pin(Some(collected.into())).save(&root.0).unwrap();
        assert!(error(&root.0).contains(collected), "a collected builder");
        fs::remove_file(root.0.join(PIN)).unwrap();
        // This test executable is outside the store, like a local driver build.
        Pin(None).save(&root.0).unwrap();
        assert_eq!(Pin::load(&root.0).unwrap(), None);
    }

    #[test]
    fn compiler_path_drops_only_the_driver_directories() {
        // A real store directory stands in for the driver's package.
        let package = Path::new(FIRST).parent().unwrap();
        let driver = Backend::store_path(package).unwrap();
        let root = TemporaryDirectory::new();
        let profile = root.0.join("profile");
        unix_fs::symlink(package, &profile).unwrap();
        let missing = root.0.join("missing");
        let kept = [
            Path::new(SECOND).parent().unwrap(),
            Path::new("/nix/store/11111111111111111111111111111111-missing/bin"),
            &missing,
            Path::new(""),
        ];
        let path = env::join_paths(kept.into_iter().chain([package, &profile])).unwrap();
        let expected = env::join_paths(kept).unwrap();
        let compiler = Path::new(SECOND);
        assert_eq!(
            compiler_path(&path, Some(&driver), [compiler]).unwrap(),
            expected
        );
        // A driver outside the store has no directory to remove, and a store
        // path shared with the compiler or builder must stay.
        assert_eq!(compiler_path(&path, None, [compiler]).unwrap(), path);
        for required in [Path::new(FIRST), &profile.join("rustc")] {
            assert_eq!(
                compiler_path(&path, Some(&driver), [compiler, required]).unwrap(),
                path
            );
        }
        // Entries of a driver that no longer exists are recognized by name.
        let collected = Path::new("/nix/store/00000000000000000000000000000000-gone/bin");
        let gone = Backend::store_path(collected).unwrap();
        assert_eq!(
            compiler_path(collected.as_os_str(), Some(&gone), [compiler]).unwrap(),
            ""
        );
    }
}
