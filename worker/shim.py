#!/usr/bin/env python3
"""Drop-in `cargo`: compile through cargo-dyndrv-worker, delegate everything else.

Only the standard library is used, and modules that pass-through commands do not
need are imported lazily: `cargo metadata` should cost little more than Cargo.
"""

import os
import re
import stat
import sys

TRUTHY = {"1", "true", "yes", "on"}
FALSY = {"0", "false", "no", "off"}
SHIM_NAME = "cargo-dyndrv-shim"
INTERNAL_AUTO_PROMOTE = "--internal-auto-promote"
COMMON_CACHE = "/common/build-cache"
SPLIT_TEMPLATE = "/{workspace-path-hash}"
MAX_PROMOTE_PASSES = 3
PROMOTE_LOCK_SECONDS = 600
MAX_LOG_BYTES = 1 << 20

ACTIONS = {
    "build": "build",
    "b": "build",
    "check": "check",
    "c": "check",
    "test": "test",
    "t": "test",
    "run": "run",
    "r": "run",
    "bench": "bench",
    "clippy": "clippy",
}
WORKER_COMMANDS = {
    "dyndrv-promote": "promote",
    "dyndrv-clean": "clean",
    "dyndrv-audit": "audit",
}
# Cargo runs these as separate programs.
EXTERNAL_COMMANDS = {"clippy", "nextest"}
# Other Nextest commands (show-config, self, archive, ...) do not compile
# through the worker's `nextest <command> --config ...` argument contract.
NEXTEST_COMMANDS = {"run", "r", "list"}

# Options that Cargo 1.97 accepts both in front of a command and after it. Only in
# front it also takes -C, and only after it --manifest-path.
GLOBAL_FLAGS = {"--verbose", "--quiet", "--offline", "--frozen", "--locked"}
GLOBAL_LONG_VALUES = {"--color", "--config"}

# Options that Nextest accepts between `nextest` and its command.
NEXTEST_FLAGS = {"-v", "--verbose"}
NEXTEST_VALUES = {"--color", "--manifest-path"}

# Options of the Cargo commands in ACTIONS, as Cargo 1.97 parses them.
CARGO_FLAGS = GLOBAL_FLAGS | {
    "--all-features",
    "--help",
    "--ignore-rust-version",
    "--keep-going",
    "--no-default-features",
    "--release",
    "--timings",
    "--unit-graph",
}
# These consume the next argument only if it does not look like an option.
CARGO_OPTIONAL_VALUES = {
    "--bench",
    "--bin",
    "--example",
    "--package",
    "--target",
    "--test",
}
CARGO_VALUES = CARGO_OPTIONAL_VALUES | {
    "--artifact-dir",
    "--color",
    "--config",
    "--exclude",
    "--features",
    "--jobs",
    "--manifest-path",
    "--message-format",
    "--profile",
    "--target-dir",
    "-Z",
}
# `cargo run` rejects the options that select other kinds of targets.
RUN_OPTIONS = (CARGO_FLAGS | CARGO_VALUES) - {
    "--artifact-dir",
    "--bench",
    "--exclude",
    "--test",
}
CARGO_SHORT = {
    "F": "--features",
    "Z": "-Z",
    "h": "--help",
    "j": "--jobs",
    "m": "--manifest-path",
    "p": "--package",
    "q": "--quiet",
    "r": "--release",
    "v": "--verbose",
}


class Unroutable(Exception):
    """The arguments are for real Cargo to interpret or reject."""


class AmbiguousConfiguration(Exception):
    """Cargo configuration that only Cargo itself can interpret."""


class UnsafeTarget(Exception):
    """A target directory that names another directory through a symlink."""


def truthy(value):
    return (value or "").strip().lower() in TRUTHY


def falsy(value):
    return (value or "").strip().lower() in FALSY


def is_shim(path):
    return os.path.basename(os.path.realpath(path)) in {SHIM_NAME, "shim.py"}


def executable(path):
    return bool(path) and os.path.isfile(path) and os.access(path, os.X_OK)


def bootstrap_directory(environment):
    bootstrap = environment.get("CARGO_DYNDRV_BOOTSTRAP")
    if bootstrap and os.path.isfile(os.path.join(bootstrap, "environment.json")):
        return os.path.abspath(bootstrap)
    return None


