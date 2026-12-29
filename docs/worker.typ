= Stock Cargo worker

`cargo-dyndrv-worker` packages the Linux lifecycle around `nix-cargo`: editable
Cargo source discovery, stable source namespaces, private Cargo targets, optional
private daemons, shared-system-store access, GC roots and executable launchers.
It does not select an application's test inventory or build profiles. Applications
construct their ordinary Cargo, Nextest or other configured command arguments.

The flake exports `packages.<system>.cargo-dyndrv-worker`; the overlay exports
`cargo-dyndrv-worker` alongside the compiler driver. The package runs the source
and worker unit tests during its build. Its `testsSource` attribute retains the
generic host qualification suites separately from the installed worker modules.

== Invocation

```sh
cargo-dyndrv-worker --bootstrap /absolute/bootstrap \
  --workspace /absolute/checkout --action check -- \
  check --locked --profile dev
cargo-dyndrv-worker --bootstrap /absolute/bootstrap \
  --workspace /absolute/checkout --action audit --
cargo-dyndrv-worker --bootstrap /absolute/bootstrap \
  --workspace /absolute/checkout --action clean --
```

Most projects need neither this command line nor a hand-written bootstrap: see
#link(<dev-shell>)[Development shells and the cargo shim].

The bootstrap directory provides `environment.json` and `tools/bin`.
The tools include Bash, flock, Cargo source-inventory tools (Git/JJ), Nix and
the application's native build tools. Its registered Nix references must retain
the complete tools and runtime closure; provisioning copies that closure to a
private store. The worker leaves the caller's checkout
unchanged except for explicitly exported launchers, documentation and test reports
under `target/`.
The closure must retain the worker package itself: namespace children and
exported launchers invoke its installed script. The configured `python` must
provide `tomli_w` as well as the standard library.

The environment specification contains:

- `environment`: the pinned compiler and native-library environment.
- `inputs`: immutable compiler/native-tool store roots.
- `nix`, `cargo`, `rustdoc`, `driver`, `nextest`, `python`: absolute executables.
- `runtime_path`: executable search path for the Cargo session and source staging.
- `artifact_delivery`: optional, defaults to `copy`. The experimental
  `system-store-rlib-links` policy delivers successful `.rlib` outputs in ordinary
  Cargo `deps` directories as exact links to rooted system-store files, provided
  the same result supplies copied `.rmeta`. It requires the protected,
  administrator-owned system store to be mounted read-only for the caller.
  Private stores and unsupported store views are rejected. Other outputs remain
  copies, including procedural macros: store timestamps make their `.so` files
  stale against ordinary build-script outputs. The policy selects a separate
  Cargo target without changing immutable compiler requests.
- `source_overlay`: optional boolean, defaults to `false`. Set `true` to opt into
  the backend's source overlay materialization. This requires Linux overlayfs
  support inside the compiler's build namespace, including nested overlays when
  the underlying filesystem is already an overlay. Unsupported configurations
  fail with an error; there is no silent fallback to copying. Post-compiler
  source-byte validation remains enabled. The complete `environment.json` is
  hashed into the target policy, so enabled and disabled configurations use
  separate targets. The performance benefit depends on the workload and storage.
- `vendor_expression`: a Nix expression producing a Cargo vendor directory with
  `config.toml`. Its lockfile is supplied as `CARGO_DYNDRV_CARGO_LOCK`; the worker
  strips declared private values before invoking Nix. The vendor provider can use
  Crane or another application-selected implementation.
- `vendor_lockfile_only`: optional, defaults to false. Enable only when the vendor
  provider is a function of lockfile bytes and its immutable expression inputs;
  it must not depend on other caller environment values, mutable files or mutable
  network data. Expression imports and the resolved Nix executable must be
  immutable, such as Nix store paths. The worker can then cache evaluation results by lockfile content,
  expression and Nix executable identity. Cached outputs are checked in the host
  store before reuse, and missing or invalid outputs are evaluated again. The
  cache adds no permanent GC roots; active commands retain their inputs normally.
- `runtime_environment_names` and `runtime_environment_prefixes`: application
  values forwarded to runtime processes but omitted from compiler requests,
  except for the stable layout variables described below.
