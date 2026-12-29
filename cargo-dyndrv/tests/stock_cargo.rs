//! Process-boundary controls for the unmodified-Cargo driver. Real Cargo coverage
//! is measured separately; these isolate argv, IO, descriptors and failure status.
use libc::SIGTERM;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs as unix_fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let root = env::temp_dir().join(format!(
            "dyndrv-stock-process-{}-{}",
            process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        let result = Self(root);
        result.script(
            "cargo",
            "case \"$1\" in\nrustc) shift; exec \"$RUSTC_WRAPPER\" \"$@\";;\nrustdoc) shift; exec \"$RUSTDOC\" \"$@\";;\n*) exit 97;;\nesac\n",
        );
        result
    }
    fn script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }
    fn capture(&self, name: &str, rustdoc: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cargo-dyndrv"));
        command
            .env_clear()
            .env(
                "PATH",
                env::var_os("PATH").expect("test process must supply a tool PATH"),
            )
            .args(["capture-cargo", "--directory"])
            .arg(self.0.join(name))
            .arg("--cargo")
            .arg(self.0.join("cargo"))
            .arg("--rustdoc")
            .arg(rustdoc)
            .arg("--")
            .current_dir(&self.0);
        command
    }
    fn record(&self, name: &str) -> serde_json::Value {
        let entries = fs::read_dir(self.0.join(name).join("invocations"))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(entries.len(), 1);
        serde_json::from_slice(&fs::read(entries[0].path()).unwrap()).unwrap()
    }

    fn nix_config(&self) -> (UnixListener, serde_json::Value) {
        fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700)).unwrap();
        let socket = self.0.join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let source = self.0.join("source");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("lib.rs"), "pub fn source() {}\n").unwrap();
        // These fixtures never execute the Nix CLI. Reuse a declared immutable
        // executable so their no-preparation checks also work in the Nix sandbox.
        let nix = PathBuf::from(env!("BUILD_WRAP")).canonicalize().unwrap();
        let config = serde_json::json!({
            "nix": nix, "socket": socket, "real_store": self.0.join("store"),
            "source": source, "target": self.0.join("target"),
            "inputs": [nix], "environment_names": [], "omitted_environment_names": [],
        });
        (listener, config)
    }

    fn nix_cargo(&self, name: &str, config: &serde_json::Value, rustdoc: &Path) -> Command {
        let path = self.0.join(format!("{name}-config.json"));
        fs::write(&path, serde_json::to_vec(config).unwrap()).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_cargo-dyndrv"));
        command
            .env_clear()
            .env("PATH", env::var_os("PATH").unwrap())
            .args(["nix-cargo", "--directory"])
            .arg(self.0.join(name))
            .arg("--cargo")
            .arg(self.0.join("cargo"))
            .arg("--rustdoc")
            .arg(rustdoc)
            .arg("--nix-config")
            .arg(path)
            .arg("--")
            .current_dir(&self.0);
        command
    }

    fn assert_unprepared(&self, name: &str, listener: &UnixListener) {
        assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        let root = self.0.join(name);
        for filename in [
            "prepare.lock",
            "prepare-started.json",
            "prepare.json",
            "compiler-inputs.json",
        ] {
            assert!(!root.join(filename).exists(), "unexpected {filename}");
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn compiler_preserves_native_arguments_streams_and_private_inheritance() {
    let fixture = Fixture::new();
    let compiler = fixture.script(
        "compiler",
        "printf '%s\\000' \"$@\"; printf '%s' \"$PRIVATE_TEST_VALUE\"; cat; printf diagnostic >&2\n",
    );
    let argument = OsString::from_vec(b"space newline\nnonutf8\xff".to_vec());
    let input = fixture.0.join("stdin");
    fs::write(&input, b"input-stream").unwrap();
    let mut direct = Command::new(&compiler);
    direct
        .env_clear()
        .env(
            "PATH",
            env::var_os("PATH").expect("test process must supply a tool PATH"),
        )
        .env("PRIVATE_TEST_VALUE", "private-value-never-recorded")
        .arg(&argument)
        .stdin(fs::File::open(&input).unwrap());
    let expected = direct.output().unwrap();
    let actual = fixture
        .capture("capture", &compiler)
        .args(["rustc"])
        .arg(&compiler)
        .arg(&argument)
        .env("PRIVATE_TEST_VALUE", "private-value-never-recorded")
        .stdin(fs::File::open(&input).unwrap())
        .output()
        .unwrap();
    assert!(actual.status.success());
    assert_eq!(actual.stdout, expected.stdout);
    assert_eq!(actual.stderr, expected.stderr);
    let record = fixture.record("capture");
    assert_eq!(
        record["arguments"],
        serde_json::json!([argument.into_vec()])
    );
    assert!(
        !serde_json::to_string(&record)
            .unwrap()
            .contains("private-value-never-recorded")
    );
}

#[test]
fn rustdoc_dispatch_does_not_insert_a_compiler_argument() {
    let fixture = Fixture::new();
    let rustdoc = fixture.script("rustdoc", "printf '%s\\000' \"$@\"\n");
    let actual = fixture
        .capture("doc", &rustdoc)
        .args(["rustdoc", "--test", "a source.rs"])
        .output()
        .unwrap();
    assert!(actual.status.success());
    assert_eq!(actual.stdout, b"--test\0a source.rs\0");
    assert_eq!(fixture.record("doc")["role"], "rustdoc");
}

#[test]
fn child_exit_codes_and_signals_are_preserved() {
    let fixture = Fixture::new();
    for (name, body, code, signal) in [
        ("exit23", "exit 23\n", Some(23), None),
        ("signal", "kill -TERM $$\n", None, Some(15)),
    ] {
        let compiler = fixture.script(name, body);
        let status = fixture
            .capture(&format!("capture-{name}"), &compiler)
            .arg("rustc")
            .arg(&compiler)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert_eq!(status.code(), code);
        assert_eq!(status.signal(), signal);
        fixture.record(&format!("capture-{name}"));
    }
}

#[test]
fn inherited_descriptor_and_jobserver_word_survive_exec() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("descriptor-input"), b"inherited-descriptor").unwrap();
    fixture.script(
        "cargo",
        "exec 3<descriptor-input\nexport CARGO_MAKEFLAGS='--jobserver-auth=3,4'\nshift\nexec \"$RUSTC_WRAPPER\" \"$@\"\n",
    );
    let compiler = fixture.script("compiler", "cat <&3; printf '%s' \"$CARGO_MAKEFLAGS\"\n");
    let actual = fixture
        .capture("descriptor", &compiler)
        .arg("rustc")
        .arg(&compiler)
        .output()
        .unwrap();
    assert!(actual.status.success());
    assert_eq!(actual.stdout, b"inherited-descriptor--jobserver-auth=3,4");
    assert_eq!(
        fixture.record("descriptor")["jobserver"],
        serde_json::json!(b"--jobserver-auth=3,4".to_vec())
    );
}

