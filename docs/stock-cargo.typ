= Stock Cargo backend

This fork can drive an unmodified Cargo executable and run its actual compiler
commands through Nix. Cargo owns feature resolution, command construction,
crate scheduling, fingerprints, build-script execution and test selection. The
backend binds compiler inputs to immutable store objects, runs the compiler,
and delivers its outputs to the same Cargo target directory.

The implemented entry points are `capture-cargo`, `nix-cargo` and
`snapshot-references`. They do not require a patched Cargo, a custom unit-graph
export or a Nix source patch. The separately packaged
#link("worker.typ")[`cargo-dyndrv-worker`] owns the Linux lifecycle around these
low-level entry points, with private or administrator-configured system stores.
It runs on the host; packaging a nested daemon inside an ordinary Nix builder
remains a separate integration boundary.

== Invoke the existing workload

Build the tool with the workspace's pinned dependencies. Select absolute Cargo
and rustdoc executables from the same toolchain as rustc. Each invocation requires
a new absolute session directory whose parent already exists; the session stores
wrappers, observations and terminal records. Reusing a session directory is an
error. Keep one coherent target for the desired Cargo command sequence and use a
new session for each command.

Native observation runs the supplied Cargo arguments directly:

```sh
cargo-dyndrv capture-cargo \
  --directory /tmp/worker/session-native-build \
  --cargo /absolute/toolchain/bin/cargo \
  --rustdoc /absolute/toolchain/bin/rustdoc \
  -- build --offline --locked
```

After the worker has prepared its private daemon, inputs and backend configuration,
use the same arguments through Nix:

```sh
cargo-dyndrv nix-cargo \
  --directory /tmp/worker/session-nix-build \
  --cargo /absolute/toolchain/bin/cargo \
  --rustdoc /absolute/toolchain/bin/rustdoc \
  --nix-config /tmp/worker/backend.json \
  -- build --offline --locked
```

The example paths must be replaced with the worker's actual paths. Run from the
intended workspace and supply its existing features, profiles, targets, jobs and
compiler environment. The driver exclusively owns `RUSTC_WRAPPER`; an inherited
nonempty value is rejected. Preserve Clippy's own wrapper chain. The rustdoc
wrapper observes doctests and runs their compilation and execution natively on
each call. Tests and build scripts remain Cargo processes. A cached compiler
output does not count as test execution.

The driver is not a workload definition: the application must still request
Python preparation, its test inventory, examples, Clippy, doctests and other
required checks. GammaLoop uses one authoritative runner for its Cargo and Nix
comparisons. Optional package, documentation and WASM publication can remain
outside required-check completion.

== Hybrid local-first mode

Select the hybrid worker with `--mode hybrid` or `CARGO_DYNDRV_MODE=hybrid`.
With an administered system store, run the worker with the existing bootstrap:

```sh
cargo-dyndrv-worker --bootstrap "$bootstrap" --workspace "$workspace" \
  --mode hybrid --action build -- build --locked
cargo-dyndrv-worker --bootstrap "$bootstrap" --workspace "$workspace" \
  --action promote --
```

The launcher mounts the physical workspace at the logical workspace path. Cargo
reads and writes its usual fingerprints, build-script outputs, and incremental
state in storage owned by that workspace. The launcher caches Cargo's expanded
build directory using manifest, lockfile, and Cargo configuration stat
signatures. A lockfile-only vendor provider also reuses its vendor index while
the lockfile signature and immutable store path remain valid.

On a compiler cache hit the wrapper verifies the known output with the daemon
and holds a temporary GC root while copying artifacts and forwarding rustc
diagnostics and readiness notifications. It skips the connection when the
output is absent. Compiler probes, Clippy workspace wrappers, and rustdoc
run directly.

On a miss the wrapper runs rustc with Cargo's jobserver and incremental
directory. Receipts for queued artifacts let downstream crates queue during
the same build, including when Cargo starts them as soon as upstream metadata
is ready. `cargo-dyndrv promote` validates and uploads source archives,
registers input-addressed derivations in dependency order, and submits one
parallel Nix build per store transport. A changed source or failed compile
discards affected downstream records. The worker also starts the private daemon
when needed.