def bypassed(environment):
    return (
        truthy(environment.get("CARGO_DYNDRV_IN_WORKER"))
        or "CARGO_DYNDRV_HYBRID_SESSION" in environment
        or truthy(environment.get("CARGO_DYNDRV_DISABLE"))
        or falsy(environment.get("CARGO_DYNDRV_SHIM"))
        or bootstrap_directory(environment) is None
    )


def load_spec(bootstrap):
    import json

    with open(os.path.join(bootstrap, "environment.json"), "rb") as stream:
        return json.load(stream)


def real_cargo(environment):
    """Find a Cargo that is not this shim, so delegation can never recurse."""
    candidate = environment.get("CARGO_DYNDRV_REAL_CARGO")
    if executable(candidate) and not is_shim(candidate):
        return candidate
    if bootstrap := bootstrap_directory(environment):
        try:
            candidate = load_spec(bootstrap).get("cargo")
        except (OSError, ValueError):
            candidate = None
        if executable(candidate) and not is_shim(candidate):
            return candidate
    for directory in environment.get("PATH", os.defpath).split(os.pathsep):
        candidate = os.path.join(directory or ".", "cargo")
        if executable(candidate) and not is_shim(candidate):
            return candidate
    raise RuntimeError("no real cargo found; set CARGO_DYNDRV_REAL_CARGO to its path")


def exec_real(arguments):
    cargo = real_cargo(os.environ)
    os.execv(cargo, [cargo, *arguments])


class Leading:
    """Cargo's global options in front of a subcommand."""

    def __init__(self, arguments):
        self.options = []
        self.directory = None
        self.rest = []
        remaining = iter(arguments)
        for argument in remaining:
            if not argument.startswith("-"):
                self.rest = [argument, *remaining]
                return
            name, equals, value = argument.partition("=")
            if argument in GLOBAL_FLAGS or re.fullmatch(r"-[vq]+", argument):
                self.options.append(argument)
            elif name in GLOBAL_LONG_VALUES:
                if not equals:
                    value = next(remaining, None)
                if value is None:
                    raise Unroutable
                self.options.extend([name, value])
            elif argument[:2] in {"-C", "-Z"}:
                value = argument[2:].removeprefix("=") or next(remaining, None)
                if not value:
                    raise Unroutable
                if argument[1] == "C":
                    if self.directory is not None:
                        raise Unroutable  # Cargo rejects the repetition.
                    self.directory = value
                else:
                    self.options.extend(["-Z", value])
            else:
                # Includes --version, --help, --list, --explain, `--` and options
                # that Cargo only accepts after the command.
                raise Unroutable


class NextestLeading:
    """Nextest's options in front of its command, which differ from Cargo's."""

    def __init__(self, arguments):
        self.options = []
        self.manifest = None
        self.rest = []
        remaining = iter(arguments)
        for argument in remaining:
            if not argument.startswith("-"):
                self.rest = [argument, *remaining]
                return
            if argument in NEXTEST_FLAGS:
                self.options.append(argument)
                continue
            name, equals, value = argument.partition("=")
            if name not in NEXTEST_VALUES:
                raise Unroutable
            if not equals:
                value = next(remaining, None)
            if value is None:
                raise Unroutable
            if name == "--color":
                self.options.extend([name, value])
            elif self.manifest is None:
                self.manifest = value
            else:
                raise Unroutable  # Nextest rejects the repetition.


def split_option(argument):
    """The flags bundled before an option, its long name and any attached value.

    `-rm=x` is `-r` with `--manifest-path x`. Unknown options keep their spelling.
    """
    if argument.startswith("--"):
        name, equals, value = argument.partition("=")
        return "", name, value if equals else None
    for index, letter in enumerate(argument[1:], 1):
        if letter == "C":
            return "", "-C", None
        name = CARGO_SHORT.get(letter)
        if name is None:
            return "", argument, None
        if name in CARGO_VALUES:
            bundled = argument[:index] if index > 1 else ""
            attached = argument[index + 1 :]
            return bundled, name, attached.removeprefix("=") if attached else None
        if name == "--help":
            break
    return "", name, None


