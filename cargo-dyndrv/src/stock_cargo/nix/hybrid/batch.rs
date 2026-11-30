//! Register queued compiler units, then hand the dependency graph to Nix.
use super::{
    Backend, CanonicalDrv, ChangedSource, CompileFailed, IntoBytes, ProducerReceipt, Promotion,
    Source, owned_directory, safe_artifacts, save, state, state_lock,
};
use crate::store;
use color_eyre::eyre::{self, bail};
use harmonia_store_path::{StoreDir, StorePath};
use harmonia_store_remote::{DaemonClientBuilder, DaemonStore, HandshakeDaemonStore};
use libc::{AT_FDCWD, AT_SYMLINK_NOFOLLOW};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CString, OsStr, OsString};
use std::fs;
use std::io;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs as unix_fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

impl Promotion {
    const MAX_ATTEMPTS: u8 = 2;

    fn attempts(path: &Path) -> u8 {
        fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or(0)
    }

    pub(super) fn exhausted(path: &Path) -> bool {
        Self::attempts(path) >= Self::MAX_ATTEMPTS
    }

    pub(super) fn recipe(&self) -> eyre::Result<CanonicalDrv> {
        CanonicalDrv::new(
            &self.invocation,
            &self.builder,
            self.inputs.clone(),
            &self.dependency_drvs,
        )
    }

    pub(super) fn transport_key(&self) -> String {
        Backend::digest(
            &[&self.socket, &self.real_store, &self.nix]
                .map(|path| path.as_os_str().as_bytes())
                .join(&0),
        )
    }

    pub(super) fn roots(&self, state: &Path) -> eyre::Result<PathBuf> {
        let roots = state.join("promotion-roots").join(self.transport_key());
        owned_directory(&roots)?;
        Ok(roots)
    }

    async fn daemon(&self) -> eyre::Result<impl DaemonStore + use<>> {
        Ok(DaemonClientBuilder::new()
            .build_unix(&self.socket)
            .await?
            .handshake()
            .await?)
    }

