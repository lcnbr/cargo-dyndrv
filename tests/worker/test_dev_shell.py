#!/usr/bin/env python3
"""Adopt cargo-dyndrv in a new crate and drive its `cargo` from `nix develop`.

Runs on the host against the configured Nix store. Everything it writes stays in
a new directory, except Cargo's own intermediates when the host configures an
external build-dir; both are removed afterwards unless --keep is given.
"""

import argparse
import fcntl
import json
import os
import shutil
import subprocess
import sys
import time
import uuid
from pathlib import Path

REPOSITORY = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPOSITORY / "worker"))
import shim

FLAKE = """{{
  inputs.cargo-dyndrv.url = "{url}";
  outputs =
    {{ cargo-dyndrv, ... }}:
    let
      pkgs = cargo-dyndrv.inputs.nixpkgs.legacyPackages.{system};
    in
    {{
      devShells.{system}.default = cargo-dyndrv.lib.mkDevShell {{
        inherit pkgs;
        extraCompilerEnv.EXAMPLE_COMPILER = "1";
        # `nix develop` would add an rpath below the project to NIX_LDFLAGS, which
        # the linker wrapper splits at the spaces in our path.
        NIX_NO_SELF_RPATH = "1";
      }};
    }};
}}
"""
FILES = {
    ".gitignore": "/target\n",
    "Cargo.toml": """[workspace]
members = ["util"]
[package]
name = "app"
version = "0.1.0"
edition = "2021"
[dependencies]
itoa = "=1.0.15"
util = { path = "util" }
""",
    "build.rs": """fn main() {
    println!("cargo:rerun-if-env-changed=EXAMPLE_COMPILER");
    assert_eq!(std::env::var("EXAMPLE_COMPILER").as_deref(), Ok("1"));
}
""",
    "src/main.rs": """const _: () = assert!(matches!(env!("EXAMPLE_COMPILER").as_bytes(), b"1"));
fn main() {
    let cwd = std::env::current_dir().unwrap();
    println!("{} {}", itoa::Buffer::new().format(util::answer()), cwd.display());
}
""",
    "util/Cargo.toml": '[package]\nname = "util"\nversion = "0.1.0"\nedition = "2021"\n',
    "util/src/lib.rs": """pub fn answer() -> u32 {
    42
}
#[test]
fn works() {
    assert_eq!(answer(), 42);
}
""",
}


def require(condition, message):
    if not condition:
        raise AssertionError(message)