class Command:
    """A command for the worker, with leading global options separated."""

    def __init__(self, arguments, *, nextest=False):
        # An explicit rustup toolchain cannot be honored by the immutable
        # bootstrap; real Cargo (or its rustup proxy) decides what it means.
        if arguments and arguments[0].startswith("+"):
            raise Unroutable
        leading = Leading(arguments)
        if not leading.rest:
            raise Unroutable
        self.name, *self.rest = leading.rest
        self.directory = leading.directory
        self.manifest = None
        self.options = leading.options
        self.words = [self.name]
        self.compiles = True
        if self.name in EXTERNAL_COMMANDS and "--config" in leading.options:
            # Cargo keeps this from external commands, whose inner Cargo decides
            # where to build. Only options after the command describe that.
            raise Unroutable
        if self.name in ACTIONS:
            self.action = ACTIONS[self.name]
        elif self.name in WORKER_COMMANDS:
            self.action = WORKER_COMMANDS[self.name]
            self.compiles = False
        elif self.name == "nextest" and nextest:
            inner = NextestLeading(self.rest)
            if not inner.rest or inner.rest[0] not in NEXTEST_COMMANDS:
                raise Unroutable
            self.words.append(inner.rest[0])
            self.rest = inner.rest[1:]
            self.options += inner.options
            self.manifest = inner.manifest
            if not self._nextest_accepts_options():
                raise Unroutable
            self.action = "test"
        else:
            raise Unroutable
        if self.name in ACTIONS:
            self._normalize_cargo_arguments()
            return
        if self.compiles and any(
            argument in {"-h", "--help"} or argument.startswith("-C")
            for argument in self.own_arguments()
        ):
            raise Unroutable
        self._normalize_paths()

    def own_arguments(self):
        """Arguments for Cargo itself, excluding those after `--`."""
        end = self.rest.index("--") if "--" in self.rest else len(self.rest)
        return self.rest[:end]

    def _nextest_accepts_options(self):
        """Whether options before `nextest run` may follow it instead.

        Cargo consumes its own global options and never shows them to Nextest,
        which knows no --quiet and rejects any repeated flag, such as -vv.
        """
        seen = set()
        own = self.own_arguments()
        given = {argument.split("=", 1)[0] for argument in own}
        if any(re.fullmatch(r"-v+", argument) for argument in own):
            given.add("--verbose")
        remaining = iter(self.options)
        for option in remaining:
            if option == "-Z":
                next(remaining)  # This may be repeated.
                continue
            if option == "--color":
                next(remaining)
            elif option == "-v":
                option = "--verbose"
            elif option not in GLOBAL_FLAGS - {"--quiet"}:
                return False
            if option in seen | given:
                return False
            seen.add(option)
        return True

    def _normalize_cargo_arguments(self):
        """Separate Cargo's own options from the program's arguments.

        The first positional argument of `cargo run` ends Cargo's options even
        without `--`. Inserting it there means the same to Cargo and stops every
        later reader, here and in the worker, from taking the program's options
        for Cargo's. Also takes out --manifest-path, which is always reinserted.
        """
        running = self.action == "run"
        kept = []
        rest = self.rest
        while rest and rest[0] != "--":
            argument, *following = rest
            if argument == "-" or not argument.startswith("-"):
                if running:
                    rest = ["--", *rest]
                    break
                kept.append(argument)
                rest = following
                continue
            bundled, name, value = split_option(argument)
            words = [argument]
            # Cargo rejects -C here. An unknown option may or may not consume the
            # next argument.
            if name in {"--help", "-C"} or (running and name not in RUN_OPTIONS):
                raise Unroutable
            if name in CARGO_VALUES and value is None:
                upcoming = following[0] if following else "--"
                if upcoming != "--" and (
                    name == "--jobs"  # May be negative.
                    or upcoming == "-"
                    or not upcoming.startswith("-")
                ):
                    value, *following = following
                    words.append(value)
                elif name not in CARGO_OPTIONAL_VALUES:
                    raise Unroutable
            if name == "--manifest-path":
                if self.manifest is not None:
                    raise Unroutable  # Cargo rejects the repetition.
                self.manifest = value
                words = [bundled] if bundled else []
            kept += words
            rest = following
        self.rest = kept + rest

    def _normalize_paths(self):
        """Take --manifest-path out of the arguments; it is always reinserted.

        It overrides one between `nextest` and its command.
        """
        found = False
        own = self.own_arguments()
        tail = self.rest[len(own) :]
        kept = []
        remaining = iter(own)
        for argument in remaining:
            name, equals, value = argument.partition("=")
            if name != "--manifest-path":
                kept.append(argument)
                continue
            if not equals:
                value = next(remaining, None)
            if found or value is None:
                raise Unroutable
            found = True
            self.manifest = value
        self.rest = kept + tail

    def flags(self):
        return [*self.options, *self.own_arguments()]

    def has(self, *names):
        return any(argument.split("=", 1)[0] in names for argument in self.flags())

    def unsupported_arguments(self):
        """Arguments a dyndrv-* command would otherwise silently ignore."""
        unsupported = []
        remaining = iter(self.rest)
        for argument in remaining:
            if self.action == "clean" and argument == "--target-dir":
                next(remaining, None)
            elif self.action != "clean" or not argument.startswith("--target-dir="):
                unsupported.append(argument)
        return unsupported

    def clean_target_error(self, mode):
        """Why `dyndrv-clean` cannot honor its --target-dir, or None."""
        remaining = iter(self.rest)
        for argument in remaining:
            name, equals, value = argument.partition("=")
            if name != "--target-dir":
                continue
            if not equals:
                value = next(remaining, "")
            if not value or value.startswith("--"):
                return "--target-dir needs a value"
            if mode != "hybrid":
                return (
                    f"--target-dir is not supported in {mode} mode, which only "
                    "deletes the worker's own target for this workspace"
                )
        return None

    def explicit_target(self):
        """The value of --target-dir, or None."""
        remaining = iter(self.own_arguments())
        for argument in remaining:
            if argument == "--target-dir":
                return next(remaining, None)
            if argument.startswith("--target-dir="):
                return argument.split("=", 1)[1]
        return None

    def resolution_options(self):
        """Options that change how Cargo resolves dependencies."""
        result = []
        remaining = iter(self.flags())
        for argument in remaining:
            if argument in {"--config", "-Z"}:
                result += [argument, next(remaining, "")]
            elif argument == "--offline" or argument.startswith(("--config=", "-Z")):
                result.append(argument)
        return result

    def configurations(self):
        """Values of every --config option, in command order."""
        remaining = iter(self.flags())
        for argument in remaining:
            if argument == "--config":
                yield next(remaining, "")
            elif argument.startswith("--config="):
                yield argument.split("=", 1)[1]

    def worker_arguments(self, injected):
        if not self.compiles:
            return [*injected, *self.rest]
        options = self._absolute_configurations(self.options)
        own = self.own_arguments()
        tail = self.rest[len(own) :]
        own = self._absolute_configurations(own)
        if self.name == "nextest":
            # The worker recognizes Nextest by its first argument and inserts
            # its own options after the second.
            return [*self.words, *injected, *options, *own, *tail]
        return [*options, *self.words, *injected, *own, *tail]

    @staticmethod
    def _absolute_configurations(arguments):
        # The session starts in the workspace root, not in the caller's cwd.
        result = []
        remaining = iter(arguments)
        for argument in remaining:
            name, equals, value = argument.partition("=")
            if name != "--config":
                result.append(argument)
                continue
            if not equals:
                value = next(remaining, "")
            if os.path.isfile(value):
                # Not normalized: `..` matters to configuration_base().
                value = os.path.join(os.getcwd(), value)
            result.extend(["--config", value])
        return result