    async fn register(
        &self,
        recipe: CanonicalDrv,
        daemon: &mut impl DaemonStore,
        roots: &Path,
        uploaded: &mut BTreeSet<(PathBuf, StorePath)>,
    ) -> eyre::Result<StorePath> {
        let store_dir = StoreDir::default();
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
                daemon.add_temp_root(&input).await?;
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
            let key = (source.path.clone(), source.expected.clone());
            if uploaded.contains(&key) {
                continue;
            }
            let nar = Source::view(&source.path, &source.kind)
                .and_then(|view| view.nar())
                .map_err(|error| {
                    if error
                        .downcast_ref::<io::Error>()
                        .is_some_and(|e| e.kind() == ErrorKind::NotFound)
                    {
                        ChangedSource.into()
                    } else {
                        error
                    }
                })?;
            if store::prepared_nar_path(&nar) != source.expected {
                return Err(ChangedSource.into());
            }
            if store::add_prepared_nar(daemon, &nar).await? != source.expected {
                bail!("daemon returned a different compilation source address");
            }
            uploaded.insert(key);
        }
        let expected = recipe
            .expected_out
            .as_ref()
            .ok_or_else(|| eyre::eyre!("promotion requires an input-addressed output"))?;
        daemon.add_temp_root(expected).await?;
        let drv = recipe.register(daemon).await?;
        Self::root(daemon, roots.join(drv.to_base_path()), &drv).await?;
        Ok(drv)
    }

    async fn root(
        daemon: &mut impl DaemonStore,
        link: PathBuf,
        path: &StorePath,
    ) -> eyre::Result<()> {
        daemon.add_temp_root(path).await?;
        let absolute = path.to_absolute_path(&StoreDir::default());
        if let Err(error) = unix_fs::symlink(&absolute, &link)
            && (error.kind() != ErrorKind::AlreadyExists || fs::read_link(&link)? != absolute)
        {
            return Err(error.into());
        }
        daemon.add_indirect_root(&link.into_bytes()).await?;
        Ok(())
    }

    fn realise(&self, drvs: &[StorePath]) -> eyre::Result<()> {
        let built = Command::new(self.nix.with_file_name("nix-store"))
            .arg("--store")
            .arg(format!("unix://{}", self.socket.display()))
            .args([
                "--option",
                "substitute",
                "false",
                "--max-jobs",
                "auto",
                "--keep-going",
                "--realise",
            ])
            .args(
                drvs.iter()
                    .map(|drv| drv.to_absolute_path(&StoreDir::default())),
            )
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
        Ok(())
    }

    async fn finish(
        &self,
        daemon: &mut impl DaemonStore,
        roots: &Path,
        drv: &StorePath,
        expected: &StorePath,
    ) -> eyre::Result<()> {
        if !daemon.is_valid_path(expected).await? {
            bail!("Nix did not realize the expected input-addressed output");
        }
        self.check_result(expected)?;
        Self::root(
            daemon,
            roots.join(format!("{}-out", drv.to_base_path())),
            expected,
        )
        .await
    }

    fn check_result(&self, expected: &StorePath) -> eyre::Result<()> {
        let path = expected.to_absolute_path(&StoreDir::default());
        let result = self.real_store.join(path.strip_prefix("/")?);
        if serde_json::from_slice::<i32>(&fs::read(result.join("status.json"))?)? != 0 {
            return Err(CompileFailed.into());
        }
        if !safe_artifacts(&result.join("artifacts"))? {
            return Err(CompileFailed.into());
        }
        Ok(())
    }

    pub(super) fn renew_roots(&self, state: &Path, drv: &StorePath) {
        let roots = state.join("promotion-roots").join(self.transport_key());
        let name = drv.to_base_path();
        for link in [roots.join(&name), roots.join(format!("{name}-out"))] {
            // SAFETY: no arguments and the call cannot fail.
            let uid = unsafe { libc::geteuid() };
            if link
                .symlink_metadata()
                .is_ok_and(|info| info.is_symlink() && info.uid() == uid)
                && let Ok(path) = CString::new(link.as_os_str().as_bytes())
            {
                // SAFETY: the NUL-terminated path is valid and null times mean "now".
                unsafe {
                    libc::utimensat(
                        AT_FDCWD,
                        path.as_ptr(),
                        std::ptr::null(),
                        AT_SYMLINK_NOFOLLOW,
                    )
                };
            }
        }
    }

    pub(super) async fn build(&self, roots: &Path) -> eyre::Result<StorePath> {
        let mut daemon = self.daemon().await?;
        let recipe = self.recipe()?;
        let expected = recipe
            .expected_out
            .clone()
            .ok_or_else(|| eyre::eyre!("promotion requires an input-addressed output"))?;
        let drv = self
            .register(recipe, &mut daemon, roots, &mut BTreeSet::new())
            .await?;
        self.realise(std::slice::from_ref(&drv))?;
        self.finish(&mut daemon, roots, &drv, &expected).await?;
        Ok(expected)
    }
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
        "source-signatures",
        "failed-promotions",
        "spool",
        "confirmed-producers",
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
    let mut groups = BTreeMap::<_, BTreeMap<StorePath, QueuedPromotion>>::new();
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
        let prepare = || -> eyre::Result<_> {
            let promotion: Promotion = serde_json::from_slice(&fs::read(&path)?)?;
            let recipe = promotion.recipe()?;
            let expected = recipe
                .expected_out
                .clone()
                .ok_or_else(|| eyre::eyre!("promotion requires an input-addressed output"))?;
            Ok((promotion, recipe, expected))
        };
        match prepare() {
            Ok((promotion, recipe, expected)) => {
                groups.entry(promotion.transport_key()).or_default().insert(
                    expected,
                    QueuedPromotion {
                        path,
                        failure,
                        promotion,
                        recipe,
                    },
                );
            }
            Err(error) => failed += record_result(&path, &failure, Err(error), true)?,
        }
    }
    for mut group in groups.into_values() {
        failed += promote_batch(&state, &mut group).await?;
    }
    prune(&state)?;
    if failed != 0 {
        bail!("{failed} promotion record(s) failed");
    }
    Ok(())
}

struct QueuedPromotion {
    path: PathBuf,
    failure: PathBuf,
    promotion: Promotion,
    recipe: CanonicalDrv,
}

