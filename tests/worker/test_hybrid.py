#!/usr/bin/env python3
"""Qualify hybrid promotion against a real Linux system Nix daemon."""

import argparse
import base64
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
        jj = Path(shutil.which("jj")).resolve()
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
                "CARGO_PKG_CALLER_SECRET": "super-secret-token",
                "SSH_AUTH_SOCK": "/nonexistent-agent-socket",
                "NIX_ENFORCE_PURITY": "0",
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
            promotion_tool = root / "nix-tool"
            promotion_tool.mkdir()
            (promotion_tool / "nix").symlink_to(nix)
            realise_log = root / "realise.log"
            nix_store = promotion_tool / "nix-store"
            nix_store.write_text(
                f"#!{bash}\n"
                f"printf '%s\\n' \"$*\" >> '{realise_log}'\n"
                f'exec "{nix.with_name("nix-store")}" "$@"\n'
            )
            nix_store.chmod(0o700)
            seed = uuid.uuid4().hex[:10]
            template = root / "template"
            template.mkdir()
            (template / "Cargo.toml").write_text(
                '[workspace]\nresolver = "3"\nmembers = ["probe", "upstream", "mid", "app"]\n'
            )
            for package in ("probe", "upstream", "mid", "app"):
                directory = template / package
                (directory / "src").mkdir(parents=True)
                manifest = f'[package]\nname = "{package}_{seed}"\nversion = "0.1.0"\nedition = "2024"\n'
                if package == "probe":
                    manifest += "[lib]\nproc-macro = true\n"
                else:
                    dependency = {
                        "app": "mid",
                        "mid": "upstream",
                        "upstream": "probe",
                    }[package]
                    manifest += f'[dependencies]\n{dependency}_{seed} = {{ path = "../{dependency}" }}\n'
                (directory / "Cargo.toml").write_text(manifest)
            (template / "probe/src/lib.rs").write_text(
                """extern crate proc_macro;
#[proc_macro]
pub fn optional(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
    std::path::Path::new("optional.txt").exists().to_string().parse().unwrap()
}
"""
            )
            upstream = f"""pub fn number() -> u32 {{ 42 }}
pub const OPTIONAL: bool = probe_{seed}::optional!();
"""
            lightweight_upstream = upstream
            if self.benchmark:
                upstream += "".join(
                    f"pub fn piece_{i}(x: u64) -> u64 {{ "
                    f"x.wrapping_mul({i + 31}).rotate_left({i % 31}).wrapping_add({i}) "
                    f"}}\n"
                    for i in range(12_000)
                )
            (template / "upstream/src/lib.rs").write_text(upstream)
            (template / "mid/src/lib.rs").write_text(
                f"pub fn number() -> u32 {{ upstream_{seed}::number() }}\npub use upstream_{seed}::OPTIONAL;\n"
            )
            (template / "assets").mkdir()
            (template / "assets/data.txt").write_text(seed)
            (template / "app/build.rs").write_text(
                f"""fn main() {{
    assert!(std::env::var_os("GITHUB_TOKEN").is_none());
    assert!(std::env::var_os("CARGO_PKG_CALLER_SECRET").is_none());
    assert!(std::env::var_os("SSH_AUTH_SOCK").is_some());
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::create_dir_all(out.join("target")).unwrap();
    std::fs::write(out.join("target/generated.rs"), "fn generated() -> u32 {{ Some(42).unwrap() }}").unwrap();
    println!("cargo:rustc-env=HYBRID_TAG={seed}");
}}
"""
            )
            downstream = f"""include!(concat!(env!("OUT_DIR"), "/target/generated.rs"));
const ASSET: &str = include_str!("../../assets/data.txt");
fn main() {{
    assert_eq!(mid_{seed}::number(), generated());
    assert!(!mid_{seed}::OPTIONAL);
    assert_eq!(ASSET, env!("HYBRID_TAG"));
    assert_eq!(ASSET, include_str!("../../assets/more data.txt"));
}}
#[cfg(test)]
mod generated_file;
"""
            (template / "app/src/main.rs").write_text(downstream)
            (template / "app/src/generated_file.rs").write_text(
                "#[test]\nfn generated_file_is_local() {\n"
                '    assert!(std::path::Path::new(env!("OUT_DIR")).join("target/generated.rs").is_file());\n'
                "}\n"
            )
            (template / ".gitignore").write_text(
                "/ignored-file\n/.env\n/result\n/target\n/tests/artifacts\n/.cargo/config\n/optional.txt\n"
            )
            (template / ".cargo").mkdir()
            (template / ".cargo/config.toml").write_text("[build]\n")
            (template / "assets/more data.txt").write_text(seed)
            (template / "optional.txt").touch()
            (template / ".env").write_text("never-publish-this-file")
            (template / "ignored-file").write_text("never-publish-this-file")
            (template / "tests/artifacts").mkdir(parents=True)
            (template / "tests/artifacts/blob.bin").write_bytes(
                b"never-publish-this-file"
            )
            (template / "result").symlink_to("nonexistent")
            subprocess.run(
                [cargo, "generate-lockfile", "--offline"],
                cwd=template,
                env=environment,
                check=True,
            )
            subprocess.run([git, "init", "-q", template], check=True)
            subprocess.run([git, "-C", template, "add", "."], check=True)
            socket_path = "/nix/var/nix/daemon-socket/socket"

            def prepare(name, *, existing=None):
                workspace = existing or root / name
                if existing is None:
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
                            "nix": str(promotion_tool / "nix"),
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
                    timeout=180,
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
                'previous=""\n'
                'for argument in "$@"; do\n'
                f'  if [[ "$previous" == --crate-name && "$argument" == app_{seed} '
                '&& -n "$CARGO_DYNDRV_TEST_MUTATE" ]]; then\n'
                '    printf "\\n// changed during the Cargo invocation\\n" >> "$CARGO_DYNDRV_TEST_MUTATE"\n'
                "  fi\n"
                '  previous="$argument"\n'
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
                f'if [[ -z "$RUSTC_WRAPPER" ]]; then shift; exec "{cargo}" "$@"; fi\n'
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

            def build(
                label, fixture, *args, width=80, canonical=False, env=environment
            ):
                trace.write_text("")
                result = run(
                    label,
                    launch(
                        fixture, launch_cargo, str(width), *args, canonical=canonical
                    ),
                    env=env,
                )
                if "--message-format=json" in args:
                    messages = [json.loads(line) for line in result.stdout.splitlines()]
                    self.assertTrue(
                        any(m["reason"] == "compiler-artifact" for m in messages)
                    )
                return timings[label], [
                    call
                    for call in trace.read_text().splitlines()
                    if not call.startswith("tracked view setup ns: ")
                ]

            first = prepare("producer")
            build_json = ("build", "--message-format=json")
            elapsed, calls = build("native miss", first, *build_json, width=137)
            self.assertIn("native", calls)
            if not self.benchmark:
                self.assertLess(elapsed, 3)
            self.assertEqual(calls.count("native"), 5, calls)
            self.assertEqual(len(list((state / "spool").glob("*.json"))), 5)
            queued = {}
            for path in (state / "spool").glob("*.json"):
                record = json.loads(path.read_bytes())
                arguments = [
                    base64.b64decode(value)
                    for value in record["invocation"]["arguments"]
                ]
                if (
                    arguments[arguments.index(b"--crate-name") + 1]
                    == f"app_{seed}".encode()
                ):
                    queued = {path: record}
            self.assertEqual(len(queued), 1)
            run("native proc-macro parity", [first[1] / "target/debug" / f"app_{seed}"])
            run("promote complete DAG", [self.driver, "promote"])
            self.assertEqual(len(realise_log.read_text().splitlines()), 1)
            self.assertFalse(list((state / "spool").iterdir()))

            runtime_roots = state / "promotion-roots"
            derivations = list(runtime_roots.glob("*/*.drv"))
            self.assertEqual(len(derivations), 5)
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
                self.assertNotIn(b"SSH_AUTH_SOCK", serialized_env)
                self.assertNotIn(b"CARGO_PKG_CALLER_SECRET", serialized_env)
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
                self.assertTrue(
                    workspace_input.joinpath(".cargo/config.toml").is_file()
                )
                self.assertFalse(
                    workspace_input.joinpath("tests/artifacts/blob.bin").exists()
                )
                self.assertFalse(workspace_input.joinpath("secret.txt").exists())
                self.assertFalse(workspace_input.joinpath(".env").exists())
                self.assertFalse(workspace_input.joinpath("ignored-file").exists())
                self.assertFalse(workspace_input.joinpath("result").is_symlink())

            # Every dependency owner exists in Nix already, but none can
            # stand in for a producer from a different session.
            [(queued_path, record)] = queued.items()
            owner = next(iter(record["dependency_drvs"]))
            run(
                "verify older producer output",
                [nix, "path-info", f"/nix/store/{owner}"],
            )
            record["provisional_producers"].append(
                {"session": str(state / "session-unconfirmed"), "owner": owner}
            )
            queued_path.write_text(json.dumps(record))
            run("discard consumer of unconfirmed producer", [self.driver, "promote"])
            self.assertFalse(queued_path.with_suffix(".pending").exists())
            self.assertEqual(len(realise_log.read_text().splitlines()), 1)

            consumer = prepare("consumer with spaces")
            old = time.time() - 3600
            for root_link in runtime_roots.glob("*/*"):
                os.utime(root_link, (old, old), follow_symlinks=False)
            self.assertFalse((state / "valid-outputs").exists())
            _, calls = build("fresh store hits", consumer, *build_json)
            self.assertGreaterEqual(calls.count("wrapper"), 2)
            self.assertNotIn("native", calls)
            self.assertTrue(
                all(link.lstat().st_mtime > old for link in runtime_roots.glob("*/*"))
            )
            run(
                "promoted proc-macro parity",
                [consumer[1] / "target/debug" / f"app_{seed}"],
            )
            _, calls = build("warm store hits", consumer, *build_json)
            self.assertEqual(calls, [])
            main = prepare("colocated")
            jj_fixture = [jj, "--config", "snapshot.max-new-file-size=4194304"]
            subprocess.run(
                [*jj_fixture, "git", "init", "--colocate"], cwd=main[0], check=True
            )
            subprocess.run(
                [*jj_fixture, "describe", "-m", "tracked"], cwd=main[0], check=True
            )
            feature = root / "jj-feature"
            subprocess.run(
                [*jj_fixture, "workspace", "add", "--revision", "@", feature],
                cwd=main[0],
                check=True,
            )
            ignored = feature / "tests/artifacts/blob.bin"
            ignored.parent.mkdir(parents=True)
            ignored.write_bytes(b"ignored-jj-artifact")
            non_colocated = prepare("non-colocated", existing=feature)
            self.assertTrue((feature / ".jj").is_dir())
            self.assertFalse((feature / ".git").exists())
            self.assertTrue((feature / ".cargo/config.toml").is_file())
            self.assertEqual((feature / "upstream/src/lib.rs").read_text(), upstream)
            for label, fixture in [
                ("colocated hits", main),
                ("non-colocated hits", non_colocated),
            ]:
                _, calls = build(label, fixture, *build_json)
                self.assertNotIn("native", calls)
            (feature / "secret.txt").write_text("untracked-jj-secret")
            run("clean JJ target", [self.driver, "hybrid-clean", non_colocated[3]])
            _, calls = build(
                "untracked JJ files stay local", non_colocated, *build_json
            )
            self.assertEqual(calls.count("native"), 5, calls)
            self.assertFalse(list((state / "spool").iterdir()))

            nested_repo = root / "nested-git"
            nested = nested_repo / "workspace"
            shutil.copytree(
                template, nested, symlinks=True, ignore=shutil.ignore_patterns(".git")
            )
            subprocess.run([git, "init", "-q", nested_repo], check=True)
            subprocess.run([git, "add", "workspace"], cwd=nested_repo, check=True)
            nested_fixture = prepare("nested-git", existing=nested)
            _, calls = build("nested Git workspace hits", nested_fixture, *build_json)
            self.assertNotIn("native", calls)

            separate = prepare("explicit-target")
            physical_target = separate[0] / "target"
            target_layout = json.loads(separate[3].read_text())
            target_layout["physical_target"] = str(physical_target)
            separate[3].write_text(json.dumps(target_layout))
            _, calls = build("explicit target store hits", separate, *build_json)
            self.assertNotIn("native", calls)
            self.assertTrue((physical_target / "debug" / f"app_{seed}").is_file())
            self.assertFalse((separate[1] / "target/debug").exists())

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

            run("promote edited DAG", [self.driver, "promote"])

            # Keep the timed DAG and the Cargo baseline at benchmark scale.
            # The remaining regressions use the same graph with small sources.
            benchmark_upstream = upstream
            upstream = lightweight_upstream
            (template / "upstream/src/lib.rs").write_text(upstream)

            mutation = prepare("mutation")
            source = mutation[0] / "app/src/main.rs"
            source.write_text(downstream + "\n// distinct source before build\n")
            _, calls = build(
                "tracked edit during one build",
                mutation,
                *build_json,
                env=environment | {"CARGO_DYNDRV_TEST_MUTATE": str(source)},
            )
            self.assertIn("changed during the Cargo invocation", source.read_text())
            workspace_inputs = {
                json.loads(record.read_text())["invocation"]["trees"][
                    str(logical / "ws")
                ]
                for record in (state / "spool").glob("*.json")
            }
            self.assertEqual(len(workspace_inputs), 2, workspace_inputs)
            run("discard changed-source DAG", [self.driver, "promote"])
            self.assertFalse(list((state / "spool").iterdir()))

            stale = prepare("stale")
            stale_source = stale[0] / "upstream/src/lib.rs"
            stale_source.write_text(upstream.replace("{ 42 }", "{ 40 + 2 }"))
            _, calls = build(
                "stale source miss", stale, "check", "-p", f"upstream_{seed}"
            )
            self.assertIn("native", calls)
            stale_source.write_text(upstream.replace("{ 42 }", "{ 50 - 8 }"))
            run("skip changed source", [self.driver, "promote"])
            self.assertFalse(list((state / "spool").iterdir()))
            _, calls = build(
                "promotable edit", stale, "check", "-p", f"upstream_{seed}"
            )
            self.assertIn("native", calls)
            run("promote same-size edit", [self.driver, "promote"])
            stale_source.write_text(upstream.replace("{ 42 }", "{ 60 - 9 }"))
            _, calls = build(
                "rapid same-size edit miss", stale, "check", "-p", f"upstream_{seed}"
            )
            self.assertIn("native", calls)
            run("promote rapid edit", [self.driver, "promote"])

            # A true miss must leave a listening socket untouched.
            no_ipc = prepare("no-ipc")
            (no_ipc[0] / "upstream/src/lib.rs").write_text(
                upstream.replace("{ 42 }", "{ 6 * 7 }")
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
            self.assertEqual(len(list((state / "spool").glob("*.pending"))), 2)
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

            untracked = prepare("untracked")
            (untracked[0] / "secret.txt").write_text(seed)
            (untracked[0] / "upstream/src/lib.rs").write_text(
                upstream
                + 'pub const TRACKING: &str = include_str!("../../secret.txt");\n'
            )
            unit = ("check", "-p", f"upstream_{seed}")
            _, calls = build("untracked dependency stays local", untracked, *unit)
            self.assertIn("native", calls)
            self.assertFalse(list((state / "spool").iterdir()))

            mask = prepare("large-mask")
            ignored = mask[0] / ".local"
            ignored.mkdir()
            with (mask[0] / ".gitignore").open("a") as file:
                file.write("/.local/\n")
            for index in range(50_000):
                (ignored / str(index)).touch()
            inspection = (
                "set -eu; view=$CARGO_DYNDRV_HYBRID_TRACKED_VIEW; "
                'test -f "$view/Cargo.toml"; test ! -e "$view/.local"; '
                'for path in "$view"/.*; do test "${path##*/}" != .local; done'
            )
            settings = json.loads(mask[2].read_bytes())
            settings["logical_workspace"] = str(mask[0])
            mask[2].write_text(json.dumps(settings))
            trace.write_text("")
            run(
                "launch with 50000 ignored files",
                [
                    self.driver,
                    "hybrid-cargo",
                    "--config",
                    mask[2],
                    "--",
                    bash,
                    "-c",
                    inspection,
                ],
                cwd=mask[0],
                env=environment | {"CARGO_TARGET_DIR": str(mask[1] / "target")},
            )
            [measurement] = trace.read_text().splitlines()
            prefix = "tracked view setup ns: "
            self.assertTrue(measurement.startswith(prefix), measurement)
            timings["mask 50000 ignored files"] = (
                int(measurement.removeprefix(prefix)) / 1e9
            )
            self.assertLess(timings["mask 50000 ignored files"], 0.05)
            self.assertEqual(len(list(ignored.iterdir())), 50_000)

            for label, name in [("VCS", "broken-index"), ("overlay", "bad,overlay")]:
                broken = prepare(name)
                if label == "VCS":
                    (broken[0] / ".git/index").write_bytes(b"invalid Git index")
                _, calls = build(f"{label} failure falls back", broken, *unit)
                self.assertTrue(
                    any("workspace view unavailable" in call for call in calls)
                )
                self.assertEqual(calls.count("native"), 2, calls)
                self.assertFalse(list((state / "spool").iterdir()))

            symlinks = prepare("tracked-symlink")
            (symlinks[0] / "tracked-link").symlink_to("assets/data.txt")
            run("index symlink", [git, "add", "tracked-link"], cwd=symlinks[0])
            (symlinks[0] / "upstream/src/lib.rs").write_text(
                upstream
                + 'pub const LINK: &str = include_str!("../../tracked-link");\n'
            )
            _, calls = build("tracked symlink stays local", symlinks, *unit)
            self.assertEqual(calls.count("native"), 2, calls)
            self.assertFalse(list((state / "spool").iterdir()))

            leak = prepare("out-dir-escape")
            leak_source = downstream.replace(
                "fn main() {",
                """pub const LEAK: &str = env!("OUT_DIR");
fn main() {
    assert!(std::path::Path::new(LEAK).is_dir());""",
            )
            (leak[0] / "app/src/main.rs").write_text(leak_source)
            _, calls = build("OUT_DIR escape native", leak, "run", "-q")
            self.assertIn("native", calls)
            run("skip OUT_DIR escape", [self.driver, "promote"])
            self.assertFalse(list((state / "spool").iterdir()))
            leak_retry = prepare("out-dir-escape-retry")
            (leak_retry[0] / "app/src/main.rs").write_text(leak_source)
            _, calls = build("OUT_DIR escape stays native", leak_retry, "run", "-q")
            self.assertEqual(calls.count("native"), 1, calls)
            self.assertFalse(list((state / "spool").iterdir()))

            library = prepare("out-dir-library-escape")
            lib = library[0] / "app/src/lib.rs"
            lib.write_text('pub const LEAK: &str = env!("OUT_DIR");\n')
            subprocess.run([git, "add", "app/src/lib.rs"], cwd=library[0], check=True)
            (library[0] / "app/src/main.rs").write_text(
                downstream.replace(
                    "fn main() {",
                    f"""fn main() {{
    assert!(std::path::Path::new(app_{seed}::LEAK).is_dir());""",
                )
            )
            _, calls = build("library OUT_DIR escape native", library, "run", "-q")
            self.assertIn("native", calls)
            run("discard dependents of escaping library", [self.driver, "promote"])
            self.assertFalse(list((state / "spool").iterdir()))

            length = prepare("out-dir-length")
            script = length[0] / "app/build.rs"
            script.write_text(
                script.read_text().replace(
                    "    let out =",
                    '    println!("cargo:rustc-env=NATIVE_LENGTH={}", std::env::var_os("OUT_DIR").unwrap().len());\n'
                    "    let out =",
                )
            )
            (length[0] / "app/src/main.rs").write_text(
                downstream.replace(
                    "fn main() {",
                    'const N: usize = env!("OUT_DIR").len();\n'
                    'fn main() { assert_eq!(N, env!("NATIVE_LENGTH").parse::<usize>().unwrap());',
                )
            )
            length_input = length[0] / "app/src/main.rs"
            _, calls = build("OUT_DIR length stays native", length, "run", "-q")
            self.assertIn("native", calls)
            run("promote dependencies of OUT_DIR length", [self.driver, "promote"])
            length_hit = prepare("out-dir-length-fresh")
            shutil.copyfile(length_input, length_hit[0] / "app/src/main.rs")
            shutil.copyfile(script, length_hit[0] / "app/build.rs")
            _, calls = build(
                "fresh OUT_DIR length stays native", length_hit, "run", "-q"
            )
            self.assertEqual(calls.count("native"), 1, calls)
            self.assertFalse(list((state / "spool").iterdir()))

            generated = prepare("generated-upstream")
            (generated[0] / "upstream/build.rs").write_text(
                'fn main() { let out = std::env::var_os("OUT_DIR").unwrap(); '
                'std::fs::write(std::path::Path::new(&out).join("generated.rs"), '
                '"pub fn number() -> u32 { 42 }").unwrap(); }\n'
            )
            (generated[0] / "upstream/src/lib.rs").write_text(
                upstream.replace(
                    "pub fn number() -> u32 { 42 }",
                    'include!(concat!(env!("OUT_DIR"), "/generated.rs"));',
                )
            )
            run(
                "index upstream build script",
                [git, "add", "upstream/build.rs"],
                cwd=generated[0],
            )
            _, calls = build("generated upstream native DAG", generated, *build_json)
            self.assertEqual(calls.count("native"), 6, calls)
            self.assertEqual(len(list((state / "spool").glob("*.json"))), 6)
            run("promote generated upstream DAG", [self.driver, "promote"])
            generated_hit = prepare("generated-upstream-fresh")
            for path in ("upstream/build.rs", "upstream/src/lib.rs"):
                shutil.copyfile(generated[0] / path, generated_hit[0] / path)
            run(
                "index fresh upstream build script",
                [git, "add", "upstream/build.rs"],
                cwd=generated_hit[0],
            )
            _, calls = build(
                "generated upstream fresh hits", generated_hit, *build_json
            )
            self.assertNotIn("native", calls)

            tracked_config = prepare("tracked-config-env")
            (tracked_config[0] / ".cargo/config.toml").write_text(
                '[env]\nSECRET_CFG = "not-for-the-store"\n'
            )
            _, calls = build(
                "tracked Cargo config secret stays local", tracked_config, *unit
            )
            self.assertEqual(calls, ["Cargo configuration requires native compilation"])
            self.assertFalse(list((state / "spool").iterdir()))

            env_config = prepare("ignored-config-env")
            run(
                "untrack active Cargo config",
                [git, "rm", "--cached", ".cargo/config.toml"],
                cwd=env_config[0],
            )
            with (env_config[0] / ".gitignore").open("a") as ignore:
                ignore.write("/.cargo/config.toml\n")
            (env_config[0] / ".cargo/config.toml").write_text(
                '[env]\nFEATURE_FROM_CONFIG = "1"\n'
            )
            probe = env_config[0] / "probe/src/lib.rs"
            probe.write_text(
                probe.read_text().replace(
                    'std::path::Path::new("optional.txt").exists()',
                    'std::env::var_os("FEATURE_FROM_CONFIG").is_some()',
                )
            )
            (env_config[0] / "app/src/main.rs").write_text(
                downstream.replace(f"!mid_{seed}::OPTIONAL", f"mid_{seed}::OPTIONAL")
            )
            _, calls = build(
                "ignored Cargo config reaches proc macro", env_config, "run", "-q"
            )
            self.assertEqual(calls, ["Cargo configuration requires native compilation"])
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
            sync_source = sync[0] / "upstream/src/lib.rs"
            sync_source.write_text(lightweight_upstream.replace("{ 42 }", "{ 41 + 1 }"))
            _, calls = build("canonical producer", sync, *build_json, canonical=True)
            self.assertNotIn("native", calls)
            sync_consumer = prepare("synchronous-consumer")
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
            for record in (state / "spool").glob("*.json"):
                arguments = json.loads(record.read_text())["invocation"]["arguments"]
                self.assertNotIn(
                    b"--test", [base64.b64decode(value) for value in arguments]
                )
            run("promote eligible test dependencies", [self.driver, "promote"])

            # Seed one compiler unit so the elapsed time measures a single
            # stalled handshake plus a lightweight compiler fallback.
            stall_seed = prepare("stall-seed")
            shutil.copyfile(sync_source, stall_seed[0] / "upstream/src/lib.rs")
            stall_unit = ("build", "-p", f"probe_{seed}")
            _, calls = build(
                "seed stalled daemon test", stall_seed, *stall_unit, canonical=True
            )
            self.assertNotIn("native", calls)
            stalled = prepare("stalled")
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
                        "stalled daemon hit fallback", stalled, *stall_unit
                    )
                    self.assertIn("native", calls)
                    self.assertTrue(connected.is_set())
                    self.assertLess(elapsed, 3)
                finally:
                    stop.set()
                    thread.join(1)

            with tempfile.TemporaryDirectory(prefix="dyndrv-layoutless-") as temp:
                fixture = Path(temp)
                workspace = fixture / "workspace"
                workspace.mkdir()
                (workspace / "src").mkdir()
                (workspace / "Cargo.toml").write_text(
                    f'[package]\nname = "layoutless_{seed}"\nversion = "0.1.0"\nedition = "2024"\n'
                )
                (workspace / "build.rs").write_text(
                    """fn main() {
    println!("cargo::rustc-env=PROVENANCE=from-script");
}
"""
                )
                (workspace / "src/main.rs").write_text(
                    'fn main() { assert_eq!(env!("PROVENANCE"), "from-script"); }\n'
                )
                config = fixture / "config.json"
                settings = json.loads(first[2].read_text()) | {
                    "workspace": str(workspace),
                    "logical_workspace": str(workspace),
                    "allow_untracked_workspace": True,
                }
                config.write_text(json.dumps(settings))

                def resolve_owned_build_dir(ws, env, owned_root):
                    meta = json.loads(
                        subprocess.check_output(
                            [
                                cargo,
                                "metadata",
                                "--format-version=1",
                                "--no-deps",
                                "--offline",
                            ],
                            env=env,
                            cwd=ws,
                        )
                    )
                    candidate = Path(meta["build_directory"])
                    if candidate.is_relative_to(owned_root):
                        return env, candidate
                    if not candidate.exists():
                        probe = owned_root / ".build-dir-ownership-probe"
                        (probe / "src").mkdir(parents=True, exist_ok=True)
                        (probe / "Cargo.toml").write_text(
                            '[package]\nname = "probe"\nversion = "0.1.0"\nedition = "2021"\n[workspace]\n'
                        )
                        (probe / "src/lib.rs").write_text("")
                        probe_meta = json.loads(
                            subprocess.check_output(
                                [
                                    cargo,
                                    "metadata",
                                    "--format-version=1",
                                    "--no-deps",
                                    "--offline",
                                ],
                                env=env,
                                cwd=probe,
                            )
                        )
                        probe_dir = Path(probe_meta["build_directory"])
                        shutil.rmtree(probe)
                        if (
                            probe_dir != candidate
                            and not candidate.is_relative_to(probe_dir)
                            and not probe_dir.is_relative_to(candidate)
                        ):
                            self.addCleanup(shutil.rmtree, candidate, True)
                            return env, candidate
                    isolated_env = env | {
                        "CARGO_BUILD_BUILD_DIR": str(
                            owned_root / "isolated-build/{workspace-path-hash}"
                        )
                    }
                    isolated_meta = json.loads(
                        subprocess.check_output(
                            [
                                cargo,
                                "metadata",
                                "--format-version=1",
                                "--no-deps",
                                "--offline",
                            ],
                            env=isolated_env,
                            cwd=ws,
                        )
                    )
                    return isolated_env, Path(isolated_meta["build_directory"])

                layoutless_env = environment | {
                    "CARGO_TARGET_DIR": str(fixture / "target")
                }
                layoutless_env, physical_build = resolve_owned_build_dir(
                    workspace, layoutless_env, fixture
                )
                run(
                    "layoutless lockfile",
                    [cargo, "generate-lockfile", "--offline"],
                    env=layoutless_env,
                    cwd=workspace,
                )
                if "CARGO_BUILD_BUILD_DIR" in environment:
                    self.assertTrue(
                        physical_build.is_relative_to(fixture)
                        or physical_build.is_relative_to(
                            Path(environment["CARGO_BUILD_BUILD_DIR"]).parent
                        )
                    )
                command = [
                    self.driver,
                    "hybrid-cargo",
                    "--config",
                    config,
                    "--",
                    cargo,
                    "run",
                    "-q",
                ]
                trace.write_text("")
                run(
                    "layoutless native build.rs",
                    command,
                    env=layoutless_env,
                    cwd=workspace,
                )
                self.assertEqual(trace.read_text().splitlines().count("native"), 2)
                run("promote layoutless DAG", [self.driver, "promote"])
                shutil.rmtree(physical_build)
                shutil.rmtree(fixture / "target", ignore_errors=True)
                trace.write_text("")
                run(
                    "layoutless build.rs hits",
                    command,
                    env=layoutless_env,
                    cwd=workspace,
                )
                self.assertNotIn("native", trace.read_text().splitlines())

            workspace = Path(
                cleanup.enter_context(
                    tempfile.TemporaryDirectory(prefix="dyndrv-in-workspace-target-")
                )
            )
            shutil.copytree(template, workspace, symlinks=True, dirs_exist_ok=True)
            in_target = prepare("in-workspace-target", existing=workspace)
            (workspace / "optional.txt").unlink()
            (workspace / "upstream/src/lib.rs").write_text(
                upstream
                + 'pub const LOCAL: &str = include_str!("../../ignored-file");\n'
            )
            subprocess.run(
                [
                    git,
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.org",
                    "commit",
                    "-qam",
                    "fixture",
                ],
                cwd=workspace,
                check=True,
            )
            self.assertEqual(
                subprocess.check_output([git, "status", "--porcelain"], cwd=workspace),
                b"",
            )
            settings = json.loads(in_target[2].read_bytes())
            settings["logical_workspace"] = str(workspace)
            in_target[2].write_text(json.dumps(settings))
            local_env = environment | {"CARGO_TARGET_DIR": str(workspace / "target")}
            # Keep this temporary workspace's externs and final outputs in the
            # same directory without changing the host's build-dir template.
            local_cargo = [cargo, "--config", 'build.build-dir="target"']
            command = [
                self.driver,
                "hybrid-cargo",
                "--config",
                in_target[2],
                "--",
                *local_cargo,
                "run",
                "-q",
            ]
            run("layoutless in-workspace target", command, cwd=workspace, env=local_env)
            executable = workspace / "target/debug" / f"app_{seed}"
            self.assertTrue(executable.is_file())
            self.assertTrue(
                list((workspace / "target/debug/deps").glob("libmid_*.rlib"))
            )
            app = workspace / "app/src/main.rs"
            app.write_text(
                app.read_text().replace(
                    "fn main() {", 'fn main() { println!("rebuilt");'
                )
            )
            trace.write_text("")
            rebuilt = run(
                "layoutless in-workspace incremental rebuild",
                command,
                cwd=workspace,
                env=local_env,
            )
            self.assertEqual(rebuilt.stdout.strip(), "rebuilt")
            self.assertEqual(trace.read_text().splitlines().count("native"), 1)
            self.assertTrue(executable.is_file())
            self.assertFalse(list((state / "spool").iterdir()))

            baseline = prepare("cargo")
            (baseline[0] / "upstream/src/lib.rs").write_text(benchmark_upstream)
            baseline_env = environment | {
                "CARGO_TARGET_DIR": str(baseline[1] / "target")
            }
            (baseline[0] / "optional.txt").unlink()
            baseline_env.pop("GITHUB_TOKEN")
            baseline_env.pop("CARGO_PKG_CALLER_SECRET")
            result = subprocess.check_output(
                [cargo, "metadata", "--format-version=1", "--no-deps", "--offline"],
                cwd=baseline[0],
                env=baseline_env,
            )
            build_dir = Path(json.loads(result)["build_directory"])
            if template_path := environment.get("CARGO_BUILD_BUILD_DIR"):
                self.assertIn(Path(template_path).parent, build_dir.parents)
            if not build_dir.is_relative_to(root):
                if not build_dir.exists():
                    probe = root / ".baseline-ownership-probe"
                    (probe / "src").mkdir(parents=True, exist_ok=True)
                    (probe / "Cargo.toml").write_text(
                        '[package]\nname = "probe"\nversion = "0.1.0"\nedition = "2021"\n[workspace]\n'
                    )
                    (probe / "src/lib.rs").write_text("")
                    probe_dir = Path(
                        json.loads(
                            subprocess.check_output(
                                [
                                    cargo,
                                    "metadata",
                                    "--format-version=1",
                                    "--no-deps",
                                    "--offline",
                                ],
                                cwd=probe,
                                env=baseline_env,
                            )
                        )["build_directory"]
                    )
                    shutil.rmtree(probe)
                    if (
                        probe_dir != build_dir
                        and not build_dir.is_relative_to(probe_dir)
                        and not probe_dir.is_relative_to(build_dir)
                    ):
                        self.addCleanup(shutil.rmtree, build_dir, True)
                    else:
                        baseline_env["CARGO_BUILD_BUILD_DIR"] = str(
                            root / "baseline-build/{workspace-path-hash}"
                        )
                else:
                    baseline_env["CARGO_BUILD_BUILD_DIR"] = str(
                        root / "baseline-build/{workspace-path-hash}"
                    )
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
                "source-signatures",
                "failed-promotions",
                "spool",
                "confirmed-producers",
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
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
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