def locate_workspace(cargo, command):
    """Return the canonical workspace root, or None outside a workspace."""
    import subprocess

    arguments = [cargo, *command.options]
    if command.directory is not None:
        arguments += ["-C", command.directory]
    arguments += ["locate-project", "--workspace", "--message-format", "plain"]
    if command.manifest is not None:
        arguments += ["--manifest-path", command.manifest]
    result = subprocess.run(
        arguments,
        env=os.environ | {"CARGO_DYNDRV_IN_WORKER": "1"},
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        check=False,
    )
    manifest = os.fsdecode(result.stdout).rstrip("\n")
    if result.returncode or not os.path.isabs(manifest):
        return None
    return os.path.realpath(os.path.dirname(manifest))


def selected_manifest(command, workspace):
    """The manifest that selects the caller's package, if not the root's.

    Sessions start in the workspace root. Naming the manifest keeps Cargo's
    default package selection for commands started in a member directory.
    """
    if command.manifest is not None:
        directory, name = os.path.split(os.path.abspath(command.manifest))
        return os.path.join(os.path.realpath(directory), name)
    directory = os.path.realpath(os.getcwd())
    while directory != workspace:
        manifest = os.path.join(directory, "Cargo.toml")
        if os.path.isfile(manifest):
            return manifest
        parent = os.path.dirname(directory)
        if parent == directory:
            break
        directory = parent
    return None


