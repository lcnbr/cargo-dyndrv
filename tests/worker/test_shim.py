"""Drop-in cargo shim regressions, with recording stand-ins for Cargo and the worker."""

import contextlib
import fcntl
import json
import os
import pwd
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

REPOSITORY = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPOSITORY / "worker"))
import shim

SPLIT = "/cache/{workspace-path-hash}"
CARGO = shutil.which("cargo")
NEXTEST = shutil.which("cargo-nextest")
real_cargo = unittest.skipIf(CARGO is None or shim.is_shim(CARGO), "no real Cargo")

# Stands in for both executables: appends one JSON line per invocation.
RECORDER = """
import json, os, sys, time
from pathlib import Path

role, root, *argv = sys.argv[1:]
root = Path(root)
environment = {k: v for k, v in os.environ.items() if k.startswith("CARGO")}
with (root / "calls").open("a") as stream:
    stream.write(json.dumps(
        {"role": role, "argv": argv, "cwd": os.getcwd(), "env": environment}
    ) + "\\n")
if role == "cargo" and "locate-project" in argv:
    if "-C" in argv:
        os.chdir(argv[argv.index("-C") + 1])
    if "--manifest-path" in argv:
        start = Path(argv[argv.index("--manifest-path") + 1]).resolve().parent
    else:
        start = Path.cwd()
    for directory in (start, *start.parents):
        if (directory / "Cargo.toml").is_file() and (directory / "root").is_file():
            print(directory / "Cargo.toml")
            sys.exit(0)
    sys.exit(101)
if role == "cargo" and "generate-lockfile" in argv:
    Path(argv[argv.index("--manifest-path") + 1]).with_name("Cargo.lock").touch()
    sys.exit(0)
if "promote" in argv:
    import fcntl
    state = Path(os.environ["CARGO_DYNDRV_STATE"])
    state.mkdir(exist_ok=True)
    lock = (state / "promote.lock").open("a")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        # Like the driver: contention is a success without any promotion.
        (root / "contended").touch()
        sys.exit(0)
    for record in (state / "spool").glob("*.json"):
        record.unlink()
    (root / "promoting").touch()
    while (root / "gate").exists():
        time.sleep(0.01)
    with (root / "promoted").open("a") as stream:
        stream.write("x")
    sys.exit(0)
if (root / "wait").exists():
    import signal
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(42))
    (root / "waiting").touch()
    time.sleep(30)
status = root / f"{role}-status"
sys.exit(int(status.read_text()) if status.exists() else 0)
"""


