#!/usr/bin/env python3
"""Qualify hybrid promotion against a real Linux system Nix daemon."""

import argparse
import hashlib
import json
import os
import shutil
import socket
import subprocess
import tempfile
import threading
import time
import unittest
import uuid
from contextlib import ExitStack
from pathlib import Path
from statistics import median


class HybridQualification(unittest.TestCase):
    driver = None
    benchmark = False

    def test_promote_fresh_target_warm_noop_and_incremental_edit(self):
        if self.driver is None:
            self.skipTest(
                "pass a Nix-built driver with --driver to qualify hybrid mode"
            )
        original_env = os.environ.copy()
        # The fixture uses an isolated Cargo workspace, but keeps the host's
        # Cargo build-dir template and toolchain.
        cargo = Path(shutil.which("cargo")).resolve()
        rustc = Path(shutil.which("rustc")).resolve()
        cc = Path(shutil.which("cc"))
        git = Path(shutil.which("git")).resolve()
        bash = Path(shutil.which("bash")).resolve()
        nix = Path(shutil.which("nix")).resolve()
        with (
            tempfile.TemporaryDirectory(dir=Path.cwd(), prefix=".hybrid-test-") as temp,
            tempfile.TemporaryDirectory(prefix="dyndrv logical ") as logical_directory,
            ExitStack() as cleanup,
        ):
            root = Path(temp)
            state = root / "state"
            trace = root / "trace"
            logical = Path(logical_directory)
            environment = {
                "CARGO_DYNDRV_STATE": str(state),
                "CARGO_DYNDRV_HYBRID_TRACE": str(trace),
                "CARGO_INCREMENTAL": "1",
                "GITHUB_TOKEN": "super-secret-token",
                "LANG": "C",
                "RUSTC": str(rustc),
                "RUSTFLAGS": f"-C linker={cc}",
                "PATH": os.pathsep.join(
                    dict.fromkeys(
                        str(Path(shutil.which(tool)).parent)
                        for tool in (
                            "cargo",
                            "rustc",
                            "cc",
                            "nix",
                            "bash",
                            "env",
                            "as",
                            "ld",
                        )
                    )
                ),
                "HOME": original_env["HOME"],
            }
            if "CARGO_BUILD_BUILD_DIR" in original_env:
                environment["CARGO_BUILD_BUILD_DIR"] = original_env[
                    "CARGO_BUILD_BUILD_DIR"
                ]
            for name in original_env:
                if name.startswith("NIX_") and name not in {
                    "NIX_BUILD_TOP",
                    "NIX_REMOTE",
                    "NIX_LOG_FD",
                    "NIX_PROFILES",
                }:
                    environment[name] = original_env[name]
            environment["PATH"] = os.pathsep.join(
                path
                for path in dict.fromkeys(
                    [
                        str(git.parent),
                        str(bash.parent),
                        *environment["PATH"].split(os.pathsep),
                    ]
                )
                if path.startswith("/nix/store/")
            )
            seed = uuid.uuid4().hex[:10]
            template = root / "template"
            template.mkdir()
            (template / "Cargo.toml").write_text(
                '[workspace]\nresolver = "3"\nmembers = ["upstream", "app"]\n'
            )
            for package in ("upstream", "app"):
                directory = template / package
                (directory / "src").mkdir(parents=True)
                manifest = f'[package]\nname = "{package}_{seed}"\nversion = "0.1.0"\nedition = "2024"\n'
                if package == "app":
                    manifest += f'[dependencies]\nupstream_{seed} = {{ path = "../upstream" }}\n'
                (directory / "Cargo.toml").write_text(manifest)
            upstream = "pub fn number() -> u32 { 42 }\n"
            if self.benchmark:
                upstream += "".join(
                    f"pub fn piece_{i}(x: u64) -> u64 {{ "
                    f"x.wrapping_mul({i + 31}).rotate_left({i % 31}).wrapping_add({i}) "
                    f"}}\n"
                    for i in range(12_000)
                )
            (template / "upstream/src/lib.rs").write_text(upstream)
            (template / "assets").mkdir()
            (template / "assets/data.txt").write_text(seed)
            (template / "app/build.rs").write_text(
                f"""fn main() {{
    assert!(std::env::var_os("GITHUB_TOKEN").is_none());
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::create_dir_all(out.join("target")).unwrap();
    std::fs::write(out.join("target/generated.rs"), "const GENERATED: u32 = 42;").unwrap();
    println!("cargo:rustc-env=HYBRID_TAG={seed}");
}}
"""
            )
            downstream = f"""include!(concat!(env!("OUT_DIR"), "/target/generated.rs"));
const ASSET: &str = include_str!("../../assets/data.txt");
fn main() {{
    assert_eq!(upstream_{seed}::number(), GENERATED);
    assert_eq!(ASSET, env!("HYBRID_TAG"));
    assert_eq!(ASSET, include_str!("../../assets/more data.txt"));
}}
#[cfg(test)]
#[test]
fn generated_file_is_local() {{
    assert!(std::path::Path::new(env!("OUT_DIR")).join("target/generated.rs").is_file());
}}
"""
            (template / "app/src/main.rs").write_text(downstream)
            (template / ".gitignore").write_text("/ignored-file\n")
            subprocess.run([git, "init", "-q", template], check=True)
            subprocess.run([git, "-C", template, "add", "."], check=True)
            (template / "assets/more data.txt").write_text(seed)
            (template / ".env").write_text("never-publish-this-file")
            (template / "ignored-file").write_text("never-publish-this-file")
            (template / "result").symlink_to("nonexistent")
            socket_path = "/nix/var/nix/daemon-socket/socket"

            def prepare(name):
                workspace = root / name
                shutil.copytree(template, workspace, symlinks=True)
                stage = root / f"{name}-stage"
                for subdir in ("ws", "target"):
                    (stage / subdir).mkdir(parents=True)
                (stage / "vendor.toml").touch()
                config = root / f"{name}.json"
                config.write_text(
                    json.dumps(
                        {
                            "socket": socket_path,
                            "real_store": "/",
                            "nix": str(nix),
                            "workspace": str(workspace),
                            "logical_workspace": str(logical / "ws"),
                            "inputs": [],
                        }
                    )
                )
                layout = root / f"{name}-layout.json"
                layout.write_text(
                    json.dumps(
                        {
                            "physical_workspace": str(workspace),
                            "stage": str(stage),
                            "logical": str(logical),
                            "vendor_config": str(logical / "vendor.toml"),
                            "cargo": str(cargo),
                        }
                    )
                )
                fixture = (workspace, stage, config, layout)
                if "CARGO_BUILD_BUILD_DIR" in environment:
                    cleanup.callback(clean_intermediates, fixture)
                return fixture

            def intermediates(fixture):
                workspace, stage, _, _ = fixture
                build = Path(
                    json.loads((stage / "build-directory.json").read_text())[
                        "build_directory"
                    ]
                )
                if build == logical / "target":
                    return stage / "target"
                return build.parent / (
                    "hybrid-" + hashlib.sha256(os.fsencode(workspace)).hexdigest()
                )

            def clean_intermediates(fixture):
                if (fixture[1] / "build-directory.json").is_file():
                    physical = intermediates(fixture)
                    shutil.rmtree(physical, ignore_errors=True)
                    physical.with_name(physical.name + ".dyndrv.lock").unlink(
                        missing_ok=True
                    )

            timings = {}

            def run(label, argv, *, env=environment, cwd=None, expected=0):
                started = time.monotonic()
                result = subprocess.run(
                    argv,
                    env=env,
                    cwd=cwd,
                    text=True,
                    capture_output=True,
                    timeout=60,
                    check=False,
                )
                elapsed = time.monotonic() - started
                timings[label] = elapsed
                self.assertEqual(result.returncode, expected, result.stderr)
                return result

            # Add presentation flags after Cargo computes the crate and
            # artifact identities, just as for a change in terminal width.
            adapter = root / "rustc-presentation"
            adapter.write_text(
                f"#!{bash}\n"
                'for argument in "$@"; do\n'
                '  if [[ "$argument" == --out-dir ]]; then\n'
                '    exec "$CARGO_DYNDRV_TEST_WRAPPER" "$@" '
                '--diagnostic-width "$CARGO_DYNDRV_TEST_WIDTH"\n'
                "  fi\n"
                "done\n"
                'exec "$CARGO_DYNDRV_TEST_WRAPPER" "$@"\n'
            )
            adapter.chmod(0o700)
            launch_cargo = root / "launch-cargo"
            launch_cargo.write_text(
                f"#!{bash}\n"
                'export CARGO_DYNDRV_TEST_WRAPPER="$RUSTC_WRAPPER"\n'
                'export CARGO_DYNDRV_TEST_WIDTH="$1"\n'
                f'export RUSTC_WRAPPER="{adapter}"\n'
                f'shift\nexec "{cargo}" "$@"\n'
            )
            launch_cargo.chmod(0o700)

            def launch(fixture, *command, canonical=False):
                _, _, config, layout = fixture
                mode = ["nix-cargo", "--canonical"] if canonical else ["hybrid-cargo"]
                return [
                    self.driver,
                    *mode,
                    "--config",
                    config,
                    "--layout",
                    layout,
                    "--",
                    *command,
                ]

            def build(label, fixture, *args, width=80, canonical=False):
                trace.write_text("")
                result = run(
                    label,
                    launch(
                        fixture, launch_cargo, str(width), *args, canonical=canonical
                    ),
                )
                if "--message-format=json" in args:
                    messages = [json.loads(line) for line in result.stdout.splitlines()]
                    self.assertTrue(
                        any(m["reason"] == "compiler-artifact" for m in messages)
                    )
                return timings[label], trace.read_text().splitlines()

            first = prepare("producer")
            build_json = ("build", "--message-format=json")
            elapsed, calls = build("native miss", first, *build_json, width=137)
            self.assertIn("native", calls)
            if not self.benchmark:
                self.assertLess(elapsed, 3)
            run("promote upstream", [self.driver, "promote"])
            self.assertFalse(list((state / "spool").glob("*.json")))

            cascade = prepare("cascade")
            _, calls = build("mixed store + local", cascade, *build_json)
            self.assertEqual(calls.count("native"), 1, calls)
            run("promote downstream", [self.driver, "promote"])

            runtime_roots = state / "promotion-roots"
            derivations = list(runtime_roots.glob("*/*.drv"))
            self.assertEqual(len(derivations), 3)
            for drv in derivations:
                derivation_json = json.loads(
                    subprocess.check_output([nix, "derivation", "show", drv.resolve()])
                )
                contents = next(
                    iter(derivation_json.get("derivations", derivation_json).values())
                )
                output = contents["outputs"]["out"]
                self.assertTrue(
                    (Path("/nix/store") / output["path"] / "status.json").is_file(),
                    output,
                )
                self.assertNotIn("hashAlgo", output)
                request_file = Path(contents["args"][1])
                self.assertNotIn(b"super-secret-token", drv.resolve().read_bytes())
                request = json.loads(request_file.read_bytes())
                serialized_env = {bytes(k): bytes(v) for k, v in request["environment"]}
                self.assertNotIn(b"GITHUB_TOKEN", serialized_env)
                self.assertNotIn(
                    b"super-secret-token", b"\n".join(serialized_env.values())
                )
                self.assertFalse(
                    any(
                        b"--diagnostic-width" in bytes(arg)
                        for arg in request["arguments"]
                    )
                )
                workspace_input = Path(request["trees"][str(logical / "ws")])
                self.assertEqual(
                    workspace_input.joinpath("assets/data.txt").read_text(), seed
                )
                self.assertFalse(workspace_input.joinpath(".env").exists())
                self.assertFalse(workspace_input.joinpath("ignored-file").exists())
                self.assertFalse(workspace_input.joinpath("result").is_symlink())

            consumer = prepare("consumer with spaces")
            # Force the consumer through the daemon rather than the producer's
            # positive lookup cache.
            shutil.rmtree(state / "valid-outputs")
            _, calls = build("fresh store hits", consumer, *build_json)
            self.assertGreaterEqual(calls.count("wrapper"), 2)
            self.assertNotIn("native", calls)
            _, calls = build("warm store hits", consumer, *build_json)
            self.assertEqual(calls, [])
            dep_info = [
                path.read_text() for path in intermediates(consumer).rglob("*.d")
            ]
            self.assertTrue(any("more\\ data.txt" in contents for contents in dep_info))
            self.assertTrue(
                any(
                    "# env-dep:OUT_DIR=" in contents and "generated-out" not in contents
                    for contents in dep_info
                )
            )
            (consumer[0] / "app/src/main.rs").write_text(downstream + f"\n// {seed}\n")
            _, calls = build("downstream edit", consumer, "run", "-q")
            self.assertEqual(calls.count("native"), 1, calls)

            stale = prepare("stale")
            stale_source = stale[0] / "upstream/src/lib.rs"
            stale_source.write_text("pub fn number() -> u32 { 40 + 2 }\n")
            _, calls = build(
                "stale source miss", stale, "check", "-p", f"upstream_{seed}"
            )
            self.assertIn("native", calls)
            stale_source.write_text("pub fn number() -> u32 { 50 - 8 }\n")
            run("skip changed source", [self.driver, "promote"])
            self.assertFalse(list((state / "spool").iterdir()))
            _, calls = build(
                "promotable edit", stale, "check", "-p", f"upstream_{seed}"
            )
            self.assertIn("native", calls)
            run("promote same-size edit", [self.driver, "promote"])
            stale_source.write_text("pub fn number() -> u32 { 60 - 9 }\n")
            _, calls = build(
                "rapid same-size edit miss", stale, "check", "-p", f"upstream_{seed}"
            )
            self.assertIn("native", calls)
            run("promote rapid edit", [self.driver, "promote"])

            # A true miss must leave a listening socket untouched.
            no_ipc = prepare("no-ipc")
            (no_ipc[0] / "upstream/src/lib.rs").write_text(
                "pub fn number() -> u32 { 6 * 7 }\n"
            )
            server_path = root / "miss.sock"
            with socket.socket(socket.AF_UNIX) as server:
                server.bind(str(server_path))
                server.listen()
                server.setblocking(False)
                config = json.loads(no_ipc[2].read_text())
                config["socket"] = str(server_path)
                no_ipc[2].write_text(json.dumps(config))
                _, calls = build(
                    "zero IPC miss", no_ipc, "check", "-p", f"upstream_{seed}"
                )
                self.assertIn("native", calls)
                with self.assertRaises(BlockingIOError):
                    server.accept()
            # The pending record retries a transient transport failure once.
            run("first transient failure", [self.driver, "promote"], expected=1)
            self.assertEqual(len(list((state / "spool").glob("*.pending"))), 1)
            run("second transient failure", [self.driver, "promote"], expected=1)
            self.assertFalse(list((state / "spool").iterdir()))
            run("exhausted promotion", [self.driver, "promote"])
            retry = prepare("no-ipc-retry")
            shutil.copyfile(
                no_ipc[0] / "upstream/src/lib.rs", retry[0] / "upstream/src/lib.rs"
            )
            retry_config = json.loads(retry[2].read_text())
            retry_config["socket"] = str(server_path)
            retry[2].write_text(json.dumps(retry_config))
            _, calls = build(
                "exhausted native fallback", retry, "check", "-p", f"upstream_{seed}"
            )
            self.assertIn("native", calls)
            self.assertFalse(list((state / "spool").iterdir()))

            local_only = prepare("local-only")
            local_source = (
                upstream + 'pub const LOCAL_ONLY: &str = include_str!("../../.env");\n'
            )
            (local_only[0] / "upstream/src/lib.rs").write_text(local_source)
            unit = ("check", "-p", f"upstream_{seed}")
            _, calls = build("deterministic failure native", local_only, *unit)
            self.assertIn("native", calls)
            failed = run(
                "deterministic failure promotion", [self.driver, "promote"], expected=1
            )
            self.assertIn("compiler failed in the promotion sandbox", failed.stderr)
            self.assertFalse(list((state / "spool").iterdir()))
            local_retry = prepare("local-only-retry")
            (local_retry[0] / "upstream/src/lib.rs").write_text(local_source)
            _, calls = build("deterministic failure fallback", local_retry, *unit)
            self.assertIn("native", calls)
            self.assertFalse(list((state / "spool").iterdir()))

            env_source = (
                upstream + 'pub const LOCALE: Option<&str> = option_env!("LANG");\n'
            )
            env_producer = prepare("env-producer")
            (env_producer[0] / "upstream/src/lib.rs").write_text(env_source)
            _, calls = build("omitted environment producer", env_producer, *unit)
            self.assertIn("native", calls)
            run("promote omitted environment unit", [self.driver, "promote"])
            env_consumer = prepare("env-consumer")
            (env_consumer[0] / "upstream/src/lib.rs").write_text(env_source)
            _, calls = build("omitted environment fallback", env_consumer, *unit)
            self.assertIn("native", calls)
            self.assertFalse(list((state / "spool").iterdir()))

            sync = prepare("synchronous")
            shutil.rmtree(sync[0] / ".git")
            (sync[0] / "ignored-file").unlink()
            sync_source = sync[0] / "upstream/src/lib.rs"
            sync_source.write_text("pub fn number() -> u32 { 41 + 1 }\n")
            _, calls = build("canonical producer", sync, *build_json, canonical=True)
            self.assertNotIn("native", calls)
            sync_consumer = prepare("synchronous-consumer")
            shutil.rmtree(sync_consumer[0] / ".git")
            (sync_consumer[0] / "ignored-file").unlink()
            shutil.copyfile(sync_source, sync_consumer[0] / "upstream/src/lib.rs")
            _, calls = build("canonical producer hits", sync_consumer, *build_json)
            self.assertNotIn("native", calls)
            _, calls = build(
                "test harness uses its local OUT_DIR",
                sync_consumer,
                "test",
                "-p",
                f"app_{seed}",
            )
            self.assertIn("native", calls)
            self.assertFalse(list((state / "spool").iterdir()))

            # A fresh consumer of an existing output must try the daemon.
            # Keep the fallback workload small in benchmark mode too.
            stalled = prepare("stalled")
            shutil.rmtree(stalled[0] / ".git")
            (stalled[0] / "ignored-file").unlink()
            shutil.copyfile(sync_source, stalled[0] / "upstream/src/lib.rs")
            server_path = root / "stalled.sock"
            with socket.socket(socket.AF_UNIX) as server:
                server.bind(str(server_path))
                server.listen(16)
                server.settimeout(0.25)
                config = json.loads(stalled[2].read_text())
                config["socket"] = str(server_path)
                stalled[2].write_text(json.dumps(config))
                stop = threading.Event()
                connected = threading.Event()

                def stall():
                    connections = []
                    try:
                        while not stop.is_set():
                            try:
                                connection, _ = server.accept()
                            except TimeoutError:
                                continue
                            connections.append(connection)
                            connected.set()
                    finally:
                        for connection in connections:
                            connection.close()

                thread = threading.Thread(target=stall, daemon=True)
                thread.start()
                try:
                    elapsed, calls = build(
                        "stalled daemon hit fallback", stalled, *build_json
                    )
                    self.assertIn("native", calls)
                    self.assertTrue(connected.is_set())
                    self.assertLess(elapsed, 3)
                finally:
                    stop.set()
                    thread.join(1)

            baseline = prepare("cargo")
            baseline_env = environment | {
                "CARGO_TARGET_DIR": str(baseline[1] / "target")
            }
            baseline_env.pop("GITHUB_TOKEN")
            if template_path := environment.get("CARGO_BUILD_BUILD_DIR"):
                result = subprocess.check_output(
                    [cargo, "metadata", "--format-version=1", "--no-deps", "--offline"],
                    cwd=baseline[0],
                    env=baseline_env,
                )
                build_dir = Path(json.loads(result)["build_directory"])
                self.assertIn(Path(template_path).parent, build_dir.parents)
                self.addCleanup(shutil.rmtree, build_dir, True)
            run("cargo cold", [cargo, "build"], env=baseline_env, cwd=baseline[0])
            for _ in range(5):
                run("cargo warm", [cargo, "build"], env=baseline_env, cwd=baseline[0])
                timings.setdefault("cargo warm samples", []).append(
                    timings["cargo warm"]
                )
                build("hybrid warm", consumer, *build_json)
                timings.setdefault("hybrid warm samples", []).append(
                    timings["hybrid warm"]
                )
            for label in ("cargo warm", "hybrid warm"):
                timings[label] = median(timings.pop(label + " samples"))
            (baseline[0] / "app/src/main.rs").write_text(downstream + f"\n// {seed}\n")
            run("cargo edit", [cargo, "run", "-q"], env=baseline_env, cwd=baseline[0])

            # A cleaner using another state still waits on the same physical
            # intermediates. Cargo's process holds the shared lock until exit.
            ready = root / "shared-lock-ready"
            clean_env = environment | {"CARGO_DYNDRV_STATE": str(root / "clean-state")}
            with subprocess.Popen(
                launch(consumer, bash, "-c", ': > "$1"; read -r line', "bash", ready),
                env=environment,
                stdin=subprocess.PIPE,
            ) as active:
                try:
                    deadline = time.monotonic() + 5
                    while (
                        not ready.exists()
                        and active.poll() is None
                        and time.monotonic() < deadline
                    ):
                        time.sleep(0.01)
                    self.assertTrue(ready.exists())
                    with subprocess.Popen(
                        [self.driver, "hybrid-clean", consumer[3]], env=clean_env
                    ) as cleaner:
                        try:
                            with self.assertRaises(subprocess.TimeoutExpired):
                                cleaner.wait(timeout=0.2)
                            self.assertTrue(intermediates(consumer).exists())
                        finally:
                            active.communicate(input=b"done\n", timeout=5)
                            self.assertEqual(cleaner.wait(timeout=5), 0)
                    self.assertFalse(intermediates(consumer).exists())
                finally:
                    if active.poll() is None:
                        active.kill()

            # Prune owned links and records even when no pending promotion is run.
            old_stamp = time.time() - 8 * 24 * 60 * 60
            stale_records = [derivations[0]]
            for category in (
                "valid-outputs",
                "source-signatures",
                "failed-promotions",
                "spool",
            ):
                record = state / category / "stale.pending"
                record.write_text("stale")
                stale_records.append(record)
            for path in stale_records:
                os.utime(path, (old_stamp, old_stamp), follow_symlinks=False)
            run("prune aged state", [self.driver, "hybrid-prune"])
            self.assertTrue(all(not os.path.lexists(path) for path in stale_records))
            print(json.dumps(timings, sort_keys=True))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--driver", required=True, type=Path)
    parser.add_argument(
        "--benchmark",
        action="store_true",
        help="compile a synthetic upstream crate with 12,000 functions",
    )
    args = parser.parse_args()
    HybridQualification.driver = args.driver.resolve()
    HybridQualification.benchmark = args.benchmark
    unittest.main(argv=[__file__])