def configuration_base(path):
    """What Cargo resolves the relative paths in the configuration file `path` to.

    That is two components up, as if every file were in a `.cargo` directory.
    Like Rust's, these components never include `.`, but do include `..`.
    """
    from pathlib import PurePosixPath

    return str(PurePosixPath(path).parent.parent)


def cargo_home(directory, environment):
    home = environment.get("CARGO_HOME") or os.path.join(
        environment.get("HOME") or os.path.expanduser("~"), ".cargo"
    )
    return os.path.join(directory, home)


def configuration_directories(directory, environment):
    """Where Cargo, started in `directory`, looks for configuration, in order."""
    home = cargo_home(directory, environment)
    directories = []
    while True:
        directories.append(os.path.join(directory, ".cargo"))
        parent = os.path.dirname(directory)
        if parent == directory:
            break
        directory = parent
    # Cargo's home may be one of them, and is then read in that place only.
    if os.path.realpath(home) not in map(os.path.realpath, directories):
        directories.append(home)
    return directories


def configuration_file(directory):
    # Cargo prefers its legacy filename when both exist.
    for name in ("config", "config.toml"):
        path = os.path.join(directory, name)
        if os.path.lexists(path):
            return path
    return None


def session_changes_configuration(directory, workspace, environment, mode):
    """Whether a session would not read the files Cargo reads in `directory`.

    Sessions start in the workspace root, mounted elsewhere: they see its own
    configuration and Cargo's home. In `nix` mode the worker adds the files above
    the workspace.
    """

    def files(directories):
        return [
            os.path.realpath(path)
            for path in map(configuration_file, directories)
            if path is not None
        ]

    session = configuration_directories(workspace, environment)
    if mode == "hybrid":
        home = os.path.realpath(cargo_home(workspace, environment))
        session = [
            path
            for path in session
            if path == os.path.join(workspace, ".cargo")
            or os.path.realpath(path) == home
        ]
    return files(configuration_directories(directory, environment)) != files(session)


def configured(command, directory, environment, key):
    """Cargo's `build.<key>` and the directory it is relative to.

    Follows Cargo's precedence: the last --config, the environment, then
    configuration files. Anything else, such as `include`, is ambiguous: the
    driver does not interpret it, and guessing could clean the wrong directory.
    """
    if environment.get("CARGO_INCLUDE"):
        raise AmbiguousConfiguration("CARGO_INCLUDE is set")

    def setting(content, source):
        import tomllib

        try:
            document = tomllib.loads(content)
        except ValueError as error:
            raise AmbiguousConfiguration(f"cannot parse {source}: {error}") from None
        if "include" in document:
            raise AmbiguousConfiguration(f"{source} includes other configuration")
        build = document.get("build", {})
        value = build.get(key) if isinstance(build, dict) else build
        if value is not None and not isinstance(value, str):
            raise AmbiguousConfiguration(f"invalid build.{key} in {source}")
        return value

    def file_setting(path):
        try:
            with open(path, encoding="utf-8") as stream:
                content = stream.read()
        except (OSError, ValueError) as error:
            raise AmbiguousConfiguration(f"cannot read {path}: {error}") from None
        return setting(content, path), configuration_base(path)

    for argument in reversed(list(command.configurations())):
        path = os.path.join(directory, argument)
        if argument and os.path.exists(path):
            value, base = file_setting(path)
        else:
            source = f"--config {argument!r}"
            # Cargo accepts a single dotted key.
            if (
                not argument.strip()
                or "\n" in argument
                or argument.lstrip().startswith("[")
            ):
                raise AmbiguousConfiguration(f"cannot parse {source}")
            value, base = setting(argument, source), directory
        if value is not None:
            return value, base
    variable = "CARGO_BUILD_" + key.upper().replace("-", "_")
    if variable in environment:
        return environment[variable], directory
    for candidate in configuration_directories(directory, environment):
        if path := configuration_file(candidate):
            value, base = file_setting(path)
            if value is not None:
                return value, base
    return None, directory