fn record_result(
    path: &Path,
    failure: &Path,
    result: eyre::Result<()>,
    terminal: bool,
) -> eyre::Result<usize> {
    match result {
        Ok(()) => {
            fs::remove_file(path)?;
            let _ = fs::remove_file(failure);
            Ok(0)
        }
        Err(error) if error.is::<ChangedSource>() => {
            fs::remove_file(path)?;
            Ok(0)
        }
        Err(error) => {
            let attempts = if terminal || error.is::<CompileFailed>() {
                Promotion::MAX_ATTEMPTS
            } else {
                Promotion::attempts(failure) + 1
            };
            save(failure, &attempts)?;
            if attempts >= Promotion::MAX_ATTEMPTS {
                fs::remove_file(path)?;
            }
            eprintln!("promotion {}: {error}", path.display());
            Ok(1)
        }
    }
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum Rejected {
    Retry,
    Discard,
}

impl Rejected {
    fn from_record(path: &Path) -> Self {
        if path.exists() {
            Self::Retry
        } else {
            Self::Discard
        }
    }

    fn discard_record(self, path: &Path) -> io::Result<()> {
        if self == Self::Discard {
            fs::remove_file(path)?;
        }
        Ok(())
    }
}

async fn promote_batch(
    state: &Path,
    queue: &mut BTreeMap<StorePath, QueuedPromotion>,
) -> eyre::Result<usize> {
    let Some(first) = queue.values().next() else {
        return Ok(0);
    };
    let roots = first.promotion.roots(state)?;
    let mut failed = 0;
    let mut daemon = match first.promotion.daemon().await {
        Ok(daemon) => daemon,
        Err(error) => {
            for record in queue.values() {
                failed += record_result(
                    &record.path,
                    &record.failure,
                    Err(eyre::eyre!("{error}")),
                    false,
                )?;
            }
            return Ok(failed);
        }
    };
    let mut unavailable = BTreeMap::<StorePath, Rejected>::new();
    let blocked = |promotion: &Promotion, unavailable: &BTreeMap<_, _>| {
        promotion
            .dependency_drvs
            .keys()
            .filter_map(|input| unavailable.get(input))
            .copied()
            .max()
    };
    let mut reusable = BTreeSet::new();
    let mut uploaded = BTreeSet::new();
    let mut registered = Vec::new();
    while !queue.is_empty() {
        let ready: Vec<_> = queue
            .iter()
            .filter(|(_, record)| {
                record
                    .promotion
                    .dependency_drvs
                    .keys()
                    .all(|input| !queue.contains_key(input))
            })
            .map(|(output, _)| output.clone())
            .collect();
        if ready.is_empty() {
            for record in queue.values() {
                failed += record_result(
                    &record.path,
                    &record.failure,
                    Err(eyre::eyre!("cyclic promotion inputs")),
                    true,
                )?;
            }
            break;
        }
        for output in ready {
            let record = queue.remove(&output).expect("ready record was queued");
            let QueuedPromotion {
                path,
                failure,
                promotion,
                recipe,
            } = record;
            if let Some(rejected) = blocked(&promotion, &unavailable) {
                rejected.discard_record(&path)?;
                unavailable.insert(output, rejected);
                continue;
            }
            let result = async {
                ProducerReceipt::validate_all(&promotion.provisional_producers, state)?;
                for (owner, identity) in &promotion.dependency_drvs {
                    if !reusable.contains(owner) {
                        daemon.add_temp_root(owner).await?;
                        daemon.add_temp_root(&identity.drv).await?;
                        if !daemon.is_valid_path(owner).await?
                            || !daemon.is_valid_path(&identity.drv).await?
                        {
                            return Err(ChangedSource.into());
                        }
                        if let Err(error) = promotion.check_result(owner) {
                            return if error.is::<CompileFailed>() {
                                Err(ChangedSource.into())
                            } else {
                                Err(error)
                            };
                        }
                        reusable.insert(owner.clone());
                    }
                }
                promotion
                    .register(recipe, &mut daemon, &roots, &mut uploaded)
                    .await
            }
            .await;
            match result {
                Ok(drv) => {
                    reusable.insert(output.clone());
                    registered.push((output, drv, promotion, path, failure));
                }
                Err(error) => {
                    failed += record_result(&path, &failure, Err(error), false)?;
                    unavailable.insert(output, Rejected::from_record(&path));
                }
            }
        }
    }
    if let Some((_, _, transport, _, _)) = registered.first() {
        let drvs: Vec<_> = registered.iter().map(|(_, drv, ..)| drv.clone()).collect();
        let batch = transport.realise(&drvs);
        for (output, drv, promotion, path, failure) in registered {
            if let Some(rejected) = blocked(&promotion, &unavailable) {
                rejected.discard_record(&path)?;
                unavailable.insert(output, rejected);
                continue;
            }
            let result = async {
                if batch.is_err() && !daemon.is_valid_path(&output).await? {
                    promotion.realise(std::slice::from_ref(&drv))?;
                }
                promotion.finish(&mut daemon, &roots, &drv, &output).await
            }
            .await;
            let rejected = result.is_err();
            failed += record_result(&path, &failure, result, false)?;
            if rejected {
                unavailable.insert(output, Rejected::from_record(&path));
            }
        }
    }
    Ok(failed)
}
