# Build the immutable bootstrap directory `cargo-dyndrv-worker` runs from.
{
  lib,
  stdenv,
  path,
  cargo,
  cargo-dyndrv,
  cargo-dyndrv-worker,
  cargo-nextest,
  clippy,
  closureInfo,
  buildEnv,
  git,
  jujutsu,
  linkFarm,
  nix,
  python3,
  runCommand,
  runCommandCC,
  rustc,
  rustfmt,
  symlinkJoin,
  util-linux,
  writeText,
}:
{
  name ? "cargo-dyndrv-bootstrap",
  # One derivation providing `bin/{cargo,rustc,rustdoc}`, or a list to join.
  toolchain ? [
    rustc
    cargo
    clippy
    rustfmt
  ],

  # Compiler inputs: changing any of these changes compiler identities.
  nativeBuildInputs ? [ ],
  buildInputs ? [ ],
  rustFlags ? "",
  cc ? "${stdenv.cc}/bin/${stdenv.cc.targetPrefix}cc",
  cxx ? "${stdenv.cc}/bin/${stdenv.cc.targetPrefix}c++",
  extraCompilerEnv ? { },

  # Session inputs: these never reach the compiler environment or its closure.
  runtimeInputs ? [ ],
  # Set to null to leave `cargo nextest` to the caller's Cargo.
  nextest ? cargo-nextest,
  vendorExpression ? null,
  vendorLockfileOnly ? true,
  cargoLockOutputHashes ? { },
  runtimeEnvironmentNames ? [ ],
  runtimeEnvironmentPrefixes ? [ ],
  privateEnvironmentNames ? [ ],
  forwardEnvironmentNames ? [ ],
  workspaceEnvironmentNames ? [ ],
  actionExecutables ? { },
  postCommands ? { },
  artifactDelivery ? "copy",
  sourceOverlay ? false,
  extraSpec ? { },
}:
let
  rust =
    if lib.isList toolchain then
      symlinkJoin {
        name = "${name}-toolchain";
        paths = toolchain;
      }
    else
      toolchain;
  workerPython = python3.withPackages (ps: [ ps.tomli-w ]);

  compilerPrograms = [ rust ] ++ nativeBuildInputs;
  # The tools stdenv's setup puts on every builder's PATH, for the session too.
  standardPrograms = [ stdenv.cc ] ++ stdenv.initialPath;
  compilerInputs = lib.unique (
    compilerPrograms
    ++ standardPrograms
    ++ lib.concatMap (input: [
      (lib.getDev input)
      (lib.getLib input)
    ]) buildInputs
    ++ [ stdenv ]
  );
  compilerOverrides = {
    RUSTC = "${rust}/bin/rustc";
    RUSTDOC = "${rust}/bin/rustdoc";
    CC = toString cc;
    CXX = toString cxx;
  }
  # An empty RUSTFLAGS would still override the project's Cargo configuration.
  // lib.optionalAttrs (rustFlags != "") { RUSTFLAGS = toString rustFlags; }
  // lib.mapAttrs (_: toString) extraCompilerEnv;

  # Setup hooks of the native inputs run here, exactly as in a Nix build, and
  # the resulting search paths and wrapper flags are recorded.
  compilerEnvironment =
    runCommandCC "${name}-compiler-environment.json"
      {
        nativeBuildInputs = compilerPrograms;
        inherit buildInputs;
        # This output is metadata, not a native library search directory.
        NIX_NO_SELF_RPATH = 1;
        NIX_OUTPATH_USED_AS_RANDOM_SEED = "cargo-dyndrv-v1";
        overrides = writeText "${name}-compiler-overrides.json" (builtins.toJSON compilerOverrides);
        inputs = writeText "${name}-compiler-inputs.json" (builtins.toJSON (map toString compilerInputs));
      }
      ''
        ${python3}/bin/python3 -I - "$overrides" "$inputs" "$out" <<'PY'
        import json, os, re, sys

        names = {"PATH", "SHELL", "CONFIG_SHELL", "LIBCLANG_PATH"}
        prefixes = ("NIX_", "PKG_CONFIG", "CMAKE_", "BINDGEN_")
        # Properties of this build or its host, not of the compiler.
        omitted = {"NIX_BUILD_TOP", "NIX_BUILD_CORES", "NIX_LOG_FD", "NIX_SSL_CERT_FILE"}
        with open(sys.argv[1]) as stream:
            overrides = json.load(stream)
        with open(sys.argv[2]) as stream:
            inputs = set(json.load(stream))
        environment = {
            name: value
            for name, value in os.environ.items()
            if (name in names or name.startswith(prefixes)) and name not in omitted
        } | overrides
        # Propagated inputs are known only from the values setup hooks produced.
        # Wrapper flags also name placeholder paths, which this build cannot see.
        for value in environment.values():
            inputs.update(
                path
                for path in re.findall(r"/nix/store/[0-9a-z]{32}-[0-9A-Za-z+._-]+", value)
                if os.path.exists(path)
            )
        with open(sys.argv[3], "w") as stream:
            json.dump(
                {"environment": environment, "inputs": sorted(inputs)},
                stream,
                sort_keys=True,
            )
            stream.write("\n")
        PY
      '';
  compilerClosure = closureInfo { rootPaths = compilerInputs ++ [ compilerEnvironment ]; };

  runtimePrograms =
    runtimeInputs
    ++ [
      cargo-dyndrv-worker
      cargo-dyndrv
      nix
      git
      jujutsu
      util-linux
    ]
    ++ lib.optional (nextest != null) nextest;
  tools = buildEnv {
    name = "${name}-tools";
    # The worker's interpreter needs tomli-w whatever Python a caller selects.
    # Earlier entries win, and arbitrary caller inputs may overlap.
    paths = [
      (lib.hiPrio workerPython)
    ]
    ++ map lib.getBin (runtimePrograms ++ compilerPrograms ++ standardPrograms);
    pathsToLink = [ "/bin" ];
    ignoreCollisions = true;
  };

  # `pkgs.path` is normally already a store path (a flake input). Reference it
  # instead of copying Nixpkgs into the store a second time.
  nixpkgsSource =
    let
      source = toString path;
      root = builtins.match "(${builtins.storeDir}/[^/]+)(/.*)?" source;
    in
    if root == null then
      "${builtins.path {
        inherit path;
        name = "nixpkgs-source";
      }}"
    else
      builtins.appendContext source { ${lib.head root}.path = true; };
  defaultVendorExpression = ''
    import ${./vendor-cargo-lock.nix} {
      nixpkgs = "${nixpkgsSource}";
      system = "${stdenv.buildPlatform.system}";
      outputHashes = builtins.fromJSON ${lib.strings.escapeNixString (builtins.toJSON cargoLockOutputHashes)};
    }
  '';

  spec = {
    compiler_closure = "${compilerClosure}";
    runtime_path = "${tools}/bin";
    nix = "${nix}/bin/nix";
    cargo = "${rust}/bin/cargo";
    rustdoc = "${rust}/bin/rustdoc";
    driver = lib.getExe cargo-dyndrv;
    worker = lib.getExe cargo-dyndrv-worker;
    worker_script = "${cargo-dyndrv-worker}/share/cargo-dyndrv/worker.py";
    python = "${workerPython}/bin/python3";
    vendor_expression = if vendorExpression != null then vendorExpression else defaultVendorExpression;
    vendor_lockfile_only = vendorLockfileOnly;
    # Terminal, logging and display settings a plain `cargo run` would inherit.
    runtime_environment_names = lib.unique (
      [
        "RUST_LOG"
        "RUST_BACKTRACE"
        "RUST_LIB_BACKTRACE"
        "RUST_TEST_THREADS"
        "RUST_TEST_NOCAPTURE"
        "COLORTERM"
        "NO_COLOR"
        "CLICOLOR"
        "CLICOLOR_FORCE"
        "DISPLAY"
        "WAYLAND_DISPLAY"
        "XAUTHORITY"
        "XDG_RUNTIME_DIR"
      ]
      ++ runtimeEnvironmentNames
    );
    runtime_environment_prefixes = lib.unique ([ "CARGO_TERM_" ] ++ runtimeEnvironmentPrefixes);
    private_environment_names = privateEnvironmentNames;
    # The driver drops names it does not know from a session unless listed here.
    forward_environment_names = lib.unique (
      [ "CARGO_BUILD_TARGET" ] ++ builtins.attrNames extraCompilerEnv ++ forwardEnvironmentNames
    );
    # A shell's setup hooks change PATH, CC or NIX_LDFLAGS; those values must not
    # replace the ones fixed above unless the caller forwards the name explicitly.
    # The worker rejects names that are also runtime, private or workspace names.
    fixed_environment_names = lib.subtractLists forwardEnvironmentNames (
      builtins.attrNames extraCompilerEnv
    );
    workspace_environment_names = lib.unique (
      [
        "NEXTEST_WORKSPACE_ROOT"
        "INSTA_WORKSPACE_ROOT"
      ]
      ++ workspaceEnvironmentNames
    );
    action_executables = actionExecutables;
    post_commands = postCommands;
    artifact_delivery = artifactDelivery;
    source_overlay = sourceOverlay;
  }
  // lib.optionalAttrs (nextest != null) { nextest = "${lib.getBin nextest}/bin/cargo-nextest"; }
  // extraSpec;

  # Assembled separately so that session tools cannot change the compiler
  # environment or bring their references into its closure.
  environment =
    runCommand "${name}-environment.json"
      {
        spec = writeText "${name}-session.json" (builtins.toJSON spec);
      }
      ''
        ${python3}/bin/python3 -I - ${compilerEnvironment} "$spec" "$out" <<'PY'
        import json, sys

        merged = {}
        for path in sys.argv[1:3]:
            with open(path) as stream:
                merged |= json.load(stream)
        with open(sys.argv[3], "w") as stream:
            json.dump(merged, stream, sort_keys=True)
            stream.write("\n")
        PY
      '';
in
(linkFarm name {
  inherit tools;
  "environment.json" = environment;
  "compiler-environment.json" = compilerEnvironment;
  "compiler-closure" = compilerClosure;
  "worker-tests" = "${cargo-dyndrv-worker.testsSource}/tests/worker";
  closure = closureInfo {
    rootPaths = compilerInputs ++ [
      compilerClosure
      compilerEnvironment
      environment
      tools
    ];
  };
}).overrideAttrs
  (previous: {
    passthru = (previous.passthru or { }) // {
      inherit
        compilerClosure
        compilerEnvironment
        environment
        tools
        nextest
        ;
      toolchain = rust;
    };
  })
