//! Run one immutable compiler invocation inside a private Nix sandbox.
//!
//! The `cargo-dyndrv-builder` executable is the `builder` of every compiler
//! derivation, so its store path is part of every cached compiler key. Keep this
//! crate to the code that executes in the sandbox and the types it shares with
//! the driver. Host-side scheduling, daemon access and delivery belong in
//! `cargo-dyndrv`, where changing them leaves the cache valid.
pub mod incremental;
mod invocation;
pub mod jobserver;
pub mod metadata;
mod process;

pub use invocation::{CompilerOutput, Invocation};
pub use process::{CapturedProcess, monotonic_seconds};

use data_encoding::HEXLOWER;
use eyre::bail;
use memchr::memmem::Finder;
use process::{children_cpu, compiler_output};
use serde::Serialize;
use sha2::{Digest, Sha256};
use source_wrap::Verifier;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::OpenOptionsExt,
        process::ExitStatusExt,
    },
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    time::Instant,
};

/// First argument of every compiler derivation, before its request path.
pub const COMMAND: &str = "stock-compile";
/// Inherited dependency map published beside a hybrid compiler result.
pub const DEPENDENCIES: &str = "hybrid-dependencies.json";
/// Sandbox location of a hybrid unit's generated sources.
pub const GENERATED_OUT: &str = "/build/.cargo-dyndrv-target/generated-out";

const STORE: &str = "/nix/store";

pub fn digest(bytes: &[u8]) -> String {
    HEXLOWER.encode(&Sha256::digest(bytes))
}

/// Return the validated `HASH-NAME` component of a path in the Nix store.
/// The driver parses the same component with harmonia and tests that they agree.
pub fn store_name(path: &Path) -> eyre::Result<&str> {
    let part = path
        .strip_prefix(STORE)?
        .components()
        .next()
        .ok_or_else(|| eyre::eyre!("missing store path"))?;
    let Component::Normal(part) = part else {
        bail!("invalid store path")
    };
    let part = part
        .to_str()
        .ok_or_else(|| eyre::eyre!("non-UTF8 store path"))?;
    let valid = part.split_at_checked(32).is_some_and(|(hash, rest)| {
        hash.bytes()
            .all(|byte| b"0123456789abcdfghijklmnpqrsvwxyz".contains(&byte))
            && rest.strip_prefix('-').is_some_and(|name| {
                (1..=211).contains(&name.len())
                    && name
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"+-_?=.".contains(&byte))
            })
    });
    if !valid {
        bail!("invalid store path: {part}");
    }
    Ok(part)
}

/// Return the store object containing `path`.
pub fn store_path(path: &Path) -> eyre::Result<PathBuf> {
    Ok(Path::new(STORE).join(store_name(path)?))
}

pub fn scratch(path: &Path) -> eyre::Result<()> {
    if !path.is_absolute()
        || !["/tmp", "/build"].iter().any(|root| path.starts_with(root))
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
    {
        bail!("initial Nix bridge requires normalized absolute scratch paths under /tmp or /build")
    }
    Ok(())
}

pub fn write_json(path: &Path, value: &impl Serialize) -> eyre::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    serde_json::to_writer(&mut file, value)?;
    file.write_all(b"\n")?;
    Ok(())
}

// Canonicalize existing components, including symlink parents, while allowing a
// not-yet-created target directory. Resolve .. after its preceding component.
pub fn resolve_target_directory(path: &Path) -> eyre::Result<PathBuf> {
    if !path.is_absolute() {
        bail!("Cargo target directory must be absolute");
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
            Component::Prefix(_) => bail!("unsupported target path prefix"),
        }
    }
    Ok(resolved)
}

pub fn safe_artifacts(directory: &Path) -> eyre::Result<bool> {
    let needle = GENERATED_OUT.as_bytes();
    let search = Finder::new(needle);
    let mut buf = vec![0; 128 * 1024 + needle.len()];
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            bail!("unsupported compiler artifact type");
        }
        if entry.path().extension() == Some(OsStr::new("d")) {
            continue;
        }
        let mut file = File::open(entry.path())?;
        let mut carry = 0;
        loop {
            let read = file.read(&mut buf[carry..])?;
            if read == 0 {
                break;
            }
            let end = carry + read;
            if search.find(&buf[..end]).is_some() {
                return Ok(false);
            }
            carry = end.min(needle.len() - 1);
            buf.copy_within(end - carry..end, 0);
        }
    }
    Ok(true)
}