- `private_environment_names`: runtime values also excluded from Nix operations
  and metadata discovery. These names automatically join the runtime omission
  policy. Supply credentials at runtime, never in this JSON or a derivation.
- `forward_environment_names`: additional application-specific compiler inputs.
  Standard Cargo profile, Rust compiler and build-job controls are already handled.
- `fixed_environment_names`: optional forwarded names whose value always comes from
  `environment`, not from the caller, in both modes. This also applies to Cargo's
  standard controls, such as `RUSTFLAGS`, `CARGO_PROFILE_*` or `CARGO_INCREMENTAL`.
  Fixing a name also ignores a caller's variables that Cargo would prefer to it:
  `CARGO_ENCODED_RUSTFLAGS`, `RUSTFLAGS`, `CARGO_TARGET_<TRIPLE>_RUSTFLAGS` and
  `CARGO_BUILD_RUSTFLAGS` in that order, the same four for `RUSTDOCFLAGS`, and
  `CARGO_INCREMENTAL` before `CARGO_BUILD_INCREMENTAL`.
  Specifications that fix a runtime, private or workspace name, or one the worker
  sets itself (`CARGO_HOME`, `CARGO_TARGET_DIR`, `CARGO_BUILD_BUILD_DIR`,
  `NIX_BUILD_TOP`, `NIX_ENFORCE_PURITY` and every `CARGO_TARGET_<TRIPLE>_RUNNER`),
  are rejected before staging or Nix access.
- `workspace_environment_names`: variables rebound to the staged workspace for
  Cargo, compiler requests, runtime tools and exported launchers; defaults are
  `NEXTEST_WORKSPACE_ROOT` and `INSTA_WORKSPACE_ROOT`. These are stable logical
  layout inputs, even when a runtime name or prefix also matches. Caller physical
  values are not forwarded to the session. Workspace and private names must be
  disjoint; overlapping specifications are rejected before staging or Nix access.
  The backend lists these names in `layout_environment_names` unless also declared
  in `forward_environment_names`. Descriptive layout values remain compiler
  request inputs, but their paths alone do not add source roots to a request.
- `action_executables`: optional application action names mapped to session
  executables, such as a Maturin packaging command. Their arguments are supplied
  unchanged after `--`, with declared manifest paths remapped into the stage.
- `post_commands`: optional action-to-command-list mapping, run after successful
  session execution while its workspace lock remains held. Command arguments may
  contain literal `{workspace}` and `{bootstrap}` placeholders. The original,
  remapped session arguments are appended to each command. Application export
  hooks belong here; they execute as the caller and are not compiler derivations.

Compiler tools and native libraries should have a closure separate from session
tools, worker code and export hooks. Updating a session tool need not invalidate
matching immutable compiler outputs. Complete effective compiler inputs, including
incremental state, still determine reuse; no end-to-end speedup is promised.

== Development shells and the cargo shim <dev-shell>

`mkDyndrvDevShell` returns an ordinary `mkShell` whose `cargo` compiles through a
hybrid-mode worker. A complete `flake.nix`:

```nix
{
  inputs.cargo-dyndrv.url = "github:lcnbr/cargo-dyndrv";
  outputs = { cargo-dyndrv, ... }:
    let pkgs = cargo-dyndrv.inputs.nixpkgs.legacyPackages.x86_64-linux;
    in {
      devShells.x86_64-linux.default = cargo-dyndrv.lib.mkDevShell {
        inherit pkgs;
        nativeBuildInputs = [ pkgs.pkg-config ];
        buildInputs = [ pkgs.openssl ];
        autoPromote = true;
      };
    };
}
```

With `overlays.default` applied, the same functions are `pkgs.mkDyndrvDevShell`
and `pkgs.mkDyndrvBootstrap`, without the `pkgs` argument. The host needs the
`ca-derivations` feature and unprivileged user namespaces, like every worker.

=== Bootstrap arguments

`lib.mkBootstrap` / `mkDyndrvBootstrap` builds the directory `--bootstrap` expects.
All arguments are optional. These define the compiler environment and closure:

- `toolchain`: one derivation with `bin/{cargo,rustc,rustdoc}`, such as
  `fenix.stable.withComponents [ ... ]`, or a list to join. Defaults to Nixpkgs'
  Cargo, rustc, Clippy and rustfmt.
- `nativeBuildInputs`, `buildInputs`: as in a Nix build. Their setup hooks run, and
  the resulting `PATH`, `NIX_*`, `PKG_CONFIG*`, `CMAKE_*`, `BINDGEN_*` and
  `LIBCLANG_PATH` values are recorded.
- `rustFlags`, `cc`, `cxx`, `extraCompilerEnv`: further fixed compiler settings. An
  empty `rustFlags` leaves `RUSTFLAGS` unset, so Cargo's configuration applies.
  Select another linker through `rustFlags`. Names in `extraCompilerEnv` are
  forwarded to sessions automatically; the caller's value replaces the fixed one
  only for names also listed in `forwardEnvironmentNames`. All others become
  `fixed_environment_names`, with the restrictions above. A caller's `RUSTFLAGS`
  replaces `rustFlags`, but not `extraCompilerEnv.RUSTFLAGS`.

The remaining arguments describe the session. Changing them, the worker, Git, JJ
or Nextest leaves `compiler-environment.json` and `compiler-closure` unchanged:

- `runtimeInputs`: more programs for `tools/bin`. `nextest` replaces the packaged
  Nextest; `null` disables routing it.
- `vendorExpression`: defaults to Nixpkgs' `importCargoLock`. Git dependencies are
  fetched by the commit in the lockfile; `cargoLockOutputHashes` may pin their
  contents (`{ "name-version" = "sha256-..."; }`). Supply an expression for
  alternate registries, or for Crane, and set `vendorLockfileOnly = false` unless
  it meets the `vendor_lockfile_only` contract above.
- `runtimeEnvironmentNames`, `runtimeEnvironmentPrefixes`,
  `privateEnvironmentNames`, `forwardEnvironmentNames`,
  `workspaceEnvironmentNames`, `actionExecutables`, `postCommands`,
  `artifactDelivery`, `sourceOverlay`: the specification fields of the same
  names, added to small defaults such as `RUST_LOG` and `CARGO_TERM_*`.
  `extraSpec` is merged last. Sessions do not inherit other variables: list what
  `cargo run` and tests need in `runtimeEnvironmentNames`, and what build scripts
  or `env!` read in `forwardEnvironmentNames`.

`mkDyndrvDevShell` accepts all of these plus every `mkShell` argument, a prebuilt
`bootstrap`, `mode` (default `"hybrid"`) and `autoPromote` (default `false`).
`CARGO_DYNDRV_MODE` and `CARGO_DYNDRV_AUTO_PROMOTE` values already present in the
caller's environment take precedence over the last two.

=== Command routing

The shell puts the `cargo-dyndrv-shim` package's `bin/cargo` first on `PATH`.
Installing `cargo-dyndrv-worker` alone provides only `cargo-dyndrv-shim` and its
alias `cargo-dyndrv-run`, never a `cargo`. The shell puts it first again after the
caller's `shellHook`, which may itself add another toolchain.

- `build`, `check`, `test`, `run`, `bench`, `clippy`, their built-in aliases, and
  `nextest run`/`list` go to the worker. With Cargo options before `nextest` that
  Nextest would reject after it, such as `cargo -q nextest run` or `-vv`, the real
  Cargo runs instead.
- `cargo dyndrv-promote`, `cargo dyndrv-clean` and `cargo dyndrv-audit` run the
  worker actions. Audit always addresses the `nix` mode target, because hybrid
  sessions have no audited ownership.
- Everything else, including `metadata`, `fmt`, `doc`, plain `clean`, `--help`,
  `+toolchain` selections, unknown commands and directories outside a workspace,
  is executed by the real Cargo with unchanged arguments. So are options in a
  place where Cargo or Nextest rejects them, such as `cargo --manifest-path x build`,
  `cargo build -C x` or `cargo nextest --locked run`, and `cargo --config x clippy`
  or `cargo --config x nextest run`, whose option Cargo does not pass on to the
  external command. Give `--config` after the command instead.