class ShimTestCase(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        (self.root / "recorder.py").write_text(RECORDER)
        self.cargo = self.program("cargo")
        self.worker = self.program("worker")
        self.bootstrap = self.root / "bootstrap"
        self.bootstrap.mkdir()
        self.specify()
        self.workspace = self.root / "ws"
        (self.workspace / "member/src").mkdir(parents=True)
        for path in ("Cargo.toml", "Cargo.lock", "root", "member/Cargo.toml"):
            (self.workspace / path).touch()
        self.state = self.root / "state"
        self.home = self.root / "home"
        self.home.mkdir()

    def program(self, role):
        path = self.root / "bin" / role
        path.parent.mkdir(exist_ok=True)
        command = [
            sys.executable,
            "-IS",
            str(self.root / "recorder.py"),
            role,
            str(self.root),
        ]
        path.write_text(f'#!/bin/sh\nexec {shlex.join(command)} "$@"\n')
        path.chmod(0o755)
        return path

    def specify(self, **values):
        (self.bootstrap / "environment.json").write_text(
            json.dumps({"cargo": str(self.cargo), "worker": str(self.worker)} | values)
        )

    def environment(self, **values):
        environment = {
            "PATH": os.defpath,
            "HOME": str(self.home),
            "CARGO_DYNDRV_BOOTSTRAP": str(self.bootstrap),
            "CARGO_DYNDRV_REAL_CARGO": str(self.cargo),
            "CARGO_DYNDRV_STATE": str(self.state),
        } | values
        return {name: value for name, value in environment.items() if value is not None}

    def shim(self, *arguments, cwd=None, status=0, **environment):
        result = subprocess.run(
            [sys.executable, "-IS", str(REPOSITORY / "worker/shim.py"), *arguments],
            cwd=cwd or self.workspace,
            env=self.environment(**environment),
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
        self.assertEqual(result.returncode, status, result.stderr)
        return result

    def calls(self, role=None):
        path = self.root / "calls"
        if not path.exists():
            return []
        calls = [json.loads(line) for line in path.read_text().splitlines()]
        return [call for call in calls if role in (None, call["role"])]

    def reset(self):
        (self.root / "calls").unlink(missing_ok=True)

    def routed(self, *arguments, **options):
        """The worker's action and arguments for a routed command."""
        self.reset()
        self.shim(*arguments, **options)
        (call,) = self.calls("worker")
        separator = call["argv"].index("--")
        head = call["argv"][:separator]
        self.assertEqual(
            head[:4],
            ["--bootstrap", str(self.bootstrap), "--workspace", str(self.workspace)],
        )
        self.assertEqual((head[4], head[6]), ("--mode", "--action"))
        self.mode = head[5]
        self.assertEqual(call["env"]["CARGO_DYNDRV_IN_WORKER"], "1")
        return head[7], call["argv"][separator + 1 :]

    def assert_delegated(self, *arguments, located=False, **options):
        self.reset()
        self.shim(*arguments, **options)
        self.assertEqual(self.calls("worker"), [])
        calls = self.calls("cargo")
        self.assertEqual(calls[-1]["argv"], list(arguments))
        self.assertEqual(len(calls), 2 if located else 1)

    def wait_for(self, condition, message):
        deadline = time.monotonic() + 20
        while not condition():
            self.assertLess(time.monotonic(), deadline, message)
            time.sleep(0.01)


class GuardTests(ShimTestCase):
    def test_guards_delegate_before_anything_else(self):
        for guard in (
            {"CARGO_DYNDRV_IN_WORKER": "1"},
            {"CARGO_DYNDRV_HYBRID_SESSION": "/session"},
            {"CARGO_DYNDRV_BOOTSTRAP": None},
            {"CARGO_DYNDRV_BOOTSTRAP": "/nonexistent"},
            *({"CARGO_DYNDRV_DISABLE": v} for v in ("1", "true", "YES", "on")),
            *({"CARGO_DYNDRV_SHIM": v} for v in ("0", "false", "No", "off")),
        ):
            with self.subTest(guard=guard):
                self.assert_delegated("build", "--release", **guard)

    def test_inactive_guards_route(self):
        for guard in (
            {"CARGO_DYNDRV_IN_WORKER": "0"},
            {"CARGO_DYNDRV_DISABLE": "0"},
            {"CARGO_DYNDRV_DISABLE": ""},
            {"CARGO_DYNDRV_SHIM": "1"},
            {"CARGO_DYNDRV_SHIM": ""},
        ):
            with self.subTest(guard=guard):
                self.assertEqual(self.routed("build", **guard), ("build", ["build"]))

    def test_real_cargo_falls_back_to_the_bootstrap_and_then_path(self):
        self.assert_delegated("metadata", CARGO_DYNDRV_REAL_CARGO=None)
        # The shim itself, first on PATH, must never be chosen.
        shims = self.root / "shims"
        shims.mkdir()
        (shims / "cargo-dyndrv-shim").write_text("#!/bin/sh\nexit 99\n")
        (shims / "cargo-dyndrv-shim").chmod(0o755)
        (shims / "cargo").symlink_to("cargo-dyndrv-shim")
        for configured in (None, str(shims / "cargo")):
            self.assert_delegated(
                "build",
                CARGO_DYNDRV_BOOTSTRAP=None,
                CARGO_DYNDRV_REAL_CARGO=configured,
                PATH=f"{shims}:{self.cargo.parent}",
            )
        result = self.shim(
            "build",
            status=127,
            CARGO_DYNDRV_BOOTSTRAP=None,
            CARGO_DYNDRV_REAL_CARGO=None,
            PATH=str(shims),
        )
        self.assertIn("CARGO_DYNDRV_REAL_CARGO", result.stderr)


class DelegationTests(ShimTestCase):
    def test_other_commands_reach_real_cargo_unchanged(self):
        for arguments in (
            [],
            ["--version"],
            ["-V"],
            ["-vV"],
            ["--help"],
            ["-h"],
            ["--list"],
            ["--explain", "E0001"],
            ["help", "build"],
            ["metadata", "--format-version", "1"],
            ["fmt", "--", "--check"],
            ["clean", "-p", "foo"],
            ["doc"],
            ["tree"],
            ["add", "serde"],
            ["install", "--path", "."],
            ["-q", "--color", "always", "metadata"],
            ["--unknown-global", "build"],
            ["custom-subcommand", "build"],
            ["build", "--help"],
            ["test", "-h"],
            ["+nightly", "build"],
            ["--color"],
        ):
            with self.subTest(arguments=arguments):
                self.assert_delegated(*arguments)

    def test_directories_outside_a_workspace_reach_real_cargo(self):
        self.assert_delegated("build", cwd=self.home, located=True)
        self.assert_delegated("dyndrv-promote", cwd=self.home, located=True)
        for flags in (["-C", str(self.home)], [f"-C={self.home}"]):
            self.assert_delegated(*flags, "check", located=True)

    def test_exit_status_is_preserved(self):
        (self.root / "cargo-status").write_text("7")
        (self.root / "worker-status").write_text("9")
        self.shim("metadata", status=7)
        self.shim("build", status=9)
        self.shim("build", status=9, CARGO_DYNDRV_AUTO_PROMOTE="1")


class RoutingTests(ShimTestCase):
    def test_compile_commands_and_aliases(self):
        for name, action in shim.ACTIONS.items():
            with self.subTest(name=name):
                self.assertEqual(
                    self.routed(name, "--release"), (action, [name, "--release"])
                )
                self.assertEqual(self.mode, "hybrid")

    def test_leading_global_flags_are_preserved(self):
        for flags in (
            ["-q"],
            ["-vv"],
            ["--verbose", "--offline", "--locked"],
            ["--frozen"],
            ["--color", "always"],
            ["--config", "build.jobs=1"],
        ):
            with self.subTest(flags=flags):
                self.assertEqual(
                    self.routed(*flags, "build"), ("build", [*flags, "build"])
                )
        for flag, expected in (
            ("--color=always", ["--color", "always"]),
            ("--config=build.jobs=1", ["--config", "build.jobs=1"]),
            ("-Zunstable-options", ["-Z", "unstable-options"]),
        ):
            with self.subTest(flag=flag):
                self.assertEqual(self.routed(flag, "c"), ("check", [*expected, "c"]))
        # A flag's value is never mistaken for the subcommand.
        path = self.workspace / "build"
        path.touch()
        self.assertEqual(
            self.routed("--config", "build", "test"),
            ("test", ["--config", str(path), "test"]),
        )

    def test_relative_configuration_files_survive_the_session_directory(self):
        (self.workspace / "member/extra.toml").touch()
        absolute = str(self.workspace / "member/extra.toml")
        manifest = ["--manifest-path", str(self.workspace / "member/Cargo.toml")]
        member = self.workspace / "member"
        self.assertEqual(
            self.routed("--config", "extra.toml", "build", cwd=member)[1],
            ["--config", absolute, "build", *manifest],
        )
        self.assertEqual(
            self.routed("build", "--config=extra.toml", cwd=member)[1],
            ["build", *manifest, "--config", absolute],
        )
        # Cargo resolves the file's relative paths by the components given here.
        path = "src/../extra.toml"
        self.assertEqual(
            self.routed("--config", path, "build", cwd=member)[1],
            ["--config", f"{member}/{path}", "build", *manifest],
        )

    def test_directory_and_manifest_select_the_workspace(self):
        member = str(self.workspace / "member/Cargo.toml")
        for arguments in (
            ["build", "--manifest-path", "ws/../ws/member/Cargo.toml"],
            ["build", "--manifest-path=ws/member/Cargo.toml"],
            ["-C", "ws/member", "build"],
            ["-Cws/member", "build"],
            ["-C=ws", "build", "--manifest-path", "member/Cargo.toml"],
        ):
            with self.subTest(arguments=arguments):
                self.assertEqual(
                    self.routed(*arguments, cwd=self.root),
                    ("build", ["build", "--manifest-path", member]),
                )

    def test_member_directories_keep_cargo_package_selection(self):
        self.assertEqual(
            self.routed("run", "--", "x", cwd=self.workspace / "member/src")[1],
            [
                "run",
                "--manifest-path",
                str(self.workspace / "member/Cargo.toml"),
                "--",
                "x",
            ],
        )
        self.assertEqual(
            self.calls("worker")[0]["env"]["CARGO_DYNDRV_CALLER_CWD"],
            str(self.workspace / "member/src"),
        )

    def test_arguments_after_the_separator_are_opaque(self):
        tail = ["--", "--help", "--manifest-path", "x", "--target-dir=y", "--", "-h"]
        self.assertEqual(self.routed("run", *tail), ("run", ["run", *tail]))
        tail = ["--", "--manifest-path", "other/Cargo.toml"]
        self.assertEqual(
            self.routed("run", "--bin", "foo", *tail),
            ("run", ["run", "--bin", "foo", *tail]),
        )

    def test_program_arguments_need_no_separator(self):
        target = str(self.workspace / "target")
        member = str(self.workspace / "member/Cargo.toml")
        split = {"CARGO_BUILD_BUILD_DIR": SPLIT}
        for program in (
            ["analyse", "--manifest-path", "other/Cargo.toml"],
            ["analyse", "--manifest-path=other/Cargo.toml"],
            ["analyse", "-m", "other/Cargo.toml"],
            ["analyse", "--target-dir", "/tmp/app-out"],
            ["analyse", "--target-dir=/tmp/app-out"],
            ["analyse", "--config", "x", "--locked", "-h", "--help", "--unknown"],
            ["analyse", "--", "x", "--", "--target-dir", "y"],
            ["-", "x"],
            ["", "--target-dir", "y"],
        ):
            for name in ("run", "r"):
                with self.subTest(program=program, name=name):
                    self.assertEqual(
                        self.routed(name, *program), ("run", [name, "--", *program])
                    )
            with self.subTest(program=program, directory="member"):
                # Cargo's own options are still supplied, once each.
                self.assertEqual(
                    self.routed(
                        "run", "-r", *program, cwd=self.workspace / "member", **split
                    )[1],
                    [
                        *("run", "--target-dir", target, "--manifest-path", member),
                        *("-r", "--", *program),
                    ],
                )

    def test_option_values_are_not_program_arguments(self):
        program = ["analyse", "--manifest-path", "x"]
        for flags in (
            ["--bin", "foo"],
            ["--bin=foo"],
            ["--example", "foo"],
            ["--package", "foo"],
            ["-p", "foo"],
            ["-pfoo"],
            ["-p=foo"],
            ["--profile", "dev"],
            ["--target", "triple"],
            ["--target-dir", "out"],
            ["--features", "a b"],
            ["-F", "a"],
            ["-F", ""],
            ["-vF", "a"],
            ["--jobs", "2"],
            ["-j", "-1"],
            ["-j2"],
            ["--color", "never"],
            ["--config", "a=1"],
            ["--message-format", "short"],
            ["-Z", "unstable-options"],
            ["-Zunstable-options"],
            ["--timings"],
            ["--unit-graph", "--keep-going", "--ignore-rust-version"],
            ["--all-features", "--no-default-features"],
            ["-qr", "--release", "--locked", "--offline", "--frozen", "-vv"],
        ):
            with self.subTest(flags=flags):
                self.assertEqual(
                    self.routed("run", *flags, *program)[1],
                    ["run", *flags, "--", *program],
                )
                self.assertEqual(
                    self.routed("run", *flags, "--", *program[1:])[1],
                    ["run", *flags, "--", *program[1:]],
                )

    def test_run_options_that_cargo_must_interpret(self):
        for arguments in (
            ["--unknown", "analyse", "--manifest-path", "x"],
            ["--unknown", "--", "--manifest-path", "x"],
            ["-x", "analyse"],
            ["-vx", "analyse"],
            ["--artifact", "x", "analyse"],
            ["-qh"],
            ["--help", "analyse"],
            ["--target-dir"],
            ["--target-dir", "--", "x"],
            ["--profile", "--release", "x"],
            ["-j", "--", "x"],
            ["-m"],
            ["-m", "--", "x"],
            ["-m", "--release"],
            ["-m", "a", "-m", "b"],
            ["-m", "a", "--manifest-path", "b"],
        ):
            with self.subTest(arguments=arguments):
                self.assert_delegated("run", *arguments)

    def test_options_that_only_run_rejects(self):
        lock = self.workspace / "Cargo.lock"
        lock.unlink()
        for name, value in (
            ("--test", "foo"),
            ("--bench", "foo"),
            ("--exclude", "foo"),
            ("--artifact-dir", "/tmp/x"),
        ):
            for flags in ([name, value], [f"{name}={value}"], [name]):
                for alias in ("run", "r"):
                    with self.subTest(flags=flags, alias=alias):
                        self.assert_delegated(alias, *flags)
                        self.assert_delegated(alias, "--release", *flags, "--", "x")
                        self.assertFalse(lock.exists())
        lock.touch()
        for name, value in (
            ("--test", "foo"),
            ("--bench", "foo"),
            ("--exclude", "foo"),
            ("--artifact-dir", "/tmp/x"),
        ):
            with self.subTest(name=name):
                self.assertEqual(
                    self.routed("build", name, value)[1], ["build", name, value]
                )
                # The program may take options of the same name.
                self.assertEqual(
                    self.routed("run", "analyse", name, value)[1],
                    ["run", "--", "analyse", name, value],
                )

    def test_repeated_selectors_reach_real_cargo(self):
        self.specify(nextest="/nextest")
        root, member = "Cargo.toml", "member/Cargo.toml"
        leading = ["--manifest-path", root]
        for arguments in (
            ["run", *leading, "-m", member],
            ["run", *leading, f"--manifest-path={member}", "--", "x"],
            ["build", *leading, "-m", root],
            ["build", "--manifest-path=", "-m", member],
            ["nextest", *leading, "--manifest-path", member, "run"],
            ["nextest", "run", *leading, f"--manifest-path={member}"],
            ["dyndrv-clean", *leading, "--manifest-path", member],
            ["-C", "member", "-C", ".", "build"],
        ):
            with self.subTest(arguments=arguments):
                self.assert_delegated(*arguments)
        # Nextest's command overrides the option given to `nextest` itself.
        self.assertEqual(
            self.routed("nextest", *leading, "run", "--manifest-path", member)[1],
            ["nextest", "run", "--manifest-path", str(self.workspace / member)],
        )
        # The program's own options are not repetitions.
        self.assertEqual(
            self.routed("run", *leading, "analyse", "-m", member)[1][-4:],
            ["--", "analyse", "-m", member],
        )

    def test_options_in_places_where_cargo_rejects_them(self):
        self.specify(nextest="/nextest")
        manifest = ["--manifest-path", "Cargo.toml"]
        directory = ["-Zunstable-options", "-C", "."]
        for arguments in (
            # Only accepted after the command.
            [*manifest, "build"],
            ["--manifest-path=Cargo.toml", "run"],
            ["-m", "Cargo.toml", "build"],
            [*manifest, "nextest", "run"],
            [*manifest, "dyndrv-clean"],
            # Only accepted in front of it.
            [*directory, "build", "-C", "."],
            *(["build", *flags] for flags in (["-C", "."], ["-C."], ["-C=."])),
            ["build", "-vC", "."],
            ["run", "-C", ".", "x"],
            ["nextest", "run", "-C", "."],
            # Nextest itself takes fewer options than Cargo or its commands.
            *(
                ["nextest", *flags, "run"]
                for flags in (
                    ["--locked"],
                    ["--offline"],
                    ["--frozen"],
                    ["-q"],
                    ["-vv"],
                    ["--config", "a=1"],
                    ["-Zx"],
                    ["-C", "."],
                    ["-m", "Cargo.toml"],
                    ["--target-dir", "x"],
                )
            ),
        ):
            with self.subTest(arguments=arguments):
                self.assert_delegated(*arguments)
        # The same options are routed where they belong.
        self.assertEqual(self.routed(*directory, "build", *manifest)[0], "build")
        self.assertEqual(
            self.routed("nextest", "-v", *manifest, "run", "--locked", "--", "-C")[1],
            [
                *("nextest", "run", "--manifest-path"),
                *(str(self.workspace / "Cargo.toml"), "-v", "--locked", "--", "-C"),
            ],
        )
        # Values and program arguments that look like -C are not options.
        self.assertEqual(self.routed("build", "-pC")[1], ["build", "-pC"])
        self.assertEqual(
            self.routed("run", "x", "-C", ".")[1], ["run", "--", "x", "-C", "."]
        )

    def test_configuration_that_external_commands_never_see(self):
        # Cargo does not pass its own --config on to them.
        self.specify(nextest="/nextest")
        value = 'build.target-dir="out"'
        for command in (["clippy"], ["nextest", "list"], ["nextest", "run"]):
            for split in (None, SPLIT):
                for leading in (
                    ["--config", value],
                    [f"--config={value}"],
                    ["--locked", "--config", value, "--config", "build.jobs=1"],
                ):
                    with self.subTest(command=command, split=split, leading=leading):
                        self.assert_delegated(
                            *leading, *command, CARGO_BUILD_BUILD_DIR=split
                        )
            flags = ["--config", value, "--", "-Dwarnings"]
            with self.subTest(command=command):
                self.assertEqual(self.routed(*command, *flags)[1], [*command, *flags])
                self.assertEqual(
                    self.routed(*command, *flags, CARGO_BUILD_BUILD_DIR=SPLIT)[1],
                    [
                        *(*command, "--target-dir", str(self.workspace / "out")),
                        *flags,
                    ],
                )

    def test_manifest_shorthand(self):
        other = self.workspace / "other/Cargo.toml"
        other.parent.mkdir()
        other.touch()
        member = self.workspace / "member"
        path = "../other/Cargo.toml"
        manifest = ["--manifest-path", str(other)]
        for flags in (
            ["-m", path],
            [f"-m={path}"],
            [f"-m{path}"],
            ["--manifest-path", path],
        ):
            for name in shim.ACTIONS:
                with self.subTest(flags=flags, name=name):
                    self.assertEqual(
                        self.routed(name, *flags, "-v", cwd=member)[1],
                        [name, *manifest, "-v"],
                    )
            with self.subTest(flags=flags):
                located = self.calls("cargo")[0]["argv"]
                self.assertEqual(located[-2:], ["--manifest-path", path])
                # Options may follow a test filter.
                self.assertEqual(
                    self.routed("test", "filter", *flags, "--", "-m", "x", cwd=member)[
                        1
                    ],
                    ["test", *manifest, "filter", "--", "-m", "x"],
                )
                self.assertEqual(
                    self.routed("run", *flags, "analyse", "-m", "x", cwd=member)[1],
                    ["run", *manifest, "--", "analyse", "-m", "x"],
                )
        for flags in (["-vrm", path], [f"-vrm={path}"], [f"-vrm{path}"]):
            with self.subTest(flags=flags):
                self.assertEqual(
                    self.routed("build", *flags, cwd=member)[1],
                    ["build", *manifest, "-vr"],
                )
        # A letter of another option's value is not the shorthand.
        for flags in (["-pm"], ["-p", "m"], ["-Fm"], ["--features", "-"]):
            with self.subTest(flags=flags):
                self.assertEqual(self.routed("build", *flags)[1], ["build", *flags])
        # Cargo rejects both, and must do so itself.
        self.assert_delegated("build", "-m", path, f"-m={path}", cwd=member)
        self.assert_delegated("-m", path, "build", cwd=member)
        # Nextest has no such shorthand.
        self.specify(nextest="/nextest")
        self.assertEqual(
            self.routed("nextest", "run", "-m", "x")[1], ["nextest", "run", "-m", "x"]
        )

    def test_nextest_requires_configuration_and_a_compiling_command(self):
        self.assert_delegated("nextest", "run")
        self.specify(nextest=None)
        self.assert_delegated("nextest", "run")
        self.specify(nextest="/nextest")
        for command in ("run", "r", "list"):
            self.assertEqual(
                self.routed("nextest", command, "-p", "x"),
                ("test", ["nextest", command, "-p", "x"]),
            )
        # The worker needs `nextest <command>` first. Options that Nextest also
        # accepts there keep the command routed.
        self.assertEqual(
            self.routed("--locked", "nextest", "--color=never", "run", "x"),
            ("test", ["nextest", "run", "--locked", "--color", "never", "x"]),
        )
        for flags in (
            ["-v"],
            ["--verbose", "--offline", "--frozen"],
            ["-Z", "x", "-Z", "y"],
        ):
            with self.subTest(flags=flags):
                self.assertEqual(
                    self.routed(*flags, "nextest", "run"),
                    ("test", ["nextest", "run", *flags]),
                )
        # Cargo hides its options from Nextest, which would reject these.
        for flags, own in (
            (["-q"], []),
            (["--quiet"], []),
            (["-vv"], []),
            (["-v", "--verbose"], []),
            (["-v"], ["-v"]),
            (["--offline"], ["--offline"]),
            (["--color", "never"], ["--color=always"]),
        ):
            with self.subTest(flags=flags, own=own):
                self.assert_delegated(*flags, "nextest", "run", *own)
        # Nextest never sees options for the test binaries as its own.
        self.assertEqual(
            self.routed("-v", "nextest", "run", "--", "-v")[1],
            ["nextest", "run", "-v", "--", "-v"],
        )
        for arguments in (
            ["nextest"],
            ["nextest", "--version"],
            ["nextest", "show-config", "version"],
            ["nextest", "run", "--help"],
        ):
            with self.subTest(arguments=arguments):
                self.assert_delegated(*arguments)

    def test_worker_commands(self):
        for mode in ("hybrid", "nix"):
            for name, action in shim.WORKER_COMMANDS.items():
                with self.subTest(mode=mode, name=name):
                    self.assertEqual(
                        self.routed(name, CARGO_DYNDRV_MODE=mode), (action, [])
                    )
                    self.assertEqual(self.mode, "nix" if action == "audit" else mode)
        self.reset()
        result = self.shim("dyndrv-clean", "-p", "foo", status=2)
        self.assertIn("takes no arguments: -p foo", result.stderr)
        self.assertEqual(self.calls("worker"), [])

    def test_clean_rejects_targets_it_would_not_delete(self):
        unsupported = "--target-dir is not supported in nix mode"
        missing = "--target-dir needs a value"
        for flags, messages in (
            (["--target-dir", "x"], {"nix": unsupported}),
            (["--target-dir=x"], {"nix": unsupported}),
            (["--target-dir"], {"nix": missing, "hybrid": missing}),
            (["--target-dir="], {"nix": missing, "hybrid": missing}),
            (["--target-dir", ""], {"nix": missing, "hybrid": missing}),
            (["--target-dir", "--"], {"nix": missing, "hybrid": missing}),
            (
                ["--target-dir", "x", "--target-dir"],
                {"nix": unsupported, "hybrid": missing},
            ),
        ):
            for mode, message in messages.items():
                for build_directory in (None, SPLIT):
                    with self.subTest(flags=flags, mode=mode, split=build_directory):
                        self.reset()
                        result = self.shim(
                            "dyndrv-clean",
                            *flags,
                            status=2,
                            CARGO_DYNDRV_MODE=mode,
                            CARGO_BUILD_BUILD_DIR=build_directory,
                        )
                        self.assertIn(
                            f"error: cargo dyndrv-clean: {message}", result.stderr
                        )
                        self.assertEqual(self.calls("worker"), [])

    def test_missing_lockfile_is_generated_by_real_cargo(self):
        lock = self.workspace / "Cargo.lock"
        lock.unlink()
        self.assert_delegated("build", "--locked", located=True)
        self.assertEqual(self.routed("build", "--offline")[0], "build")
        self.assertEqual(
            self.calls("cargo")[-1]["argv"],
            [
                "--offline",
                "generate-lockfile",
                "--manifest-path",
                str(self.workspace / "Cargo.toml"),
            ],
        )
        self.assertTrue(lock.exists())

    def test_lockfile_generation_resolves_like_the_command(self):
        lock = self.workspace / "Cargo.lock"
        manifest = ["--manifest-path", str(self.workspace / "Cargo.toml")]
        patch = 'patch.crates-io.x.path="x"'
        extra = self.workspace / "f"
        extra.touch()
        for arguments, expected in (
            (
                ["--config", patch, "-Zunstable-options", "-C", "ws/member", "build"],
                ["--config", patch, "-Z", "unstable-options", "-C", "ws/member"],
            ),
            (
                ["-C", "ws", "build", "--release", f"--config={patch}", "-Zx"],
                [f"--config={patch}", "-Zx", "-C", "ws"],
            ),
            (
                ["-C", "ws", "run", "--offline", "--config", "f", "--", "--config=y"],
                ["--offline", "--config", "f", "-C", "ws"],
            ),
        ):
            with self.subTest(arguments=arguments):
                lock.unlink()
                self.routed(*arguments, cwd=self.root)
                call = self.calls("cargo")[-1]
                self.assertEqual(
                    call["argv"], [*expected, "generate-lockfile", *manifest]
                )
                self.assertEqual(call["cwd"], str(self.root))
                self.assertTrue(lock.exists())

    def test_state_is_forwarded(self):
        self.routed("build")
        environment = self.calls("worker")[0]["env"]
        self.assertEqual(environment["CARGO_DYNDRV_STATE"], str(self.state))


class StateDirectoryTests(ShimTestCase):
    def state_for(self, **environment):
        with mock.patch.object(shim, "COMMON_CACHE", str(self.root / "common")):
            return shim.state_directory({"HOME": str(self.home), **environment})

    def test_precedence(self):
        user = pwd.getpwuid(os.geteuid()).pw_name
        common = self.root / "common" / user
        xdg = {"XDG_STATE_HOME": str(self.root / "xdg")}
        fallback = str(self.root / "xdg/cargo-dyndrv")
        self.assertEqual(self.state_for(**xdg), fallback)
        with mock.patch.dict(os.environ, {"HOME": str(self.home)}):
            self.assertEqual(
                self.state_for(), str(self.home / ".local/state/cargo-dyndrv")
            )
        common.parent.mkdir()
        common.symlink_to(self.home)
        self.assertEqual(self.state_for(**xdg), fallback)
        common.unlink()
        common.mkdir()
        self.assertEqual(self.state_for(**xdg), str(common / "cargo-dyndrv"))
        self.assertEqual(self.state_for(CARGO_DYNDRV_STATE="/x", **xdg), "/x")
        with mock.patch.object(shim.os, "access", return_value=False):
            self.assertEqual(self.state_for(**xdg), fallback)
        with mock.patch.object(shim.os, "geteuid", return_value=os.geteuid() + 1):
            self.assertEqual(self.state_for(**xdg), fallback)


class SplitBuildDirectoryTests(ShimTestCase):
    def test_target_is_injected_after_the_subcommand(self):
        self.specify(nextest="/nextest")
        target = ["--target-dir", str(self.workspace / "target")]
        split = {"CARGO_BUILD_BUILD_DIR": SPLIT}
        for arguments, expected in (
            (["build", "-r"], ["build", *target, "-r"]),
            (["-q", "check"], ["-q", "check", *target]),
            (["nextest", "run", "x"], ["nextest", "run", *target, "x"]),
            (["-v", "nextest", "run"], ["nextest", "run", *target, "-v"]),
            (
                ["run", "--", "--target-dir", "y"],
                ["run", *target, "--", "--target-dir", "y"],
            ),
            (["dyndrv-clean"], target),
            (["dyndrv-promote"], []),
            (["dyndrv-audit"], []),
        ):
            with self.subTest(arguments=arguments):
                self.assertEqual(self.routed(*arguments, **split)[1], expected)

    def test_explicit_targets_win(self):
        split = {"CARGO_BUILD_BUILD_DIR": SPLIT}
        for flags in (["--target-dir", "x"], ["--target-dir=x"]):
            self.assertEqual(
                self.routed("build", *flags, **split)[1], ["build", *flags]
            )
            self.assertEqual(self.routed("dyndrv-clean", *flags, **split)[1], flags)
        self.assertEqual(
            self.routed("build", CARGO_TARGET_DIR="out", **split)[1],
            ["build", "--target-dir", str(self.workspace / "out")],
        )

    def assert_target_refused(self, *arguments, **environment):
        self.reset()
        result = self.shim(
            *arguments, status=2, CARGO_BUILD_BUILD_DIR=SPLIT, **environment
        )
        self.assertIn("symbolic link", result.stderr)
        self.assertEqual(self.calls("worker"), [])

    def test_targets_behind_symlinks_are_refused(self):
        outside = self.root / "outside"
        (outside / "target").mkdir(parents=True)
        (outside / "precious").write_text("data")
        (self.root / "link").symlink_to(outside)
        target = self.workspace / "target"
        commands = (["dyndrv-clean"], ["build"], ["check"], ["test"], ["run"])
        for destination in (outside, self.root / "dangling", target):
            target.symlink_to(destination)
            for command in commands:
                with self.subTest(destination=destination, command=command):
                    self.assert_target_refused(*command)
            target.unlink()
        for name in ("CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR"):
            for value in ("../link", str(self.root / "link/target"), "../link/"):
                for command in commands:
                    with self.subTest(name=name, value=value, command=command):
                        self.assert_target_refused(*command, **{name: value})
        self.assertEqual((outside / "precious").read_text(), "data")
        self.assertEqual(
            sorted(path.name for path in outside.iterdir()), ["precious", "target"]
        )
        self.assertFalse((self.root / "dangling").exists())

    def test_only_cleaning_refuses_an_explicit_symlink(self):
        (self.root / "link").symlink_to(self.home)
        for flags in (["--target-dir", "../link"], ["--target-dir=../link"]):
            self.assert_target_refused("dyndrv-clean", *flags)
            self.assertEqual(self.routed("build", *flags)[1], ["build", *flags])

    def test_an_unused_target_link_does_not_matter(self):
        (self.workspace / "target").symlink_to(self.home)
        self.assertEqual(self.routed("build")[1], ["build"])
        self.assertEqual(self.routed("dyndrv-clean")[1], [])

    def test_unsplit_directories_and_the_audited_backend_are_unchanged(self):
        self.assertEqual(self.routed("build")[1], ["build"])
        for value in ("/cache/shared", "/cache/{workspace-path-hash}/x"):
            self.assertEqual(
                self.routed("build", CARGO_BUILD_BUILD_DIR=value)[1], ["build"]
            )
        self.assertEqual(
            self.routed("build", CARGO_BUILD_BUILD_DIR=SPLIT, CARGO_DYNDRV_MODE="nix")[
                1
            ],
            ["build"],
        )

    def test_cargo_configuration_follows_the_drivers_precedence(self):
        def split(*arguments, **environment):
            return shim.split_build_directory(
                shim.Command([*arguments, "build"]),
                str(self.workspace),
                {"HOME": str(self.home), **environment},
            )

        template = f'build.build-dir = "{SPLIT}"'
        plain = 'build.build-dir = "/plain"'
        (self.home / ".cargo").mkdir()
        (self.home / ".cargo/config.toml").write_text(template)
        self.assertTrue(split())
        self.assertFalse(split(CARGO_HOME=str(self.root / "elsewhere")))
        self.assertFalse(split(CARGO_BUILD_BUILD_DIR="/plain"))
        self.assertFalse(split("--config", plain))
        self.assertTrue(split("--config", template, CARGO_BUILD_BUILD_DIR="/plain"))
        (self.workspace / ".cargo").mkdir()
        (self.workspace / ".cargo/config.toml").write_text(plain)
        self.assertFalse(split())
        (self.workspace / ".cargo/config").write_text("")
        self.assertTrue(split())
        # The driver rejects this, whatever else would decide.
        for content in ("include = 'x'", "build.build-dir = 1", "build = 1", "x"):
            with self.subTest(content=content):
                (self.workspace / ".cargo/config").write_text(content)
                with self.assertRaises(shim.AmbiguousConfiguration):
                    split()
        self.assertTrue(split(CARGO_BUILD_BUILD_DIR=SPLIT))
        with self.assertRaises(shim.AmbiguousConfiguration):
            split(CARGO_BUILD_BUILD_DIR=SPLIT, CARGO_INCLUDE="x")


class TargetConfigurationTests(ShimTestCase):
    """The injected target is the one Cargo selects."""

    def configure(self, path, content):
        path = self.root / path
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)
        return path

    def assert_target(self, expected, *flags, **options):
        options = {"CARGO_BUILD_BUILD_DIR": SPLIT} | options
        target = ["--target-dir", str(expected)]
        for command in ("build", "dyndrv-clean"):
            with self.subTest(command=command, flags=flags, options=options):
                arguments = self.routed(*flags, command, **options)[1]
                index = arguments.index("--target-dir")
                self.assertEqual(arguments[index : index + 2], target)
        # Building accepts the option in both places.
        arguments = self.routed("build", *flags, **options)[1]
        self.assertEqual(arguments[1:3], target)

    def test_command_line_configuration_beats_the_environment_alias(self):
        other = ["--config", f'build.target-dir="{self.root}/other"']
        shared = str(self.root / "shared")
        self.assert_target(self.root / "other", *other, CARGO_BUILD_TARGET_DIR=shared)
        self.assert_target(shared, CARGO_BUILD_TARGET_DIR=shared)
        # Cargo prefers CARGO_TARGET_DIR to every configuration value.
        self.assert_target(
            shared, *other, CARGO_TARGET_DIR=shared, CARGO_BUILD_TARGET_DIR="/x"
        )
        last = ["--config", f'build.target-dir="{self.root}/last"']
        self.assert_target(self.root / "last", *other, *last)

    def test_configuration_files(self):
        self.configure("home/.cargo/config.toml", 'build.target-dir = "low"')
        self.assert_target(self.home / "low")
        self.configure("ws/.cargo/config.toml", 'build.target-dir = "middle"')
        self.assert_target(self.workspace / "middle")
        self.assert_target(self.workspace / "x", CARGO_BUILD_TARGET_DIR="x")
        self.configure("etc/cargo/extra.toml", 'build.target-dir = "high"')
        for path in (
            "../etc/cargo/extra.toml",
            str(self.root / "etc/cargo/extra.toml"),
        ):
            self.assert_target(
                self.root / "etc/high", "--config", path, CARGO_BUILD_TARGET_DIR="x"
            )

    def test_relative_values_follow_the_callers_directory(self):
        member = self.workspace / "member"
        relative = ["--config", 'build.target-dir="out"']
        self.assert_target(member / "out", *relative, cwd=member)
        self.assert_target(member / "out", cwd=member, CARGO_BUILD_TARGET_DIR="out")
        self.assert_target(self.workspace / "target", cwd=member)
        arguments = self.routed(
            *("-C", "member", *relative, "build"), CARGO_BUILD_BUILD_DIR=SPLIT
        )[1]
        self.assertIn(str(member / "out"), arguments)

    def test_relative_cargo_home(self):
        self.configure(
            "cargo-home/config.toml",
            f'build.build-dir = "{SPLIT}"\nbuild.target-dir = "shared"\n',
        )
        for home, cwd, leading in (
            ("../cargo-home", self.workspace, []),
            ("./../cargo-home", self.workspace, []),
            ("../../cargo-home", self.workspace / "member", []),
            # Cargo applies -C first.
            ("../cargo-home", self.root, ["-C", "ws"]),
            ("../../cargo-home", self.workspace, ["-C", "member"]),
        ):
            for command in ("build", "nextest", "dyndrv-clean"):
                with self.subTest(home=home, leading=leading, command=command):
                    self.specify(nextest="/nextest")
                    words = ["nextest", "run"] if command == "nextest" else [command]
                    arguments = self.routed(*leading, *words, cwd=cwd, CARGO_HOME=home)[
                        1
                    ]
                    index = arguments.index("--target-dir")
                    self.assertEqual(arguments[index + 1], str(self.root / "shared"))
                    # The session starts elsewhere, so it needs the absolute path.
                    (call,) = self.calls("worker")
                    forwarded = call["env"]["CARGO_HOME"]
                    self.assertTrue(os.path.isabs(forwarded), forwarded)
                    self.assertEqual(
                        os.path.realpath(forwarded), str(self.root / "cargo-home")
                    )
                    # Real Cargo resolves the caller's value itself.
                    for call in self.calls("cargo"):
                        self.assertEqual(call["env"]["CARGO_HOME"], home)
        self.assert_delegated("metadata", CARGO_HOME="../cargo-home")
        self.assertEqual(self.calls("cargo")[0]["env"]["CARGO_HOME"], "../cargo-home")
        self.assertEqual(self.routed("build", CARGO_HOME="")[1], ["build"])
        self.assertEqual(self.calls("worker")[0]["env"]["CARGO_HOME"], "")

    def test_configured_symlinks_are_refused(self):
        (self.root / "link").symlink_to(self.home)
        flags = ["--config", f'build.target-dir="{self.root}/link"']
        for command in ("dyndrv-clean", "build"):
            self.reset()
            result = self.shim(*flags, command, status=2, CARGO_BUILD_BUILD_DIR=SPLIT)
            self.assertIn("symbolic link", result.stderr)
            self.assertEqual(self.calls("worker"), [])

    def test_only_cargo_interprets_ambiguous_configuration(self):
        self.configure("ws/including.toml", 'include = ["x.toml"]')
        self.configure("ws/broken.toml", "=")
        self.configure("ws/directory/x", "")
        ambiguous = [
            (["--config", value], {})
            for value in (
                'include=["x.toml"]',
                "including.toml",
                "broken.toml",
                "missing.toml",
                "directory",
                "",
                "build.target-dir=1",
                "build=1",
                '[build]\ntarget-dir="/x"',
                'build.jobs=1\nbuild.target-dir="/x"',
            )
        ]
        ambiguous += [
            ([], {"CARGO_TARGET_DIR": ""}),
            ([], {"CARGO_BUILD_TARGET_DIR": ""}),
            (["--config", 'build.target-dir=""'], {}),
            ([], {"CARGO_INCLUDE": "x"}),
        ]
        environment = {"CARGO_BUILD_BUILD_DIR": SPLIT}
        for flags, values in ambiguous:
            with self.subTest(flags=flags, values=values):
                values = environment | values
                for name in ("build", "check", "test", "run"):
                    self.assert_delegated(*flags, name, **values)
                self.assert_delegated("build", *flags, **values)
                self.reset()
                result = self.shim(*flags, "dyndrv-clean", status=2, **values)
                self.assertIn(
                    "error: cargo dyndrv-clean: cannot tell which target", result.stderr
                )
                self.assertEqual(self.calls(), [])
                # Naming the target settles it.
                explicit = ["--target-dir", str(self.root / "x")]
                self.assertEqual(
                    self.routed(*flags, "dyndrv-clean", *explicit, **values)[1],
                    explicit,
                )
        self.configure("ws/.cargo/config.toml", 'include = ["x.toml"]')
        self.assert_delegated("build", **environment)
        self.assertIn(
            "includes other configuration",
            self.shim("dyndrv-clean", status=2, **environment).stderr,
        )

    @real_cargo
    def test_real_cargo_selects_the_same_target(self):
        self.configure("ws/Cargo.toml", '[workspace]\nmembers = ["member"]\n')
        self.configure("ws/member/Cargo.toml", '[package]\nname = "member"\n')
        self.configure("ws/member/src/lib.rs", "")
        self.configure("etc/cargo/extra.toml", 'build.target-dir = "high"')
        inline = ["--config", 'build.target-dir="inline"']
        absolute = ["--config", f'build.target-dir="{self.root}/other"']
        extra = ["--config", "../../etc/cargo/extra.toml"]
        cases = [
            ([], {}),
            (absolute, {"CARGO_BUILD_TARGET_DIR": "/shared"}),
            (absolute, {"CARGO_TARGET_DIR": "/shared"}),
            ([], {"CARGO_TARGET_DIR": "a", "CARGO_BUILD_TARGET_DIR": "b"}),
            ([], {"CARGO_BUILD_TARGET_DIR": "b"}),
            (inline, {}),
            ([*inline, *extra], {}),
            ([*extra, *inline], {}),
        ]
        member = self.workspace / "member"

        def compare():
            for flags, values in cases:
                with self.subTest(flags=flags, values=values):
                    environment = self.environment(CARGO_HOME="../../h/home") | values
                    metadata = subprocess.run(
                        [
                            *(CARGO, *flags, "metadata", "--no-deps", "--offline"),
                            *("--format-version", "1"),
                        ],
                        cwd=member,
                        env=environment,
                        capture_output=True,
                        text=True,
                        check=True,
                    ).stdout
                    selected = shim.configured_target(
                        shim.Command([*flags, "build"]), str(member), environment
                    )
                    self.assertEqual(
                        os.path.normpath(selected or self.workspace / "target"),
                        os.path.normpath(json.loads(metadata)["target_directory"]),
                    )

        compare()
        # Each file outranks the ones before it.
        (self.root / "h").mkdir()
        (self.root / "real/home").mkdir(parents=True)
        (self.root / "h/home").symlink_to(self.root / "real/home")
        for path in (
            "real/home/config.toml",
            ".cargo/config.toml",
            "ws/.cargo/config.toml",
            "ws/member/.cargo/config.toml",
            "ws/member/.cargo/config",
        ):
            with self.subTest(path=path):
                name = path.replace("/", "-")
                self.configure(path, f'build.target-dir = "{name}"')
                compare()

    @real_cargo
    def test_real_cargo_resolves_configuration_files_by_component(self):
        self.configure("ws/Cargo.toml", '[workspace]\nmembers = ["member"]\n')
        self.configure("ws/member/Cargo.toml", '[package]\nname = "member"\n')
        self.configure("ws/member/src/lib.rs", "")
        content = 'build.target-dir = "out"'
        for path in (
            "ws/extra.toml",
            "ws/member/extra.toml",
            "ws/member/sub/extra.toml",
            "ws/member/home/config.toml",
            "ws/member/config.toml",
            "elsewhere/extra.toml",
            "elsewhere/directory/extra.toml",
        ):
            self.configure(path, content)
        member = self.workspace / "member"
        (member / "link").symlink_to(self.root / "elsewhere/directory")

        def compare(expected, *leading, cwd=member, **values):
            environment = self.environment(**values)
            with self.subTest(leading=leading, values=values):
                metadata = subprocess.run(
                    [
                        *(CARGO, *leading, "metadata", "--no-deps", "--offline"),
                        *("--format-version", "1"),
                    ],
                    cwd=cwd,
                    env=environment,
                    capture_output=True,
                    text=True,
                    check=True,
                ).stdout
                command = shim.Command([*leading, "build"])
                directory = os.path.realpath(cwd / (command.directory or "."))
                selected = shim.configured_target(command, directory, environment)
                # Not normalized: `..` may follow a symlink.
                self.assertEqual(selected, json.loads(metadata)["target_directory"])
                self.assertEqual(selected, str(expected))

        for path, base in (
            ("extra.toml", self.workspace),
            ("./extra.toml", self.workspace),
            (".//./extra.toml", self.workspace),
            (f"{member}/./extra.toml", self.workspace),
            ("sub/extra.toml", member),
            ("sub/./extra.toml", member),
            ("sub/../extra.toml", member / "sub"),
            ("../extra.toml", member),
            ("./../extra.toml", member),
            ("link/../extra.toml", member / "link"),
        ):
            compare(base / "out", "--config", path)
        # The home's own components count too, after -C.
        for home, base in ((".", self.workspace), ("./home", member)):
            compare(base / "out", CARGO_HOME=home)
            compare(
                base / "out",
                *("-Zunstable-options", "-C", "member"),
                cwd=self.workspace,
                CARGO_HOME=home,
            )

    @unittest.skipIf(NEXTEST is None, "no Nextest")
    @real_cargo
    def test_nextest_ignores_configuration_in_front_of_it(self):
        self.configure("ws/Cargo.toml", '[package]\nname = "ws"\nedition = "2021"\n')
        # Failing before linking still shows the target, and needs no linker.
        self.configure("ws/src/lib.rs", 'compile_error!("compiled");\n')
        (self.workspace / "Cargo.lock").unlink()
        self.specify(nextest=NEXTEST)
        for command in ("list", "run"):
            result = self.shim(
                *("--config", 'build.target-dir="out"', "nextest", command),
                status=101,
                CARGO_DYNDRV_REAL_CARGO=CARGO,
                PATH=os.environ["PATH"],
            )
            self.assertIn("error: compiled", result.stderr)
            self.assertFalse((self.workspace / "out").exists())
            self.assertTrue((self.workspace / "target").is_dir())
            self.assertEqual(self.calls("worker"), [])

    @real_cargo
    def test_real_cargo_reports_misplaced_options_itself(self):
        self.configure("ws/Cargo.toml", '[workspace]\nmembers = ["member"]\n')
        self.configure("ws/member/Cargo.toml", '[package]\nname = "member"\n')
        self.configure("ws/member/src/lib.rs", "")
        self.specify(nextest="/nextest")
        cases = [
            (["--manifest-path", "Cargo.toml", "build"], "'--manifest-path'"),
            (["-Zunstable-options", "-C", ".", "build", "-C", "."], "'-C'"),
        ]
        if NEXTEST is not None:
            cases.append((["nextest", "--locked", "run"], "'--locked'"))
        path = os.pathsep.join(
            os.path.dirname(program) for program in (CARGO, NEXTEST) if program
        )
        for arguments, option in cases:
            with self.subTest(arguments=arguments):
                environment = {"CARGO_DYNDRV_REAL_CARGO": CARGO, "PATH": path}
                expected = subprocess.run(
                    [CARGO, *arguments],
                    cwd=self.workspace,
                    env=self.environment(**environment),
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertIn(f"unexpected argument {option}", expected.stderr)
                result = self.shim(
                    *arguments, status=expected.returncode, **environment
                )
                self.assertEqual(result.stderr, expected.stderr)
                self.assertEqual(self.calls("worker"), [])


class SessionConfigurationTests(ShimTestCase):
    """Sessions only see configuration in the workspace root and Cargo's home."""

    def configure(self, directory, name="config.toml"):
        path = directory / ".cargo" / name
        path.parent.mkdir(exist_ok=True)
        path.write_text("build.jobs = 1\n")
        return path

    def test_the_workspace_root_and_cargo_home_are_routed(self):
        self.configure(self.workspace)
        self.configure(self.home)
        for cwd in (self.workspace, self.workspace / "member/src"):
            self.assertEqual(self.routed("build", cwd=cwd)[0], "build")
        # Cargo's home may be above the workspace.
        self.configure(self.root)
        home = str(self.root / ".cargo")
        self.assertEqual(self.routed("build", CARGO_HOME=home)[0], "build")
        self.assert_delegated("build", located=True)

    def test_configuration_a_session_would_lose(self):
        source = self.workspace / "member/src"
        for directory in (source, source.parent, self.root):
            for name in ("config", "config.toml"):
                with self.subTest(directory=directory, name=name):
                    path = self.configure(directory, name)
                    for command in ("build", "check", "test", "run", "clippy"):
                        self.assert_delegated(command, cwd=source, located=True)
                    self.assert_delegated("-C", str(source), "build", located=True)
                    # The other commands do not compile.
                    for command, action in shim.WORKER_COMMANDS.items():
                        self.assertEqual(self.routed(command, cwd=source)[0], action)
                    # Only the caller's directory matters, as for Cargo.
                    member = ["--manifest-path", "member/Cargo.toml"]
                    if directory != self.root:
                        self.assertEqual(self.routed("build", *member)[0], "build")
                    path.unlink()

    def test_nothing_is_generated_before_delegating(self):
        self.configure(self.workspace / "member")
        (self.workspace / "Cargo.lock").unlink()
        self.assert_delegated("build", cwd=self.workspace / "member", located=True)
        self.assertFalse((self.workspace / "Cargo.lock").exists())

    def test_configuration_a_session_would_add(self):
        self.configure(self.workspace)
        manifest = ["--manifest-path", str(self.workspace / "Cargo.toml")]
        self.assert_delegated("build", *manifest, cwd=self.home, located=True)

    def test_nix_mode_keeps_configuration_above_the_workspace(self):
        nix = {"CARGO_DYNDRV_MODE": "nix"}
        self.configure(self.root)
        self.assertEqual(self.routed("build", **nix)[0], "build")
        self.configure(self.workspace / "member")
        member = self.workspace / "member"
        self.assert_delegated("build", cwd=member, located=True, **nix)


AUTO = {"CARGO_DYNDRV_AUTO_PROMOTE": "1"}


class AutoPromoteTests(ShimTestCase):
    def promotions(self):
        path = self.root / "promoted"
        return len(path.read_text()) if path.exists() else 0

    def idle(self):
        """No promoter holds the lock, so none can still be working."""
        with (self.state / "auto-promote.lock").open("a") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                return False
        return True

    @contextlib.contextmanager
    def gate(self):
        (self.root / "gate").touch()
        try:
            yield
        finally:
            (self.root / "gate").unlink(missing_ok=True)

    def test_foreground_returns_while_the_promoter_runs_detached(self):
        with self.gate():
            # Captured output also proves the promoter holds no caller pipe.
            self.shim("build", **AUTO)
            self.wait_for((self.root / "promoting").exists, "promoter did not start")
            self.assertEqual(self.promotions(), 0)
        self.wait_for(lambda: self.promotions() == 1, "promotion did not finish")
        self.wait_for(self.idle, "promoter did not exit")
        promote = self.calls("worker")[-1]
        self.assertEqual(
            promote["argv"][-5:], ["--mode", "hybrid", "--action", "promote", "--"]
        )
        self.assertEqual(promote["env"]["CARGO_DYNDRV_IN_WORKER"], "1")
        self.assertEqual(promote["env"]["CARGO_DYNDRV_STATE"], str(self.state))
        self.assertIn("status 0", (self.state / "auto-promote.log").read_text())

    def test_commands_that_must_not_promote(self):
        for arguments, status, environment in (
            (["build"], 0, {}),
            (["build"], 0, {"CARGO_DYNDRV_AUTO_PROMOTE": "0"}),
            (["build"], 0, AUTO | {"CARGO_DYNDRV_MODE": "nix"}),
            (["build"], 3, AUTO),
            (["dyndrv-clean"], 0, AUTO),
            (["metadata"], 0, AUTO),
        ):
            with self.subTest(arguments=arguments, environment=environment):
                (self.root / "worker-status").write_text(str(status))
                self.shim(*arguments, status=status, **environment)
                # The log is opened synchronously before a promoter is spawned.
                self.assertFalse((self.state / "auto-promote.log").exists())

    def test_rapid_commands_share_one_promoter_and_one_more_pass(self):
        with self.gate():
            self.shim("build", **AUTO)
            self.wait_for((self.root / "promoting").exists, "promoter did not start")
            for _ in range(4):
                self.shim("build", **AUTO)
            self.wait_for(
                (self.state / "auto-promote.pending").exists, "no pending request"
            )
            promotes = [c for c in self.calls("worker") if "promote" in c["argv"]]
            self.assertEqual(len(promotes), 1)
        self.wait_for(lambda: self.promotions() >= 2, "pending request was dropped")
        self.wait_for(self.idle, "promoter did not exit")
        self.assertLessEqual(self.promotions(), shim.MAX_PROMOTE_PASSES)
        self.assertFalse((self.state / "auto-promote.pending").exists())

    def promote_with(self, promote):
        self.state.mkdir(exist_ok=True)
        return shim.auto_promote("b", "w", str(self.state), promote)

    def test_passes_are_bounded_and_keep_the_last_request(self):
        passes = []

        def promote(*_):
            passes.append(1)
            (self.state / "auto-promote.pending").touch()
            return 0

        self.promote_with(promote)
        self.assertEqual(len(passes), shim.MAX_PROMOTE_PASSES)
        self.assertTrue((self.state / "auto-promote.pending").exists())
        self.assertTrue(self.idle())

    def test_a_request_between_the_last_check_and_unlock_is_served(self):
        passes = []
        real_flock = fcntl.flock

        def flock(descriptor, operation):
            if operation == fcntl.LOCK_UN and len(passes) == 1:
                (self.state / "auto-promote.pending").touch()
            return real_flock(descriptor, operation)

        with mock.patch.object(fcntl, "flock", flock):
            self.promote_with(lambda *_: passes.append(1) or 0)
        self.assertEqual(len(passes), 2)

    def test_a_locked_out_promoter_marks_and_exits(self):
        self.state.mkdir()
        with (self.state / "auto-promote.lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            self.assertEqual(self.promote_with(self.fail), 0)
        self.assertTrue((self.state / "auto-promote.pending").exists())

    def spool(self):
        (self.state / "spool").mkdir(parents=True, exist_ok=True)
        record = self.state / "spool/unit.json"
        record.touch()
        return record

    def test_a_manual_promotion_is_waited_for(self):
        record = self.spool()
        with (self.state / "promote.lock").open("a") as manual:
            fcntl.flock(manual, fcntl.LOCK_EX)
            self.shim("build", **AUTO)
            self.wait_for(lambda: not self.idle(), "promoter did not start")
            time.sleep(0.5)
            self.assertFalse(self.idle(), "the promoter did not wait")
            self.assertEqual(len(self.calls("worker")), 1)
            self.assertTrue(record.exists())
        self.wait_for(lambda: self.promotions() == 1, "the request was dropped")
        self.wait_for(self.idle, "promoter did not exit")
        self.assertFalse(record.exists())
        self.assertFalse((self.root / "contended").exists())
        self.assertFalse((self.state / "auto-promote.pending").exists())

    def test_a_pass_that_lost_the_drivers_lock_is_repeated(self):
        record = self.spool()
        passes = []

        def promote(*_):
            passes.append(1)
            if len(passes) == 2:
                record.unlink()
            return 0

        self.promote_with(promote)
        self.assertEqual(len(passes), 2)
        self.assertFalse((self.state / "auto-promote.pending").exists())
        self.spool()
        passes.clear()
        # Units that a pass reports as failed are not retried immediately.
        self.promote_with(lambda *_: passes.append(1) or 1)
        self.assertEqual(len(passes), 1)
        # Units still left at the pass limit are the next promoter's.
        self.promote_with(lambda *_: 0)
        self.assertTrue((self.state / "auto-promote.pending").exists())

    def test_waiting_for_a_manual_promotion_is_bounded(self):
        self.state.mkdir()
        with (self.state / "promote.lock").open("a") as manual:
            fcntl.flock(manual, fcntl.LOCK_EX)
            with mock.patch.object(shim, "PROMOTE_LOCK_SECONDS", 0):
                self.assertEqual(self.promote_with(self.fail), 1)
        self.assertTrue((self.state / "auto-promote.pending").exists())
        self.assertTrue(self.idle())

    def test_spawn_failure_warns_once_and_preserves_success(self):
        self.state.write_text("not a directory")
        result = self.shim("build", **AUTO)
        (warning,) = result.stderr.splitlines()
        self.assertIn("warning: cargo-dyndrv auto-promote:", warning)

    def test_termination_reaches_the_worker(self):
        (self.root / "wait").touch()
        process = subprocess.Popen(
            [sys.executable, "-IS", str(REPOSITORY / "worker/shim.py"), "build"],
            cwd=self.workspace,
            env=self.environment(**AUTO),
        )
        try:
            self.wait_for((self.root / "waiting").exists, "worker did not start")
            process.send_signal(signal.SIGTERM)
            self.assertEqual(process.wait(timeout=20), 42)
        finally:
            process.kill()
            process.wait()


if __name__ == "__main__":
    unittest.main()