class Adoption:
    def __init__(self, root, url):
        self.root = root
        # Paths with spaces must work throughout.
        self.workspace = root / "work space"
        self.target = self.workspace / "target"
        self.state = root / "state"
        # A user's Cargo configuration may name a target shared by all projects,
        # which nothing here may touch. Cargo recognizes and would delete this one.
        self.shared_target = root / "shared target"
        self.shared_files = {
            "CACHEDIR.TAG": "Signature: 8a477f597d28d172789f06886806bc55\n",
            "precious": "keep\n",
        }
        self.shared_target.mkdir()
        for name, content in self.shared_files.items():
            (self.shared_target / name).write_text(content)
        cargo_home = root / "cargo home"
        cargo_home.mkdir()
        (cargo_home / "config.toml").write_text(
            f"[build]\ntarget-dir = {json.dumps(str(self.shared_target))}\n"
        )
        self.environment = os.environ | {
            "CARGO_DYNDRV_STATE": str(self.state),
            "CARGO_HOME": str(cargo_home),
            # Cleaning deletes the target, which must be our own.
            "CARGO_TARGET_DIR": str(self.target),
            # A throwaway checkout must not seed anyone's incremental state.
            "CARGO_INCREMENTAL": "0",
        }
        for name in (
            "CARGO_DYNDRV_MODE",
            "CARGO_DYNDRV_AUTO_PROMOTE",
            "CARGO_BUILD_TARGET_DIR",
        ):
            self.environment.pop(name, None)
        system = subprocess.check_output(
            ["nix", "eval", "--impure", "--raw", "--expr", "builtins.currentSystem"],
            text=True,
        )
        for name, content in {
            **FILES,
            "flake.nix": FLAKE.format(url=url, system=system),
            # The store may still hold the units an earlier run promoted.
            "util/src/lib.rs": FILES["util/src/lib.rs"]
            + f'pub const RUN: &str = "{uuid.uuid4()}";\n',
        }.items():
            path = self.workspace / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content)
        self.command("git", "init", "-q")
        self.command("git", "add", "-A")

    def command(self, *arguments, cwd=None, status=0, **environment):
        started = time.monotonic()
        result = subprocess.run(
            arguments,
            cwd=cwd or self.workspace,
            env={
                name: value
                for name, value in (self.environment | environment).items()
                if value is not None
            },
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            check=False,
        )
        seconds = time.monotonic() - started
        print(f"{seconds:7.2f}s  {' '.join(arguments)[:90]}", flush=True)
        require(
            result.returncode == status,
            f"{arguments}: status {result.returncode}\n{result.stdout}{result.stderr}",
        )
        return result

    def enter(self):
        """Evaluate the shell once and reuse its environment."""
        dump = self.root / "environment dump"
        self.command(
            *("nix", "develop", "--command"),
            *("bash", "-c", 'env -0 > "$1"', "_", str(dump)),
        )
        pinned = {
            name: self.environment[name] for name in ("CARGO_HOME", "CARGO_TARGET_DIR")
        }
        self.environment = dict(
            os.fsdecode(entry).split("=", 1)
            for entry in dump.read_bytes().split(b"\0")
            if entry
        )
        self.environment |= pinned  # Whatever the shell made of them.
        cargo = Path(shutil.which("cargo", path=self.environment["PATH"]))
        require(shim.is_shim(cargo), f"cargo is not the shim: {cargo}")
        require(self.environment["CARGO_DYNDRV_MODE"] == "hybrid", "wrong mode")
        bootstrap = Path(self.environment["CARGO_DYNDRV_BOOTSTRAP"])
        spec = json.loads((bootstrap / "environment.json").read_text())
        require("crane" not in spec["vendor_expression"], "unexpected vendor provider")
        for name in ("tools/bin/cargo-dyndrv-worker", "compiler-closure/store-paths"):
            require((bootstrap / name).is_file(), f"bootstrap lacks {name}")

    def delegated(self):
        real = self.environment["CARGO_DYNDRV_REAL_CARGO"]
        for arguments in (["--version"], ["metadata", "--no-deps"]):
            require(
                self.command("cargo", *arguments).stdout
                == self.command(real, *arguments).stdout,
                f"{arguments} differs from real Cargo",
            )
        require(not self.state.exists(), "delegated commands touched the worker state")

    def compiled(self):
        # The first command also has to create the missing lockfile.
        self.command("cargo", "build")
        require((self.workspace / "Cargo.lock").is_file(), "no lockfile")
        require(any((self.state / "hybrid").iterdir()), "the worker was not used")
        run = self.command("cargo", "-q", "run").stdout
        require(run == f"42 {self.workspace}\n", f"unexpected output: {run}")
        run = self.command(
            "cargo", "run", "-q", "-p", "app", cwd=self.workspace / "src"
        ).stdout
        require(run == f"42 {self.workspace / 'src'}\n", f"wrong directory: {run}")
        require(
            "1 passed"
            in self.command("cargo", "t", cwd=self.workspace / "util").stdout,
            "the member's test did not run",
        )
        self.command("cargo", "clippy", "--", "-D", "warnings")
        require(
            "1 passed" in self.command("cargo", "nextest", "run", "--workspace").stderr,
            "Nextest did not run",
        )
        for flag in ("-q", "-vv"):
            self.command("cargo", flag, "nextest", "run", "--workspace")
        self.command("cargo", "bench", "-p", "util")

    def offline(self):
        """External commands must also find the vendored dependencies."""
        home = self.root / "empty cargo home"
        home.mkdir()
        isolated = {
            "CARGO_HOME": str(home),
            "CARGO_TARGET_DIR": str(self.root / "offline target"),
        }
        for command in (["clippy"], ["nextest", "run"]):
            self.command("cargo", *command, "--workspace", **isolated)
            fetched = [
                name
                for name in ("index", "cache", "src")
                if (home / "registry" / name).exists()
            ]
            require(not fetched, f"{command} fetched its dependencies: {fetched}")
        self.command("cargo", "dyndrv-clean", **isolated)

    def configured_target(self):
        """--config beats CARGO_BUILD_TARGET_DIR, for building and for cleaning."""
        environment = {
            "CARGO_TARGET_DIR": None,
            "CARGO_BUILD_TARGET_DIR": str(self.shared_target),
        }
        split = shim.split_build_directory(
            shim.Command(["build"]), str(self.workspace), self.environment
        )
        other = self.root / "other target"
        flags = ["--config", f"build.target-dir={json.dumps(str(other))}"]
        self.command("cargo", *flags, "build", **environment)
        require((other / "debug/app").is_file() == split, "wrong target directory")
        self.command("cargo", *flags, "dyndrv-clean", **environment)
        require(not other.exists(), "the configured target was not cleaned")
        self.shared_target_untouched()

    def linked_target(self):
        """Neither building nor cleaning may follow a linked target."""
        target = self.target
        saved = self.root / "saved-target"
        outside = self.root / "outside"
        outside.mkdir()
        (outside / "precious").touch()
        if target.exists():
            target.rename(saved)
        target.symlink_to(outside)
        split = shim.split_build_directory(
            shim.Command(["build"]), str(self.workspace), self.environment
        )
        try:
            for command in ("dyndrv-clean", "build"):
                self.command("cargo", command, status=2 if split else 0)
                require(
                    [path.name for path in outside.iterdir()] == ["precious"],
                    f"{command} followed the linked target",
                )
        finally:
            target.unlink()
            if saved.exists():
                saved.rename(target)

    def promoter_idle(self):
        with (self.state / "auto-promote.lock").open("a") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                return False
        return True

    def queued(self):
        return len(list((self.state / "spool").iterdir()))

    def promoted(self):
        self.command("cargo", "dyndrv-promote")
        # Workspace crates are only promoted from clean, tracked sources.
        self.command("git", "add", "-A")
        self.command(
            "git",
            *("-c", "user.name=test", "-c", "user.email=test@example.invalid"),
            *("commit", "-qm", "test"),
        )
        self.command("cargo", "build", "--release")
        require(self.queued() > 0, "nothing was queued for promotion")
        self.command("cargo", "dyndrv-clean")
        log = self.state / "auto-promote.log"
        require(not log.exists(), "promotion ran without being requested")
        self.command("cargo", "build", "--release", CARGO_DYNDRV_AUTO_PROMOTE="1")
        returned = log.read_text() if log.exists() else ""
        require("finished" not in returned, "cargo waited for the promotion")
        print(f"          {self.queued()} unit(s) queued when cargo returned")
        deadline = time.monotonic() + 60
        while not (
            log.exists() and "finished" in log.read_text() and self.promoter_idle()
        ):
            require(time.monotonic() < deadline, "promotion did not finish")
            time.sleep(0.05)
        require("finished with status 0" in log.read_text(), log.read_text())
        require(self.queued() == 0, "promotion left queued units")
        roots = list((self.state / "promotion-roots").glob("*/*-out"))
        require(roots, "promotion produced no store outputs")
        print(f"          {len(roots)} unit(s) promoted in the background")
        # A fresh target must now be served from the store.
        self.command("cargo", "dyndrv-clean")
        self.command("cargo", "build", "--release")
        require(self.queued() == 0, "promoted units were compiled again")

    def shared_target_untouched(self):
        files = {
            path.name: path.read_text() if path.is_file() else None
            for path in self.shared_target.iterdir()
        }
        require(files == self.shared_files, f"the shared target changed: {files}")

    def close(self):
        """Release external build output and any private daemon."""
        if "CARGO_DYNDRV_BOOTSTRAP" not in self.environment or not self.state.exists():
            return
        self.command("cargo", "dyndrv-clean")
        # Nextest runs that were left to real Cargo have their own build-dir.
        self.command("cargo", "clean", "--target-dir", str(self.target))
        if (self.state / "daemon.json").exists():
            bootstrap = Path(self.environment["CARGO_DYNDRV_BOOTSTRAP"])
            self.command(
                str(bootstrap / "tools/bin/cargo-dyndrv-worker"),
                *("--bootstrap", str(bootstrap), "--workspace", str(self.workspace)),
                *("--action", "stop", "--"),
            )


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--directory", type=Path, default=Path("/tmp/cd-shim-e2e"))
    parser.add_argument("--flake", default=f"git+file://{REPOSITORY}")
    parser.add_argument("--keep", action="store_true")
    options = parser.parse_args()
    root = options.directory.resolve()
    root.mkdir(mode=0o700)  # Never adopt, and later delete, an existing directory.
    try:
        adoption = Adoption(root, options.flake)
        try:
            adoption.enter()
            adoption.delegated()
            adoption.compiled()
            adoption.offline()
            adoption.configured_target()
            adoption.linked_target()
            adoption.promoted()
        finally:
            try:
                if not options.keep:
                    adoption.close()
            finally:
                adoption.shared_target_untouched()
    finally:
        if not options.keep:
            shutil.rmtree(root)
    print("dev shell adoption: OK")


if __name__ == "__main__":
    main()