- A session reads the `.cargo/config.toml` of the workspace root and of Cargo's home.
  If Cargo would also read one in a member directory or above the workspace, or not
  read the root's because the command was started elsewhere, compile commands run in
  the real Cargo instead. In `nix` mode the worker includes files above the workspace.

Sessions start in the workspace root, so the shim names the current member's
manifest to keep Cargo's package selection, and `cargo run` starts the program in
the caller's directory. As with Cargo, the first positional argument of `cargo run`
begins the program's arguments even without `--`; options of `run` that the shim does
not know are left to the real Cargo. A missing `Cargo.lock` is generated by the real Cargo.
After editing dependencies by hand, run `cargo update --workspace` first: the
session is offline and sees only packages vendored from the lockfile.

With a build directory outside the target (`CARGO_BUILD_BUILD_DIR` or
`build.build-dir` ending in `/{workspace-path-hash}`), the shim passes
`--target-dir`, so binaries appear in their usual place. It selects the directory as
Cargo does: `CARGO_TARGET_DIR`, then `build.target-dir` from the last `--config`,
`CARGO_BUILD_TARGET_DIR` or a configuration file, then `target` in the workspace.
`cargo dyndrv-clean` then deletes that target directory too; give it the same
`--config`, in front of the command, as the build. If the configuration uses `include`
or cannot be parsed, only Cargo can tell the directory: compile commands run in the
real Cargo, and `cargo dyndrv-clean` fails unless given `--target-dir`.

Because cleaning deletes it, the shim refuses such a target that is, or lies behind,
a symbolic link; name the real directory in `CARGO_TARGET_DIR` instead. Without such
a template, hybrid outputs stay in the worker's state directory and are not visible
under `target/`. In `nix` mode `cargo dyndrv-clean` deletes only the worker's own
target for the workspace and rejects `--target-dir`.

Real Cargo is used directly inside worker sessions and whenever
`CARGO_DYNDRV_BOOTSTRAP` names no bootstrap. `CARGO_DYNDRV_DISABLE=1` or
`CARGO_DYNDRV_SHIM=0` select it explicitly. Set the latter for editors: JSON messages from
a session contain logical paths, which rust-analyzer cannot open (for example
`"rust-analyzer.cargo.extraEnv": { "CARGO_DYNDRV_SHIM": "0" }`).
`CARGO_DYNDRV_REAL_CARGO` names the Cargo to delegate to.

=== Background promotion

Hybrid builds compile natively and queue eligible units; promotion builds them in
Nix so that other targets and worktrees can reuse them. With
`CARGO_DYNDRV_AUTO_PROMOTE=1`, a routed hybrid command that exits successfully
starts a detached promoter and returns immediately. Nothing is started after a
failure or in `nix` mode, and a promoter that cannot start only prints a warning.

One promoter runs per state directory, guarded by `auto-promote.lock`. Commands
finishing meanwhile leave `auto-promote.pending`, for which the running promoter
makes another pass, at most three in total. A request still pending then is
served by the next command's promoter. A pass waits up to ten minutes for a
promotion started by hand (`promote.lock`) and is repeated, within the same limit,
if it leaves queued units behind. Output is appended to
`auto-promote.log` in the state directory, which restarts after 1 MiB.

== State and source contract

`CARGO_DYNDRV_STATE` selects the private state directory, defaulting to
`/common/build-cache/$USER/cargo-dyndrv` when that user directory is usable and
otherwise `${XDG_STATE_HOME:-$HOME/.local/state}/cargo-dyndrv`. State directories must be
owned, mode `0700`, and outside the selected source roots. Workspaces and build
policies have separate targets and locks; immutable compiler outputs can be shared.
Failed compiles retain completed dependency outputs and incremental backing.
Completed commands can retain reusable ownership even when tests or the launched
program fail. Missing or incomplete delivery invalidates warm retention reuse.
Interrupted/rejected targets require the explicit `clean` action before reuse.