def split_build_directory(command, directory, environment):
    """Whether Cargo's build-dir is an external per-workspace template."""
    value, _ = configured(command, directory, environment, "build-dir")
    return value is not None and value.endswith(SPLIT_TEMPLATE)


def configured_target(command, directory, environment):
    """The target Cargo selects without --target-dir, or None for its default."""
    # Cargo prefers this variable even to --config.
    value, base = environment.get("CARGO_TARGET_DIR"), directory
    if value is None:
        value, base = configured(command, directory, environment, "target-dir")
    if value is None:
        return None
    if not value:
        raise AmbiguousConfiguration("the target directory is an empty string")
    return os.path.join(base, value)


def canonical_target(target):
    """The absolute path of `target`, refusing symlinks anywhere in it.

    The driver only accepts canonical targets, because `hybrid-clean` deletes
    them recursively. Resolving a link here would defeat that check and delete
    whatever the link points to.
    """
    resolved = os.path.realpath(target)
    if os.path.islink(target) or resolved != os.path.normpath(target):
        raise UnsafeTarget(
            f"refusing target directory {target}: it is or passes through a symbolic "
            f"link to {resolved}; name the real directory with CARGO_TARGET_DIR or "
            "--target-dir if cargo-dyndrv may own, and delete, its contents"
        )
    return resolved


def state_directory(environment):
    if state := environment.get("CARGO_DYNDRV_STATE"):
        return os.path.abspath(state)
    import pwd

    user = os.geteuid()
    try:
        common = os.path.join(COMMON_CACHE, pwd.getpwuid(user).pw_name)
        info = os.lstat(common)
        if (
            stat.S_ISDIR(info.st_mode)
            and info.st_uid == user
            and os.access(common, os.W_OK | os.X_OK)
        ):
            return os.path.join(common, "cargo-dyndrv")
    except (KeyError, OSError):
        pass
    base = environment.get("XDG_STATE_HOME") or os.path.expanduser("~/.local/state")
    return os.path.abspath(os.path.join(base, "cargo-dyndrv"))


def worker_executable(bootstrap, spec):
    worker = spec.get("worker")
    if executable(worker):
        return worker
    return os.path.join(bootstrap, "tools/bin/cargo-dyndrv-worker")


def ensure_lockfile(cargo, command, workspace):
    """Create a missing lockfile as Cargo would; the worker vendors from it.

    Registries and patches may come from the caller's --config, -Z or directory.
    """
    if os.path.lexists(os.path.join(workspace, "Cargo.lock")):
        return 0
    if command.has("--locked", "--frozen"):
        raise Unroutable
    import subprocess

    return subprocess.run(
        [
            cargo,
            *command.resolution_options(),
            *(["-C", command.directory] if command.directory is not None else []),
            "generate-lockfile",
            "--manifest-path",
            os.path.join(workspace, "Cargo.toml"),
        ],
        env=os.environ | {"CARGO_DYNDRV_IN_WORKER": "1"},
        check=False,
    ).returncode


def run_foreground(command, environment):
    """Run the worker as a transparent child and return its exit code."""
    import signal
    import subprocess

    child = None

    def forward(signum, _frame):
        if child is not None:
            child.send_signal(signum)

    # The terminal already delivers these to the whole foreground group.
    # Handlers, unlike SIG_IGN, are not inherited across the child's exec.
    for signum in (signal.SIGINT, signal.SIGQUIT):
        signal.signal(signum, lambda *_: None)
    for signum in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(signum, forward)
    child = subprocess.Popen(command, env=environment)
    status = child.wait()
    return status if status >= 0 else 128 - status


def private_open(path, flags):
    return os.open(path, flags | os.O_CREAT | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600)


