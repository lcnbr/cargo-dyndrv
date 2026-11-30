#!/usr/bin/env python3
"""Qualify hybrid promotion against a real Linux system Nix daemon."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import socket
from statistics import median
import subprocess
import tempfile
import threading
import time
import unittest
import uuid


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
        cargo = Path(shutil.which("cargo"))
        rustc = Path(shutil.which("rustc"))
        cc = Path(shutil.which("cc"))
        nix = Path(shutil.which("nix")).resolve()
        with tempfile.TemporaryDirectory(
            dir=Path.cwd(), prefix=".hybrid-test-"
        ) as temp:
            root = Path(temp)
            state = root / "state"
            trace = root / "trace"
            logical = Path("/build/cargo-dyndrv")
            environment = {
                "CARGO_DYNDRV_STATE": str(state),
                "CARGO_DYNDRV_HYBRID_TRACE": str(trace),
                "CARGO_INCREMENTAL": "1",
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
                for path in environment["PATH"].split(os.pathsep)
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
            downstream = f"fn main() {{ assert_eq!(upstream_{seed}::number(), 42); }}\n"
            (template / "app/src/main.rs").write_text(downstream)
            socket_path = "/nix/var/nix/daemon-socket/socket"

            def prepare(name):
                workspace = root / name
                if template_path := environment.get("CARGO_BUILD_BUILD_DIR"):
                    cache = Path(template_path).parent
                    digest = hashlib.sha256(os.fsencode(workspace)).hexdigest()

                    def clean_intermediates():
                        for directory in cache.glob("*/hybrid-" + digest):
                            shutil.rmtree(directory, ignore_errors=True)

                    self.addCleanup(clean_intermediates)
                shutil.copytree(template, workspace)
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
                return workspace, stage, config, layout

            timings = {}

            def run(label, argv, *, env=environment, cwd=None):
                started = time.monotonic()
                result = subprocess.run(
                    argv, env=env, cwd=cwd, text=True, capture_output=True, timeout=60
                )
                elapsed = time.monotonic() - started
                timings[label] = elapsed
                self.assertEqual(result.returncode, 0, result.stderr)
                return elapsed

            def build(label, fixture, *args):
                _, _, config, layout = fixture
                trace.write_text("")
                elapsed = run(
                    label,
                    [
                        self.driver,
                        "hybrid-cargo",
                        "--config",
                        config,
                        "--layout",
                        layout,
                        "--",
                        cargo,
                        *args,
                    ],
                )
                return elapsed, trace.read_text().splitlines()

            first = prepare("producer")
            elapsed, calls = build("native miss", first, "build")
            self.assertIn("native", calls)
            if not self.benchmark:
                self.assertLess(elapsed, 3)
            run("promote upstream", [self.driver, "promote"])
            self.assertFalse(list((state / "spool").glob("*.json")))

            cascade = prepare("cascade")
            _, calls = build("mixed store + local", cascade, "build")
            self.assertEqual(calls.count("native"), 1, calls)
            run("promote downstream", [self.driver, "promote"])

            consumer = prepare("consumer")
            # Force the consumer through the daemon rather than the producer's
            # positive lookup cache.
            shutil.rmtree(state / "realisations")
            _, calls = build("fresh store hits", consumer, "build")
            self.assertGreaterEqual(calls.count("wrapper"), 2)
            self.assertNotIn("native", calls)
            _, calls = build("warm store hits", consumer, "build")
            self.assertEqual(calls, [])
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

            stalled = prepare("stalled")
            (stalled[0] / "upstream/src/lib.rs").write_text(
                "pub fn number() -> u32 { 6 * 7 }\n"
            )
            # Accepted connections deliberately never complete a handshake.
            server_path = root / "stalled.sock"
            with socket.socket(socket.AF_UNIX) as server:
                server.bind(str(server_path))
                server.listen()
                config = json.loads(stalled[2].read_text())
                config["socket"] = str(server_path)
                stalled[2].write_text(json.dumps(config))
                stop = threading.Event()

                def stall():
                    connection, _ = server.accept()
                    with connection:
                        stop.wait(5)

                thread = threading.Thread(target=stall, daemon=True)
                thread.start()
                try:
                    elapsed, calls = build("stalled daemon miss", stalled, "build")
                    self.assertIn("native", calls)
                    self.assertLess(elapsed, 3)
                finally:
                    stop.set()

            sync = prepare("synchronous")
            sync_source = sync[0] / "upstream/src/lib.rs"
            sync_source.write_text("pub fn number() -> u32 { 41 + 1 }\n")
            build_script = f"""fn main() {{
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("tag"), {json.dumps(seed)}).unwrap();
    println!("cargo:rustc-env=HYBRID_TAG={seed}");
}}
"""
            (sync[0] / "app/build.rs").write_text(build_script)
            (sync[0] / "app/src/main.rs").write_text(
                downstream + f'const _: &str = env!("HYBRID_TAG");\n'
            )
            run(
                "canonical producer",
                [
                    self.driver,
                    "nix-cargo",
                    "--canonical",
                    "--config",
                    sync[2],
                    "--layout",
                    sync[3],
                    "--",
                    cargo,
                    "build",
                ],
            )
            sync_consumer = prepare("synchronous-consumer")
            shutil.copyfile(sync_source, sync_consumer[0] / "upstream/src/lib.rs")
            shutil.copyfile(sync[0] / "app/build.rs", sync_consumer[0] / "app/build.rs")
            shutil.copyfile(
                sync[0] / "app/src/main.rs", sync_consumer[0] / "app/src/main.rs"
            )
            _, calls = build("canonical producer hits", sync_consumer, "build")
            self.assertNotIn("native", calls)

            baseline = prepare("cargo")
            baseline_env = environment | {
                "CARGO_TARGET_DIR": str(baseline[1] / "target")
            }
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
                build("hybrid warm", consumer, "build")
                timings.setdefault("hybrid warm samples", []).append(
                    timings["hybrid warm"]
                )
            for label in ("cargo warm", "hybrid warm"):
                timings[label] = median(timings.pop(label + " samples"))
            (baseline[0] / "app/src/main.rs").write_text(downstream + f"\n// {seed}\n")
            run("cargo edit", [cargo, "run", "-q"], env=baseline_env, cwd=baseline[0])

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