`CARGO_DYNDRV_STORE` selects `private` or `system`. The optional
`CARGO_DYNDRV_STORE_CONFIG` overrides `/etc/cargo-dyndrv/store.json`. A system
configuration has `version = 1`, `store_mode = "system"` and an administrator-owned
`logical_root` (default `/build/cargo-dyndrv`). System mode uses the existing Nix
daemon without granting the caller trusted-user status. `gc` and `stop` refuse to
collect or stop that shared service. In private mode they manage only the owned
daemon/store. `CARGO_DYNDRV_OBSERVE_INCREMENTAL=1` enables diagnostic object-reuse
evidence; its extra hashing is excluded from performance claims.

Cargo metadata and declared manifest/configuration paths discover local sources,
including external workspaces and unused patches. Each root must belong to Git
or JJ. Dirty selected files and new nonignored modules are copied with stable
timestamps; secrets, VCS state, build products and virtual environments are
excluded. Safe selected symlinks are materialized; escaping, ignored and special
files are rejected before modifying the old stage. Path declarations are rewritten
for the stable namespace. The worker does not mutate the original manifests.
Source staging always inventories sources before Cargo, including warm commands.
An atomic stage-local signature cache avoids rereading unchanged regular files
only when both source and staged device/inode, size, mode, link count, modification
and change times still match. File identity includes the resolved source path.
Observations in the same coarse timestamp interval are reread; manifests and
Cargo configuration are always reread and rewritten for the namespace. Changed
bytes are staged even when an editor restores their modification time. Deletions,
retargeted aliases, and staged-file changes still trigger reconciliation before
Cargo decides which compilers to invoke.

Compiler source capture and import are deferred until the session's first real,
non-probe compiler invocation. That invocation freezes the session's compiler
source map; later compilers share it. A session with no real compiler invocation
does not prepare compiler inputs. Native build scripts can produce generated
inputs in `OUT_DIR` or declared generated directories under the target. Writing
staged source roots from a build script is outside the source contract: a cached
build script can run before the first compiler captures sources, whereas a cold
build script must itself be compiled first. Such writes therefore have
timing-dependent results and must not be used as a source-generation mechanism.

Compiler requests retain their owning source root, dependency source roots and
declared generated/additional inputs. Procedural macros can read their dependency
assets during downstream expansion. Crates sharing a source root invalidate
together; implicit undeclared cross-root reads are outside the source contract.
Stable layout names describe paths and grant no access to undeclared roots.
Declare cross-root reads through another forwarded path input, or explicitly
include the layout name in `forward_environment_names` to opt its path into
additional source-root discovery. Descriptive workspace paths therefore do not
attach application sources to unrelated registry compiler requests, preserving
registry reuse after application edits.
Vendored packages have stable individual logical paths, so an unused lockfile
addition does not rename another package's compiler source.
For selected vendored packages whose physical source is exactly a whole
`/nix/store/<base>` root, the worker supplies `package_store_inputs`, a map from
logical package path to physical store root. The driver validates store-path
syntax, mounted directory identity and daemon validity before reusing that
immutable input. Subdirectories, including packages within Git checkouts, retain
the existing content snapshot/import path. Namespace mounts remain read-only;
mutable trees are never cached by modification time.
Prepared NAR images are hashed in full during compiler input preparation. If the
corresponding content-addressed source path is already registered, the driver
reuses it instead of transferring and importing the same image again. Source
identities and byte validation remain unchanged.

== Retention and auditing

Warm commands reuse established GC roots by default when the current
`cargo-result.json` is version 3, its raw `status` matches the command's ordinary
exit code, `artifacts_complete = true`, and `nix_invocations = 0`.
Test/program failures keep their original exit code and do not imply successful
compilation or tests. Signals and unfinished wrapper deliveries cannot authorize
reuse. The count must be a nonnegative integer and counts real,
non-probe Nix compiler observations, including completed negative compiler
invocations whose failure a build script accepts. Native rustdoc and native
compiler probes do not count. Missing, older or malformed completion evidence
cannot authorize warm reuse.

Reuse also requires the policy's private `retention.json` checkpoint to match
the target, `.dyndrv-delivered` and GC roots directories: their paths, device/inode
identities, ownership, mode and modification/change times. Directory-entry changes
conservatively force reconciliation; runtime-owned file contents may still change.
The checkpoint records established retention; it does not certify every
descendant's current bytes. A first command, restored target, missing checkpoint,
replaced directory, or changed directory identity during a delivery-free command
requires full snapshot and retention. Nonempty `post_commands` for the current
action also require the full path.