def spawn_auto_promote(bootstrap, workspace, state, environment):
    """Start a detached promoter; failures never affect the finished command."""
    try:
        import subprocess

        os.makedirs(state, mode=0o700, exist_ok=True)
        log = private_open(
            os.path.join(state, "auto-promote.log"), os.O_WRONLY | os.O_APPEND
        )
        try:
            subprocess.Popen(
                [
                    sys.executable,
                    "-IS",
                    os.path.abspath(__file__),
                    INTERNAL_AUTO_PROMOTE,
                    bootstrap,
                    workspace,
                    state,
                ],
                env=environment,
                cwd=state,
                stdin=subprocess.DEVNULL,
                stdout=log,
                stderr=log,
                start_new_session=True,
            )
        finally:
            os.close(log)
    except Exception as error:  # noqa: BLE001 - the user's command succeeded
        print(f"warning: cargo-dyndrv auto-promote: {error}", file=sys.stderr)


def promote_once(bootstrap, workspace, state):
    import subprocess
    import time

    started = time.strftime("%Y-%m-%dT%H:%M:%S%z")
    print(f"[{started}] promoting for {workspace}", flush=True)
    status = subprocess.run(
        [
            worker_executable(bootstrap, load_spec(bootstrap)),
            "--bootstrap",
            bootstrap,
            "--workspace",
            workspace,
            "--mode",
            "hybrid",
            "--action",
            "promote",
            "--",
        ],
        env=os.environ | {"CARGO_DYNDRV_IN_WORKER": "1", "CARGO_DYNDRV_STATE": state},
        stdin=subprocess.DEVNULL,
        check=False,
    ).returncode
    print(f"[{started}] promotion finished with status {status}", flush=True)
    return status


def wait_for_other_promotion(state):
    """Wait until no `promote` holds the driver's lock; False after a timeout.

    The driver's `promote` exits successfully without promoting anything while
    another one, which may have listed the spool already, holds this lock.
    """
    import fcntl
    import time

    deadline = time.monotonic() + PROMOTE_LOCK_SECONDS
    lock = private_open(os.path.join(state, "promote.lock"), os.O_RDWR)
    try:
        while True:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                return True
            except BlockingIOError:
                if time.monotonic() >= deadline:
                    return False
                time.sleep(0.1)
    finally:
        # Closing releases the lock for the promotion about to start.
        os.close(lock)


def spooled(state):
    try:
        names = os.listdir(os.path.join(state, "spool"))
    except FileNotFoundError:
        return False
    return any(name.endswith((".json", ".pending")) for name in names)


def auto_promote(bootstrap, workspace, state, promote=promote_once):
    """Single-flight promoter with a coalesced re-run request.

    A promoter that finds the lock taken leaves a marker. Checking the marker
    after unlocking, and retrying the lock after marking, closes the window
    between the holder's last check and its unlock. A holder that reaches the
    pass limit leaves the marker for the next command's promoter.

    Each pass first waits for promotions started by hand. One may still take the
    driver's lock in between, so units left after a successful pass also request
    another.
    """
    import fcntl

    pending = os.path.join(state, "auto-promote.pending")
    lock = private_open(os.path.join(state, "auto-promote.lock"), os.O_RDWR)

    def acquire():
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return False
        return True

    def mark_pending():
        os.close(private_open(pending, os.O_WRONLY))

    def take_pending():
        try:
            os.unlink(pending)
        except FileNotFoundError:
            return False
        return True

    try:
        if not acquire():
            mark_pending()
            if not acquire():
                return 0
        log = os.path.join(state, "auto-promote.log")
        if os.path.isfile(log) and os.path.getsize(log) > MAX_LOG_BYTES:
            os.truncate(log, 0)
        status = 0
        for remaining in reversed(range(MAX_PROMOTE_PASSES)):
            if not wait_for_other_promotion(state):
                print("another promotion is still running; giving up", flush=True)
                mark_pending()
                return 1
            take_pending()
            status = promote(bootstrap, workspace, state)
            if status == 0 and spooled(state):
                mark_pending()
            if not remaining:
                break
            if os.path.lexists(pending):
                continue
            fcntl.flock(lock, fcntl.LOCK_UN)
            if not os.path.lexists(pending) or not acquire():
                break
        return status
    finally:
        os.close(lock)