Git and Jujutsu workspaces contribute tracked regular files, including
sibling assets and tracked dotfiles. The launcher lists those files once per
Cargo invocation and the wrapper checks their signatures before each workspace
compile. For clean tracked workspaces on Linux kernels that honour lower-layer
`userxattr` whiteouts (Linux 6.8+, verified at mount time with a sentinel
whiteout probe), a private overlay gives native rustc the
same filtered tree as the sandbox and leaves Cargo and runtime programs with the
working tree. Older kernels, unignored additions, tracked symlinks, or an unavailable
tracked view keep workspace crates native. Non-VCS source capture requires
`allow_untracked_workspace` in the hybrid settings. Under Jujutsu's default
`snapshot.auto-track`, commands that snapshot the working copy add new
non-ignored files to `@`, where they are tracked and eligible for archiving.
Ignore sensitive paths before snapshotting; to keep a local file on disk while
removing it from tracking, add it to `.gitignore` and run `jj file untrack <path>`.

An active Cargo configuration with `[env]` entries, `CARGO_ENV_*` environment
overrides, config `include` keys, or `[alias]` / `CARGO_ALIAS_*` definitions
that pass `--config` uses native compilation for the whole command because
referenced configs can supply environment bindings. Source capture rejects
tracked `.cargo/config` and `.cargo/config.toml` files with environment
bindings, `--config` aliases, or includes, including configs below the workspace root.