After real compiler invocations, a valid pre-run checkpoint and unchanged
directory identities/ownership permit incremental reference collection. Directory
timestamps may change during delivery. This mode scans receipt structure and
immutable backing existence, skipping repeated comparisons of mutable artifact
bytes and recursive incremental-state payloads. Its references are unioned with
existing roots; it never prunes old roots. Explicit audit still validates all
payloads, and actual compiler input consumption keeps its existing checks.
`ownership_validation` reports `full`, `incremental`, or `retained` accordingly.

Ordinary failed commands may preserve the checkpoint only through the retained
or incremental path with complete matching delivery evidence. Otherwise partial
outputs are conservatively rooted without publishing a checkpoint;
interrupted ownership retention still requires `clean`. Clean removes the
checkpoint along with that policy's target and roots. Arbitrary out-of-band
receipt or root rewrites are outside the supported worker ownership contract;
the checkpoint's metadata does not prove descendant payloads are unchanged.

Compiler ownership checks remain in force when artifacts are consumed or
replaced. An unchanged warm command does not automatically scan unused artifacts
or incremental state for corruption. Use `--action audit --` to request that full
check explicitly. Audit requires the current stored session to have completed
successfully and runs under the workspace lock and daemon lease. It takes a full
snapshot and conservatively unions the discovered references with the existing
GC roots, without pruning them. It performs no source or compiler preparation and
does not realize absent backing outputs. The driver's direct
`snapshot-references` command retains its full validation semantics; audit uses
that same operation.

Full artifact snapshots reuse each parsed receipt and deduplicate exact immutable
backing-path checks within that snapshot. Every mutable owned artifact receives
a full byte comparison, and incremental backing validation is unchanged. Parsed
receipts and artifact-validity results are not cached across snapshots; the
worker checkpoint authorizes retained or incremental collection, not a claim of
unchanged payload bytes.
With `system-store-rlib-links`, eligible owned links are checked for exact backing,
representation and protected-store identity instead of rereading their payloads.
Receipt completion, transitive owners and GC roots remain required. Replacing a
recorded link with an equal-content copy is an error. Source, generated-directory,
builder-dependency and incremental validation retain their existing checks.
Generated inputs still reject symlinks; explicitly capturing a linked `deps`
directory through a native library search path is outside this experimental
policy. Backups of its target must preserve symlinks.

Linked archives expose the Nix store's fixed timestamp. Their copied metadata
must record each compiler invocation even when its bytes are unchanged, as with
a native-only implementation change. Link delivery refreshes metadata before
announcing readiness to Cargo and preserves that timestamp at completion; a
cached result without early metadata refreshes it during final delivery. This
keeps rebuilt dependencies visible to Cargo without dirtying consumers that
already started through pipelining. Copy delivery retains its existing
equal-content metadata reuse.

== Session evidence

`session.json` version 2 preserves the `.nix.config` object for Nix sessions.
Compiler lifecycle data is separate: `compiler-inputs.json` contains the frozen
source trees and builder input after the first real compiler prepares them. This
file is optional: it is absent when no compiler preparation was needed or when
preparation did not complete. Readers of session configuration must not assume
compiler preparation occurred or look for its fields inside `.nix`.
`cargo-result.json` version 3 contains `version`, `status`, `nix_invocations` and
`artifacts_complete`;
`status` retains the existing raw process wait status, not a decoded exit code.

Completed retained `last-run.json` records include `action`, `nix_invocations`
from that completion and `ownership_validation = "full"`, `"incremental"` or
`"retained"`. The worker's
`status` is its command exit code, unlike the raw wait status in
`cargo-result.json`. A retained run omits `snapshot_references` and `retain` from
`phase_seconds`; runtime provisioning still runs. Audit records `action = "audit"`
and `ownership_validation = "full"` using the prior successful session and its
compiler count. Its timings describe the audit, not another Cargo execution.

Use the packaged `cargo-dyndrv-evidence` command to seal explicitly declared
existing files, bind source/run/compiler/test records and validate completion
gates before publishing a packet. See #link("evidence.typ")[Evidence packaging]
for its specification and commands. It performs no scientific work and does not
turn a failing test into a successful result.