#[test]
fn conflicting_wrapper_and_existing_capture_are_rejected() {
    let fixture = Fixture::new();
    let compiler = fixture.script("compiler", "exit 0\n");
    let occupied = fixture.0.join("occupied");
    fs::create_dir(&occupied).unwrap();
    fs::write(occupied.join("sentinel"), b"unchanged").unwrap();
    for name in ["occupied", "conflict"] {
        let mut command = fixture.capture(name, &compiler);
        command.arg("rustc").arg(&compiler);
        if name == "conflict" {
            command.env("RUSTC_WRAPPER", "/existing/wrapper");
        }
        let result = command.output().unwrap();
        assert!(!result.status.success());
    }
    assert_eq!(fs::read(occupied.join("sentinel")).unwrap(), b"unchanged");
    assert!(!fixture.0.join("conflict").exists());
}

#[test]
fn valid_noop_queries_and_native_documentation_never_prepare_compiler_inputs() {
    let fixture = Fixture::new();
    let (listener, config) = fixture.nix_config();
    let compiler = fixture.script("rustc", "printf native\n");
    let rustdoc = fixture.script("rustdoc", "printf native-doc\n");
    fixture.script("cargo", "case \"$1\" in\nnoop) exit 0;;\nrustc) shift; exec \"$RUSTC_WRAPPER\" \"$@\";;\nrustdoc) shift; exec \"$RUSTDOC\" \"$@\";;\nesac\n");
    for (name, args) in [
        ("noop", vec!["noop"]),
        ("version", vec!["rustc", compiler.to_str().unwrap(), "-vV"]),
        (
            "print",
            vec![
                "rustc",
                compiler.to_str().unwrap(),
                "--print",
                "cfg",
                "--target",
                "fixture",
            ],
        ),
        ("doc", vec!["rustdoc", "lib.rs"]),
        ("doctest", vec!["rustdoc", "--test", "lib.rs"]),
    ] {
        let result = fixture
            .nix_cargo(name, &config, &rustdoc)
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        fixture.assert_unprepared(name, &listener);
        let completion: serde_json::Value = serde_json::from_slice(
            &fs::read(fixture.0.join(name).join("cargo-result.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            completion,
            serde_json::json!({"version":3, "status":0, "nix_invocations":0, "artifacts_complete":true})
        );
    }
}

#[test]
fn failed_native_doctests_finish_delivery_but_signals_remain_incomplete() {
    for (name, body, complete) in [
        ("failed", "exit 23\n", true),
        ("signalled", "kill -TERM $$\n", false),
    ] {
        let fixture = Fixture::new();
        let (listener, config) = fixture.nix_config();
        let rustdoc = fixture.script("rustdoc", body);
        let result = fixture
            .nix_cargo(name, &config, &rustdoc)
            .args(["rustdoc", "--test", "lib.rs"])
            .output()
            .unwrap();
        assert!(!result.status.success());
        fixture.assert_unprepared(name, &listener);
        let completion: serde_json::Value = serde_json::from_slice(
            &fs::read(fixture.0.join(name).join("cargo-result.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(completion["version"], 3);
        assert_eq!(completion["nix_invocations"], 0);
        assert_eq!(completion["artifacts_complete"], complete);
        assert_eq!(completion["status"], result.status.into_raw());
        if complete {
            assert_eq!(result.status.code(), Some(23));
        } else {
            assert_eq!(result.status.signal(), Some(SIGTERM));
        }
    }
}

#[test]
fn invalid_policy_and_rejected_targets_fail_before_cargo_without_preparation() {
    let fixture = Fixture::new();
    let (listener, config) = fixture.nix_config();
    let rustdoc = fixture.script("rustdoc", "exit 0\n");
    fixture.script("cargo", "touch cargo-started\nexit 0\n");
    let public_roots = fixture.0.join("public-roots");
    fs::create_dir(&public_roots).unwrap();
    fs::set_permissions(&public_roots, fs::Permissions::from_mode(0o755)).unwrap();
    let roots_link = fixture.0.join("roots-link");
    unix_fs::symlink(&fixture.0, &roots_link).unwrap();
    for (name, field, value) in [
        ("private-target", "private_target", serde_json::json!(true)),
        (
            "store-links",
            "artifact_delivery",
            serde_json::json!("system-store-rlib-links"),
        ),
        ("no-inputs", "inputs", serde_json::json!([])),
        (
            "missing-root-policy",
            "gc_roots",
            serde_json::json!(fixture.0.join("missing-roots")),
        ),
        (
            "public-root-policy",
            "gc_roots",
            serde_json::json!(public_roots),
        ),
        ("symlink-roots", "gc_roots", serde_json::json!(roots_link)),
        (
            "jobserver",
            "environment_names",
            serde_json::json!(["CARGO_MAKEFLAGS"]),
        ),
        (
            "overlap",
            "package_sources",
            serde_json::json!([config["source"]]),
        ),
        ("rejected", "source_overlay", serde_json::json!(false)),
    ] {
        let mut invalid = config.clone();
        invalid[field] = value;
        if name == "rejected" {
            fs::create_dir_all(fixture.0.join("target/.dyndrv-delivered")).unwrap();
            fs::write(
                fixture.0.join("target/.dyndrv-delivered/rejected"),
                b"rejected\n",
            )
            .unwrap();
        }
        let result = fixture
            .nix_cargo(name, &invalid, &rustdoc)
            .arg("noop")
            .output()
            .unwrap();
        assert!(!result.status.success(), "invalid {name} was accepted");
        assert!(!fixture.0.join("cargo-started").exists());
        fixture.assert_unprepared(name, &listener);
    }
}

#[test]
fn swallowed_lazy_initialization_failure_is_counted_and_rejects_the_target() {
    let fixture = Fixture::new();
    let (listener, config) = fixture.nix_config();
    let compiler = fixture.script("rustc", "exit 0\n");
    fixture.script("cargo", "session=${RUSTC_WRAPPER%/bin/*}\nprintf 1 >\"$session/prepare-started.json\"\n\"$RUSTC_WRAPPER\" \"$1\" source.rs\nexit 0\n");
    let result = fixture
        .nix_cargo("swallowed", &config, &compiler)
        .arg(&compiler)
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("incomplete Nix compiler invocation"));
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    let root = fixture.0.join("swallowed");
    let completion: serde_json::Value =
        serde_json::from_slice(&fs::read(root.join("cargo-result.json")).unwrap()).unwrap();
    assert_eq!(
        completion,
        serde_json::json!({"version":3, "status":256, "nix_invocations":1, "artifacts_complete":false})
    );
    assert!(!root.join("compiler-inputs.json").exists());
    assert!(
        fixture
            .0
            .join("target/.dyndrv-delivered/rejected")
            .is_file()
    );
    let rejected = fixture
        .nix_cargo("rejected-after-swallow", &config, &compiler)
        .arg("noop")
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    fixture.assert_unprepared("rejected-after-swallow", &listener);
}

#[test]
fn driver_keeps_the_sandbox_builder_command() {
    let request = "/nix/store/00000000000000000000000000000000-stock-cargo-invocation.json";
    let output = Command::new(env!("CARGO_BIN_EXE_cargo-dyndrv"))
        .args(["stock-compile", request])
        .current_dir("/")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("private Nix /build"));
}

#[test]
fn hybrid_cargo_rejects_a_broken_builder_before_starting_cargo() {
    let fixture = Fixture::new();
    let config = fixture.0.join("hybrid.json");
    fs::write(
        &config,
        serde_json::to_vec(&serde_json::json!({
            "socket": fixture.0.join("daemon.sock"), "real_store": "/",
            "nix": env!("BUILD_WRAP"), "workspace": fixture.0,
            "logical_workspace": fixture.0, "inputs": [],
        }))
        .unwrap(),
    )
    .unwrap();
    let program = fixture.script("program", "touch started\n");
    let started = fixture.0.join("started");
    let check = |builder: &str, accepted: bool| {
        let output = Command::new(env!("CARGO_BIN_EXE_cargo-dyndrv"))
            .env_clear()
            .env("PATH", env::var_os("PATH").unwrap())
            .env("CARGO_DYNDRV_STATE", fixture.0.join("state"))
            .env("CARGO_DYNDRV_BUILDER", builder)
            .args(["hybrid-cargo", "--config"])
            .arg(&config)
            .arg("--")
            .arg(&program)
            .current_dir(&fixture.0)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.success(), accepted, "{builder}: {stderr}");
        assert_eq!(started.exists(), accepted, "{builder}");
        assert_eq!(!stderr.contains("CARGO_DYNDRV_BUILDER"), accepted);
        if accepted {
            fs::remove_file(&started).unwrap();
        }
    };
    let broken = [
        "/nonexistent/cargo-dyndrv-builder",
        "cargo-dyndrv-builder",
        program.to_str().unwrap(),
    ];
    for builder in broken {
        check(builder, false);
    }
    check(env!("BUILD_WRAP"), true);
    // Configuration that forces native compilation does not excuse them.
    fs::create_dir(fixture.0.join(".cargo")).unwrap();
    fs::write(
        fixture.0.join(".cargo/config.toml"),
        "[env]\nFIXTURE = \"1\"\n",
    )
    .unwrap();
    for builder in broken {
        check(builder, false);
    }
    check(env!("BUILD_WRAP"), true);
}

#[cfg(target_os = "linux")]
#[test]
fn hybrid_compilers_use_the_pinned_builder_and_never_replace_a_lost_one() {
    let rustc = env::split_paths(&env::var_os("PATH").unwrap())
        .map(|directory| directory.join("rustc"))
        .find(|path| path.is_file())
        .unwrap()
        .canonicalize()
        .unwrap();
    let pin = "\"$CARGO_DYNDRV_HYBRID_SESSION/builder.json\"";
    let collected = "/nix/store/00000000000000000000000000000000-gone/bin/builder";
    for (tamper, accepted) in [
        (String::new(), true),
        (format!("rm {pin}\n"), false),
        (format!("echo '\"{collected}\"' > {pin}\n"), false),
    ] {
        let fixture = Fixture::new();
        let root = fixture.0.canonicalize().unwrap();
        let workspace = root.join("workspace");
        fs::create_dir_all(workspace.join("src")).unwrap();
        fs::write(workspace.join("Cargo.toml"), "[package]\n").unwrap();
        fs::write(workspace.join("src/lib.rs"), "pub fn fixture() {}\n").unwrap();
        let output = root.join("deps");
        fs::create_dir(&output).unwrap();
        let config = root.join("hybrid.json");
        fs::write(
            &config,
            serde_json::to_vec(&serde_json::json!({
                "socket": root.join("daemon.sock"), "real_store": "/",
                "nix": env!("BUILD_WRAP"), "workspace": workspace,
                "logical_workspace": workspace, "inputs": [],
                "allow_untracked_workspace": true,
            }))
            .unwrap(),
        )
        .unwrap();
        // The selected link disappears after the launcher has accepted it.
        let link = root.join("builder");
        unix_fs::symlink(env!("BUILD_WRAP"), &link).unwrap();
        let program = fixture.script(
            "program",
            &format!(
                "rm {}\n{tamper}export CARGO_MANIFEST_DIR=\"$PWD\"\n\
                 exec \"$RUSTC_WRAPPER\" {} --crate-name fixture src/lib.rs --crate-type lib \
                 --emit=dep-info,metadata,link -C extra-filename=-1 --out-dir {}\n",
                link.display(),
                rustc.display(),
                output.display(),
            ),
        );
        let state = root.join("state");
        let result = Command::new(env!("CARGO_BIN_EXE_cargo-dyndrv"))
            .env_clear()
            .env("PATH", env::var_os("PATH").unwrap())
            .env("CARGO_DYNDRV_STATE", &state)
            .env("CARGO_DYNDRV_BUILDER", &link)
            .args(["hybrid-cargo", "--config"])
            .arg(&config)
            .arg("--")
            .arg(&program)
            .current_dir(&workspace)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(!link.exists() && !link.is_symlink());
        assert_eq!(result.status.success(), accepted, "{tamper}: {stderr}");
        assert_eq!(stderr.contains("CARGO_DYNDRV_BUILDER"), !accepted);
        // A failed wrapper must not have run the native compiler.
        assert_eq!(output.join("libfixture-1.rlib").exists(), accepted);
        let records: Vec<_> = fs::read_dir(state.join("spool"))
            .into_iter()
            .flatten()
            .map(|entry| fs::read(entry.unwrap().path()).unwrap())
            .collect();
        assert_eq!(records.len(), usize::from(accepted), "{stderr}");
        for record in records {
            let record: serde_json::Value = serde_json::from_slice(&record).unwrap();
            assert_eq!(record["builder"], env!("BUILD_WRAP"));
        }
    }
}