Build scripts are trusted code. Values they emit via `cargo:rustc-env=` become
part of the promoted derivation, except explicitly omitted names and prefixes
(for example `SYMBOLICA_LICENSE*`, `CARGO_DYNDRV_*`, `NEXTEST_*`, `INSTA_*`,
`CARGO_TARGET_*_RUNNER`, and ambient variables outside Cargo's closed compiler set).
Files they write into `OUT_DIR` become part of the generated
source archive. Compiler units whose dep-info records an omitted environment
value stay local. Units that read `OUT_DIR` can use it only as a literal
`include!`, `include_str!`, or `include_bytes!` path without non-literal `env!`
or `option_env!` calls. Promoted artifacts
containing the sandbox `OUT_DIR` path are rejected before delivery.

Hybrid builds accept Cargo's `--target-dir` for final outputs. The worker uses
the exported Cargo build-dir template for split intermediates. Workspace
units that need compiler outputs or dependency paths beneath the tracked
workspace view run against the real workspace and stay local. The sandbox
starts with an empty incremental directory. Promotion, clean, and private-store
GC prune roots and cache records after seven days or at the retention limit.
A delivered hit renews the corresponding roots.

For synchronous seeding, `cargo-dyndrv nix-cargo --canonical --config FILE
[--layout FILE] -- COMMAND ARGS` takes the same configuration and arguments
as `hybrid-cargo` and builds eligible misses before returning artifacts to
Cargo. The existing `nix-cargo --nix-config` command remains the audited session
route with per-artifact receipts and floating content-addressed outputs.
It requires a trusted system-daemon connection because Nix 2.34.8 can accept
unsigned floating realisations from untrusted clients. Hybrid and canonical
use input-addressed outputs.

The worker defaults to `/common/build-cache/<user>/cargo-dyndrv` where that
per-user directory is writable. Set `CARGO_DYNDRV_STATE` to choose another
location. The system store enables cross-user reuse and the private store
scopes reuse to its owner. Hybrid mode expects a workspace rooted at the
requested directory with relative path dependencies inside that workspace.
Compiler actions requiring native library search paths
or reading a relocated environment value as compiler input fall back to
native execution.

Run `tests/worker/test_hybrid.py --driver PATH` under the Nix development
shell to qualify both producers against the system daemon. The test reports
Cargo and hybrid timings. Add `--benchmark` to use a larger upstream crate.

== Sandbox builder and cache keys

Every compiler derivation names the executable that Nix runs, so that
executable's store path is part of every cached compiler key. The packaged
driver names `cargo-dyndrv-builder`, a separate package built only from
`stock-compile/`, `source-wrap/` and `compile-wrap/`. Changing the launcher,
hybrid wrapper, promotion, command-line interface or worker leaves the builder's
store path, and every cached compiler output, unchanged.

The driver selects the builder in this order:

+ `CARGO_DYNDRV_BUILDER` in the driver's environment, when it is not empty. The
  value must be an absolute path to an executable in the Nix store. Links are
  resolved to the builder's own store path. An unusable value is an error, even
  for a hybrid command whose Cargo configuration requires native compilation. A
  hybrid launcher resolves the value once and pins it for its session. If a
  compiler wrapper cannot use the pinned builder, the build fails instead of
  compiling natively.
+ The path compiled into the driver. The Nix package sets the same variable at
  compile time, and the development shells export it for plain Cargo builds.
+ The driver itself, through `cargo-dyndrv stock-compile`. This applies when the
  driver was compiled without a builder, and gives each driver its own keys.

`CARGO_DYNDRV_BUILDER` configures the driver and is never a compiler input. The
worker forwards a nonempty value from the caller in both modes, and it takes
precedence over one in the bootstrap's `environment`. The worker resolves either
value to the executable in the Nix store and rejects any other target before it
starts Cargo. It provisions the resolved builder's closure in a private store. A
development shell of this repository exports the variable, so a worker started
there uses that shell's builder; unset it to use the bootstrap's. The packaged
driver already references its default builder.

Development shells also put the driver on `PATH`. The driver removes its own
store path, and links to it, from the `PATH` that compilers receive, unless that
store path also supplies the compiler or builder. A combined environment, such as
a `buildEnv` directory with links to both the driver and other tools, has its own
store path. It stays in `PATH`, so its contents still determine compiler keys.

Code belongs in `stock-compile/` only when it runs inside the sandbox or defines
the request, receipt or jobserver data exchanged with it. A change there, in its
`Cargo.lock`, in the two wrapper crates or in the Rust toolchain and nixpkgs
revision produces a new builder and recompiles every unit once. The crate is
outside the Cargo workspace so that the driver's dependency updates do not reach
it. Run its checks separately:

```sh
cargo test --manifest-path stock-compile/Cargo.toml -- --test-threads=1
```

== Backend configuration and worker ownership

`backend.json` is a strict JSON object. Unknown fields are rejected. The current
fields are:

#table(
  columns: (1.3fr, 3fr),
  table.header([Field], [Contract]),
  [`nix`], [Absolute Nix executable in the store.],
  [`socket`], [Explicit private daemon socket with a private parent directory.],
  [`real_store`], [Absolute physical root containing that daemon's `nix/store`; logical compiler paths remain under `/nix/store`.],
  [`source`], [Normalized source root under `/tmp` or `/build`.],
  [`target`], [Normalized Cargo target under `/tmp` or `/build`; it must not contain the source or traverse symlinks.],
  [`package_sources`], [Optional additional, disjoint package-source roots, including declared vendored or external sources. Defaults to an empty list.],
  [`inputs`], [Nonempty store input roots for the compiler, linker, native tools/libraries and builder runtime. Provision their closures before compilation.],
  [`environment_names`], [Explicit environment values admitted to compiler inputs.],
  [`omitted_environment_names`], [Explicitly omitted environment names; disjoint from the forwarded names.],
  [`incremental`], [Whether dyndrv owns rustc incremental children. Defaults to false; Cargo's incremental settings must agree.],
  [`incremental_observer`], [Diagnostic observation of reused compiler products. Defaults to false; measure its cost separately.],
  [`source_overlay`], [Experimental private Linux overlay mounts for immutable source trees. Defaults to false; source and dependency verification remain enabled.],
  [`private_target`], [Experimental ordinary storage for the empty target placeholder beneath a source overlay. Defaults to false and requires `source_overlay`. The setting enters each immutable compiler recipe.],
  [`jobserver_socket_directory`], [Optional private directory for the experimental jobserver transport. Omitted or null disables transport.],
)

The worker owns daemon creation, tool/native-input provisioning, source layout,
resource limits, runtime credentials, measured Cargo execution and daemon cleanup.
Use a Cargo home outside the imported source tree, and keep the logical compiler
paths stable when moving a physical worker. The backend validates source and
artifact ownership rather than accepting arbitrary external paths as dependencies.
Runtime-generated inputs and declared build-script output directories must satisfy
that same ownership contract.

With `private_target`, the driver bind-mounts an exclusively created empty
directory over the source image's empty target placeholder. The target keeps its
original compiler-visible path. Nonempty generated trees, file outputs and stdout
scratch directories retain their existing treatment and verification; they are
never hidden by this mount. The namespace belongs to the single-threaded compiler
builder and disappears when it exits. External target directories already use
ordinary storage. This prototype needs local mount, compiler and full-workload
validation before adoption; existing snapshots remain bound to their original
driver and policy. It does not change Cargo, Nix or cache delivery.

The validated daemon configuration enables `nix-command` and `ca-derivations`,
uses a private local store and socket, and preserves the host daemon's settings.
Per-compiler requests use `nix build --offline` with substitution disabled. The
worker must therefore provision tools and downloaded compiler-state backing paths
explicitly. Remote cache delivery and publication are measured worker stages;
invoking `nix-cargo` does not configure NixCI authentication or publish a snapshot.

Compiler environment values enter immutable requests. Keep runtime licenses and
cache credentials out of that environment policy and out of generated inputs.
Supply credentials to the worker only when their runtime operation needs them.
The observation records store environment names, not arbitrary values. Raw
`CARGO_MAKEFLAGS` cannot be included in `environment_names`.

== Preserve Cargo's jobserver across the daemon

Enable `jobserver_socket_directory` only with the matching worker setup. The
directory must already exist, be normalized, owned by the worker and private,
and be disjoint from every source and target tree. The private daemon must expose
it at `/dyndrv-jobserver` inside compiler sandboxes, for example with its own
`extra-sandbox-paths` configuration. This mode has been validated with a same-user
private daemon; a normal multi-user daemon or another remote-worker arrangement
needs its own validation.

The driver duplicates Cargo's actual jobserver pipe descriptors and transfers them
through a Unix socket to the compiler. It preserves the token pool instead of
creating an independent compiler budget. A request's immutable identity includes
whether transport is enabled; physical socket paths and descriptor numbers are
transport details. Missing or mismatched endpoints fail the invocation instead
of silently falling back to native compilation.

A request lock prevents two live brokers from owning the same endpoint. Normal
cleanup removes the socket. After a crashed owner, a new lock owner can reclaim
its stale socket. Empty lock-marker files may remain; do not remove them while
an owner is live. Neither those markers nor descriptors belong in compiler-state
snapshots. Existing same-user controls cover actual pipe use, concurrent compilers,
interruption, exact-output hits and writable incremental rebuilding. Full workload
performance and deployment acceptance require separate measurements.

== Compiler state, immutable outputs and test results

Keep three cases distinct:

+ Cargo considers an unchanged crate fresh and never invokes its compiler.
+ The wrapper is invoked and an exact Nix compiler result already exists locally.
  The compiler does not execute for that result.
+ Changed source invokes the compiler, which consumes compatible incremental
  state and reuses products from a previous revision.

The third case requires evidence from the changed crate. Successful tests, a fast
build, unchanged-crate reuse or an exact-output hit cannot establish it. Compare
independent B workers restored from A with and without incremental data, verify
that B outputs were initially absent, and retain actual compiler and reuse
receipts. Required tests and doctests must still run when testing execution cost.

Enable Cargo/rustc incremental compilation and dyndrv's `incremental` policy
together, with explicit, matching codegen units and other compiler settings.
The backend owns incremental children alongside ordinary outputs. Target
`.dyndrv-delivered` records associate those files with their immutable backing;
copying target artifacts while dropping the records does not preserve ownership.

After a successful Nix Cargo session, collect its backing references:

```sh
cargo-dyndrv snapshot-references \
  --directory /tmp/worker/session-nix-build \
  --output /tmp/worker/new-snapshot-references.json
```

The destination must be new. Collection validates the completed session and
current target ownership without importing source, contacting the daemon or
building missing outputs; it also works after the daemon stops. It lists backing
paths and ownership counts. It does not archive the target, sign an output, upload
it, select a previous revision or restore a writable target.

The worker may append `--incremental` after validating a retained-target
checkpoint before the command. This mode checks receipt structure, immutable
backing existence, and linked representations, but skips mutable payload byte
comparisons and recursive incremental-state verification. Its results must be
unioned with existing GC roots without pruning. It can retain a completed
ordinary failed command whose version-3 completion reports complete artifacts;
that does not certify successful compilation or tests. Default collection and
explicit worker audit retain full validation. Signals, missing completion,
unfinished delivery and rejected ownership cannot authorize incremental reuse.

Wait for the application's required checks and a quiescent target before publishing
accepted state. An application snapshot owner must perform those separate operations: identify
compatible source/workload, toolchain, native inputs, driver policy and compiler
settings; retain the selected ordinary artifacts, incremental data and ownership
records; include their backing closure in an immutable output; publish it; and
verify and restore it writable on the receiving worker. Missing or incompatible
snapshots must not cause an old producer to rebuild merely to prepare B.
GammaLoop's identity also separates enabled jobserver policy from its physical
socket directory. A changed driver/helper requires a newly compatible producer.

Measure required-check completion, compilation by context, worker CPU, artifact
sizes, restoration, export and publication separately. Ordinary local targets can
contain runtime-generated profile artifacts omitted from a snapshot; their
retention difference can cause additional compilation after download. Keep
compiler state out of runtime-only test delivery. A passing local worker proves
neither CI cache authentication nor the cost of an additional deployment layer.

== Completion and failure records

Nix sessions write observations under `invocations/` and a terminal
`cargo-result.json`. Compiler receipts preserve the original compiler status;
completed negative capability probes remain distinct from a backend failure or
an incomplete delivery. A successful Cargo exit is accepted only when every
non-query compiler invocation completed delivery and every doctest completed its
native stage. If a build script swallows an incomplete backend invocation, the
target is marked rejected. Preserve that evidence and restore verified state or
use an empty target before trying again.

The observations and receipts support audits of exact outputs, native doctests,
compiler inputs and optional incremental witnesses. They are diagnostic records,
not a guarantee that an arbitrary workload or cache deployment has been tested.
The older unit-graph inspection/execution commands have their own contracts and
remain documented separately in the repository README.

== Native builder-RPC integration boundary

The 6 October GammaLoop probe validates the existing unit-graph executor's
`CARGO_DYNDRV_IN_DRV`/`SubmitOutput` route on pinned upstream Nix
`2.36.0pre20261005_bea853d`. A parent builder generates derivations in its
serving Nix store, which then builds two real Rust crates. No additional store or
daemon is created inside that builder. An exact repeat starts zero builders;
changing the application recompiles it and reuses the unchanged library's exact
output. Incremental compilation is disabled in this fixture.

This route differs from the Cargo-driven backend documented above. The
restricted builder interface publishes objects and outputs but rejects ordinary
`nix build` requests. Changing the backend's socket or Nix executable alone
therefore does not migrate its synchronous compiler execution. A native design
must either qualify the separate unit-graph executor for the full workload or
retain one Cargo compilation owner and publish its completed artifacts/state
directly. Required-suite equivalence, pipelining, changed-crate incremental
snapshots and cache delivery remain unverified on this native route. The probe
records are under `/tmp/ci-clean-sheet-research/native-dyndrv-nix-01/`.