Staged commands record `last-run.json` once their workspace target passes the
interrupted-command check. Failures before this point, including initial metadata
discovery, cannot update the record. `seconds` retains the elapsed interval from
just before acquiring the daemon lease through execution, retention and launcher
installation, excluding source/vendor preparation. It is
zero if that interval was never entered. `total_seconds` measures the worker run
including metadata discovery, staging, lock waits and report export. Both use a
monotonic clock. `phase_seconds` contains elapsed seconds for the phases reached:
`original_metadata`, `vendor_input`, `source_layout` (`SourceLayout.prepare`),
`vendor_layout`, `provision`, `in_namespace_metadata`, `package_sources` (package-root
collection and pruning), `driver`, `post_commands`, `snapshot_references`, `retain`
and `install_binaries`. Failed phases include time
until failure; repeated retention attempts accumulate. Reports also retain partial
preparation timings on failure once the state directory is known. These phases
cover their named operations; their sum does not include every setup or export
step. They contain no environment values. Driver preparation details live in the
session's `prepare.json`; worker phase boundaries do not infer Cargo start times
from files left by an incomplete session.

Builder logs retain `DYNDRV_STOCK_OUTPUT_PUBLISHED` with the existing
`verificationAndPublicationSeconds` total and the nested
`sourceVerificationSeconds`, `dependencyVerificationSeconds`,
`artifactPublicationSeconds` and `incrementalPublicationSeconds` components.
The total also includes optional observation and final status/log writes.
These intervals are inside compiler realization, not additional driver phases.

== Qualification

The generic suites under `tests/worker/` require a prepared bootstrap and run on
the host, outside a nested Nix build sandbox:

```sh
python3 tests/worker/test_integration.py --bootstrap /absolute/bootstrap
python3 tests/worker/test_invalidation.py --bootstrap /absolute/bootstrap
python3 tests/worker/test_macro_sources.py --bootstrap /absolute/bootstrap
python3 tests/worker/test_incremental.py --bootstrap /absolute/bootstrap
python3 tests/worker/test_system.py --bootstrap /absolute/bootstrap --second-user USER
python3 tests/worker/test_artifact_links.py --bootstrap /absolute/rlib-link-bootstrap
python3 tests/worker/test_native_freshness.py --bootstrap /absolute/bootstrap
```

`test_dev_shell.py` needs no bootstrap. It creates a crate with a registry
dependency in a new `--directory` (default `/tmp/cd-shim-e2e`), enters its
`mkDevShell`, and checks delegation, compilation, background promotion and reuse
from the store. It needs network access to crates.io and removes its directory.
Its private `CARGO_HOME` configures a shared `build.target-dir`, which must survive
the test and its cleanup.

The other suites cover source relocation, runtime identity and credentials, fresh test
execution, concurrent clients, compiler failure/GC, SIGKILL recovery, source and
session-tool invalidation, macro assets and incremental reuse/corruption. The
system suite additionally needs the configured shared daemon and a second normal
UID.

The artifact-link suite requires the explicit `system-store-rlib-links` bootstrap
and the configured system daemon. It covers Cargo freshness, repeated runtime
tests, dependency edits, target restoration, link tampering and failure recovery;
it never collects or stops the shared store.

The native-freshness suite accepts either copy or link delivery against the
system daemon. It changes bundled C code while preserving Rust metadata bytes,
builds the dependency separately, and checks the consumer's output and subsequent
warm reuse.

Evidence directories retain logs and isolated fixtures for review; owned
private daemons stop on completion or failure. `workload.py` is a test fixture
that constructs a small Cargo/Nextest workload, not application command dispatch.
Applications can subclass the integration harness's invocation and fixture-copy
methods to run these same contracts through their own real entry point.

For qualification, the specification also names `worker` (the packaged CLI),
`worker_script` (the installed Python script, used to identify an owned process)
and `compiler_closure` (the compiler-only closure identity). The bootstrap exposes
`compiler-environment.json`, `compiler-closure`, `closure` and `worker-tests` for
identity and lifetime assertions. These extra metadata links are not required by
the worker's runtime interface.