def dispatch(arguments):
    environment = os.environ
    if bypassed(environment):
        return exec_real(arguments)
    bootstrap = bootstrap_directory(environment)
    mode = environment.get("CARGO_DYNDRV_MODE") or "hybrid"
    split, target = False, None
    try:
        # Only a Nextest command needs the specification to be classified.
        spec = None
        if "nextest" in arguments:
            spec = load_spec(bootstrap)
        command = Command(arguments, nextest=bool(spec and spec.get("nextest")))
        directory = os.path.realpath(command.directory or ".")
        if environment.get("CARGO_HOME"):
            # Cargo resolves it after -C; a session starts somewhere else.
            environment = environment | {
                "CARGO_HOME": cargo_home(directory, environment)
            }
        explicit = command.explicit_target()
        cleans = command.action == "clean" and explicit is None
        if mode == "hybrid" and (command.compiles or cleans):
            try:
                split = split_build_directory(command, directory, environment)
                if split and explicit is None:
                    target = configured_target(command, directory, environment)
            except AmbiguousConfiguration as error:
                if command.compiles:
                    raise Unroutable from None
                print(
                    f"error: cargo {command.name}: cannot tell which target directory "
                    f"Cargo would use: {error}; name it with --target-dir",
                    file=sys.stderr,
                )
                return 2
        cargo = real_cargo(environment)
        workspace = locate_workspace(cargo, command)
        if workspace is None:
            raise Unroutable
        if command.compiles:
            if session_changes_configuration(directory, workspace, environment, mode):
                raise Unroutable
            if status := ensure_lockfile(cargo, command, workspace):
                return status
    except Unroutable:
        return exec_real(arguments)
    if command.directory is not None:
        os.chdir(command.directory)
    spec = spec or load_spec(bootstrap)
    if command.action == "audit":
        # Audits validate the audited backend's sessions; hybrid has none.
        mode = "nix"
    if command.action == "clean" and (error := command.clean_target_error(mode)):
        # The worker would delete a target other than the one the caller named.
        print(f"error: cargo {command.name}: {error}", file=sys.stderr)
        return 2
    injected = []
    try:
        if explicit is not None:
            # Building into a link the caller named is fine; deleting is not.
            if command.action == "clean":
                canonical_target(os.path.join(directory, explicit))
        elif split:
            # Clean needs it too: the target is part of the worker's state identity.
            target = canonical_target(target or os.path.join(workspace, "target"))
            injected += ["--target-dir", target]
    except UnsafeTarget as error:
        print(f"error: cargo {command.name}: {error}", file=sys.stderr)
        return 2
    if command.compiles:
        if manifest := selected_manifest(command, workspace):
            injected += ["--manifest-path", manifest]
    elif unexpected := command.unsupported_arguments():
        # The worker ignores these; `dyndrv-clean -p foo` must not clean all.
        print(
            f"error: cargo {command.name} takes no arguments: {' '.join(unexpected)}",
            file=sys.stderr,
        )
        return 2
    state = state_directory(environment)
    invocation = [
        worker_executable(bootstrap, spec),
        "--bootstrap",
        bootstrap,
        "--workspace",
        workspace,
        "--mode",
        mode,
        "--action",
        command.action,
        "--",
        *command.worker_arguments(injected),
    ]
    child_environment = {
        **environment,
        "CARGO_DYNDRV_IN_WORKER": "1",
        "CARGO_DYNDRV_STATE": state,
        "CARGO_DYNDRV_CALLER_CWD": os.getcwd(),
    }
    if not (
        command.compiles
        and mode == "hybrid"
        and truthy(environment.get("CARGO_DYNDRV_AUTO_PROMOTE"))
    ):
        os.execve(invocation[0], invocation, child_environment)
    status = run_foreground(invocation, child_environment)
    if status == 0:
        spawn_auto_promote(bootstrap, workspace, state, child_environment)
    return status


def main(arguments):
    if arguments[:1] == [INTERNAL_AUTO_PROMOTE]:
        return auto_promote(*arguments[1:])
    return dispatch(arguments)


if __name__ == "__main__":
    try:
        sys.exit(main(sys.argv[1:]))
    except KeyboardInterrupt:
        sys.exit(130)
    except (OSError, RuntimeError, ValueError) as error:
        print(f"error: cargo-dyndrv: {error}", file=sys.stderr)
        sys.exit(127)