pub fn dependencies_built(dependencies: &BTreeMap<PathBuf, PathBuf>) -> eyre::Result<bool> {
    let mut checked = BTreeSet::new();
    for input in dependencies.values() {
        let root = store_path(input)?;
        if checked.insert(root.clone())
            && serde_json::from_slice::<i32>(&fs::read(root.join("status.json"))?)? != 0
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Execute the request named by a `stock-compile REQUEST` derivation.
pub fn run(arguments: &[OsString]) -> eyre::Result<()> {
    let [request] = arguments else {
        bail!("stock-compile requires one immutable invocation")
    };
    store_path(Path::new(request))?;
    if std::env::current_dir()? != Path::new("/build") {
        bail!("stock-compile requires a private Nix /build")
    }
    let output =
        PathBuf::from(std::env::var_os("out").ok_or_else(|| eyre::eyre!("missing Nix output"))?);
    store_path(&output)?;
    let request_bytes = fs::read(request)?;
    let mut invocation: Invocation = serde_json::from_slice(&request_bytes)?;
    if invocation.private_target && !invocation.source_overlay {
        bail!("private target storage requires source overlays");
    }
    if !invocation.hybrid || !invocation.source.starts_with("/nix/store") {
        scratch(&invocation.source)?;
    }
    scratch(&invocation.target)?;
    invocation.output.validate(&invocation.target)?;
    let arguments: Vec<_> = invocation
        .arguments
        .iter()
        .map(|a| OsString::from_vec(a.clone()))
        .collect();
    let expected_incremental =
        incremental::State::from_args(&arguments, &invocation.target, &invocation.output)?;
    if expected_incremental
        .as_ref()
        .map(|state| (&state.directory, &state.unit))
        != invocation
            .incremental
            .as_ref()
            .map(|state| (&state.directory, &state.unit))
    {
        bail!("incremental declaration does not match compiler arguments");
    }
    if !invocation.trees.keys().any(|source| {
        invocation.cwd.starts_with(source)
            || invocation.hybrid && source.starts_with(&invocation.cwd)
    }) || invocation.source.starts_with(&invocation.target)
    {
        bail!("invalid invocation layout")
    }
    if invocation.hybrid && !dependencies_built(&invocation.dependencies)? {
        fs::create_dir(&output)?;
        write_json(&output.join("status.json"), &1)?;
        return Ok(());
    }
    let input_started = Instant::now();
    let mut materializer = if invocation.source_overlay {
        source_wrap::Materializer::overlay(Path::new("/build/.dyndrv-source-overlays"))?
    } else {
        source_wrap::Materializer::Copy
    };
    for (destination, input) in &invocation.trees {
        store_path(input)?;
        if destination != input {
            scratch(destination)?;
            fs::create_dir_all(destination.parent().unwrap())?;
            materializer.materialize(input, destination, &invocation.writable(destination))?;
        }
    }
    let trees_ready = input_started.elapsed().as_secs_f64();
    if let Some(state) = &invocation.incremental {
        if invocation
            .dependencies
            .keys()
            .any(|path| path.starts_with(&state.directory))
        {
            bail!("incremental state overlaps compiler dependencies");
        }
        state.restore()?;
    }
    let products = invocation
        .incremental
        .as_ref()
        .filter(|state| state.observe)
        .map(|state| incremental::Products::capture(&state.directory))
        .transpose()?;
    let incremental_ready = input_started.elapsed().as_secs_f64();
    if let Some(directory) = invocation.output.directory() {
        fs::create_dir_all(directory)?;
    }
    for (target, input) in &invocation.dependencies {
        if !target.starts_with(&invocation.target) {
            bail!("dependency destination escapes target")
        }
        store_path(input)?;
        fs::create_dir_all(target.parent().unwrap())?;
        if target.symlink_metadata().is_ok() {
            bail!("duplicate dependency destination")
        }
        fs::copy(input, target)?;
    }
    eprintln!(
        "DYNDRV_STOCK_INPUTS_READY {}",
        serde_json::json!({
            "treeSeconds": trees_ready,
            "incrementalSeconds": incremental_ready - trees_ready,
            "incremental": invocation.incremental,
            "dependencySeconds": input_started.elapsed().as_secs_f64() - incremental_ready,
            "trees": invocation.trees,
            "dependencyFiles": invocation.dependencies.len()
        })
    );
    let program = OsStr::from_bytes(&invocation.program);
    store_path(Path::new(&program))?;
    let env = invocation
        .environment
        .iter()
        .map(|(k, v)| (OsStr::from_bytes(k), OsStr::from_bytes(v)));
    let mut command = Command::new(program);
    command
        .args(invocation.arguments.iter().map(|a| OsStr::from_bytes(a)))
        .env_clear()
        .envs(env)
        .current_dir(&invocation.cwd)
        .stdin(Stdio::null());
    let jobserver = invocation
        .jobserver
        .then(|| jobserver::Pipe::receive(&digest(&request_bytes)))
        .transpose()?;
    if let Some(pipe) = &jobserver {
        pipe.configure(&mut command);
    }
    eprintln!(
        "DYNDRV_STOCK_COMPILER_START {}",
        serde_json::json!({
            "monotonicSeconds": monotonic_seconds()?,
            "program": command.get_program().as_bytes(),
            "arguments": command.get_args().map(OsStrExt::as_bytes).collect::<Vec<_>>(),
            "cwd": command.get_current_dir(),
            "environmentNames": command.get_envs().map(|(name, _)| name.as_bytes()).collect::<Vec<_>>()
        })
    );
    // This builder reaps one compiler. Its waited-child CPU includes
    // descendants the compiler reaped (such as linkers), but not this
    // builder's staging, validation, publication or Nix queue time.
    let (user_before, system_before) = children_cpu()?;
    let compiler_started = Instant::now();
    let result = compiler_output(&mut command, invocation.stdin.take(), |line| {
        metadata::emit(line, &invocation.output, &mut std::io::stderr().lock())
            .map_err(|error| std::io::Error::other(error.to_string()))
    })?;
    let compiler_seconds = compiler_started.elapsed().as_secs_f64();
    let (user_after, system_after) = children_cpu()?;
    eprintln!(
        "DYNDRV_STOCK_COMPILER_FINISH {}",
        serde_json::json!({
            "monotonicSeconds": monotonic_seconds()?,
            "seconds": compiler_seconds,
            "userSeconds": user_after - user_before,
            "systemSeconds": system_after - system_before,
            "cpuAccounting": "waited compiler and its reaped descendants; excludes builder and Nix service",
            "exitCode": result.status.code()
        })
    );
    if invocation.hybrid && !result.status.success() {
        std::io::stderr().write_all(&result.stderr)?;
        if result.status.code().is_none() {
            bail!("hybrid compiler was interrupted with {}", result.status);
        }
        // An ordinary compiler failure records only its exit status.
        // Promotion can quarantine this key without publishing artifacts.
        fs::create_dir(&output)?;
        write_json(&output.join("status.json"), &result.status.into_raw())?;
        return Ok(());
    }
    let publication_started = Instant::now();
    if let Some(products) = products {
        products.report(&invocation.incremental.as_ref().unwrap().directory)?;
    }
    let source_verification_started = Instant::now();
    let mut verifier = Verifier::default();
    for (destination, input) in &invocation.trees {
        if destination != input {
            verifier.verify_unchanged(input, destination, &invocation.writable(destination))?;
        }
    }
    let source_verification_seconds = source_verification_started.elapsed().as_secs_f64();
    let dependency_verification_started = Instant::now();
    for (target, input) in &invocation.dependencies {
        if !verifier.same_contents(target, input)? {
            bail!("compiler changed dependency input")
        }
    }
    let dependency_verification_seconds = dependency_verification_started.elapsed().as_secs_f64();
    let artifact_publication_started = Instant::now();
    // Nix may mount /tmp and /build on different filesystems. Keep the
    // hard-link staging inside the writable output, including when its
    // parent is a read-only generated input tree.
    let stage = invocation
        .output
        .directory()
        .unwrap_or(Path::new("/build"))
        .join(".dyndrv-result");
    fs::create_dir(&stage)?;
    let artifacts = match &invocation.output {
        CompilerOutput::Directory(directory) => fs::read_dir(directory)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<_>>>()?,
        CompilerOutput::File(path) if path.try_exists()? => vec![path.clone()],
        CompilerOutput::File(_) | CompilerOutput::Stdout => Vec::new(),
    };
    for artifact in artifacts {
        if artifact != stage && !invocation.dependencies.contains_key(&artifact) {
            if !artifact.symlink_metadata()?.is_file() {
                bail!("unsupported compiler output directory or special file")
            }
            fs::hard_link(&artifact, stage.join(artifact.file_name().unwrap()))?;
        }
    }
    if invocation.hybrid && !safe_artifacts(&stage)? {
        fs::create_dir(&output)?;
        write_json(&output.join("status.json"), &1)?;
        return Ok(());
    }
    fs::create_dir(&output)?;
    compile_wrap::publish(&stage, &output.join("artifacts"))?;
    let artifact_publication_seconds = artifact_publication_started.elapsed().as_secs_f64();
    let incremental_publication_started = Instant::now();
    if let Some(state) = &invocation.incremental
        && !invocation.hybrid
    {
        state.publish(&output)?;
    }
    if invocation.hybrid {
        write_json(&output.join(DEPENDENCIES), &invocation.dependencies)?;
    }
    let incremental_publication_seconds = incremental_publication_started.elapsed().as_secs_f64();
    fs::write(output.join("stdout"), result.stdout)?;
    fs::write(output.join("stderr"), result.stderr)?;
    // A failed compiler result is data, not a failed Nix transport. Cargo
    // and build scripts receive the actual status after artifact delivery.
    write_json(&output.join("status.json"), &result.status.into_raw())?;
    eprintln!(
        "DYNDRV_STOCK_OUTPUT_PUBLISHED {}",
        serde_json::json!({
            "verificationAndPublicationSeconds": publication_started.elapsed().as_secs_f64(),
            "sourceVerificationSeconds": source_verification_seconds,
            "dependencyVerificationSeconds": dependency_verification_seconds,
            "artifactPublicationSeconds": artifact_publication_seconds,
            "incrementalPublicationSeconds": incremental_publication_seconds
        })
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    pub(crate) struct TemporaryDirectory(pub PathBuf);

    impl TemporaryDirectory {
        pub(crate) fn new() -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "dyndrv-stock-compile-{}-{unique}",
                std::process::id()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TemporaryDirectory {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn digests_are_lowercase_sha256() {
        assert_eq!(
            digest(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn store_paths_name_the_containing_object() {
        let root = "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-name-1.0";
        for path in [root.to_owned(), format!("{root}/bin/tool")] {
            assert_eq!(store_path(Path::new(&path)).unwrap(), Path::new(root));
        }
        for path in [
            "/nix/store",
            "/nix/store/..",
            "/nix/store/name",
            "/nix/store/e123456789abcdfghijklmnpqrsvwxyz-name",
            "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-",
            "/tmp/0123456789abcdfghijklmnpqrsvwxyz-name",
        ] {
            assert!(store_path(Path::new(path)).is_err(), "{path}");
        }
    }

    #[test]
    fn scratch_paths_are_normalized_and_private() {
        for path in ["/tmp/target", "/build/source"] {
            scratch(Path::new(path)).unwrap();
        }
        for path in ["build", "/home/user", "/tmp/../etc", "/builder"] {
            assert!(scratch(Path::new(path)).is_err(), "{path}");
        }
    }

    #[test]
    fn json_records_never_replace_an_existing_file() {
        let root = TemporaryDirectory::new();
        let path = root.0.join("status.json");
        write_json(&path, &1).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"1\n");
        assert!(write_json(&path, &0).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"1\n");
    }

    #[test]
    fn artifacts_containing_the_generated_path_are_unsafe_except_dep_info() {
        let root = TemporaryDirectory::new();
        fs::write(root.0.join("fixture.d"), GENERATED_OUT).unwrap();
        fs::write(
            root.0.join("clean.rlib"),
            b"/build/.cargo-dyndrv-target/deps",
        )
        .unwrap();
        assert!(safe_artifacts(&root.0).unwrap());
        // Straddle the search buffer so that the carried prefix is required.
        for offset in [0, 128 * 1024 - 7, 128 * 1024 + 11] {
            let mut bytes = vec![b'x'; offset];
            bytes.extend_from_slice(GENERATED_OUT.as_bytes());
            fs::write(root.0.join("unsafe.rlib"), bytes).unwrap();
            assert!(!safe_artifacts(&root.0).unwrap(), "offset {offset}");
        }
        fs::remove_file(root.0.join("unsafe.rlib")).unwrap();
        fs::create_dir(root.0.join("directory")).unwrap();
        assert!(safe_artifacts(&root.0).is_err());
    }

    #[test]
    fn dependencies_must_belong_to_readable_store_results() {
        assert!(dependencies_built(&BTreeMap::new()).unwrap());
        for input in [
            "/tmp/result/artifacts/libfixture.rlib",
            "/nix/store/00000000000000000000000000000000-missing/artifacts/libfixture.rlib",
        ] {
            let dependencies = BTreeMap::from([("/build/target/lib".into(), input.into())]);
            assert!(dependencies_built(&dependencies).is_err(), "{input}");
        }
    }

    #[test]
    fn requests_require_one_store_path_and_a_private_build_directory() {
        let request = "/nix/store/00000000000000000000000000000000-stock-cargo-invocation.json";
        assert!(run(&[]).is_err());
        assert!(run(&[request.into(), request.into()]).is_err());
        let error = run(&["/tmp/request.json".into()]).unwrap_err();
        assert!(!error.to_string().contains("private Nix /build"), "{error}");
        // Unit tests never run with /build itself as their working directory.
        let error = run(&[request.into()]).unwrap_err();
        assert!(error.to_string().contains("private Nix /build"), "{error}");
    }
}
