# Sandboxed checks of the bootstrap and shell helpers. Compilation needs a Nix
# daemon; tests/worker/test_dev_shell.py covers it on the host.
{
  lib,
  runCommand,
  writeShellScriptBin,
  cargo-dyndrv,
  cargo-dyndrv-builder,
  cargo-dyndrv-shim,
  cargo-dyndrv-worker,
  cargo-nextest,
  git,
  hello,
  mkDyndrvBootstrap,
  mkDyndrvDevShell,
  zlib,
}:
let
  compiler = bootstrap: [
    bootstrap.compilerEnvironment.drvPath
    bootstrap.compilerClosure.drvPath
  ];
  base = mkDyndrvBootstrap { };
  sessionChanges = {
    runtimeInputs = mkDyndrvBootstrap { runtimeInputs = [ hello ]; };
    nextest = mkDyndrvBootstrap { nextest = null; };
    specification = mkDyndrvBootstrap {
      cargoLockOutputHashes."a-1.0.0" = lib.fakeHash;
      extraSpec.example = true;
    };
    git = mkDyndrvBootstrap.override { git = git.overrideAttrs { name = "git-changed"; }; } { };
    driver = mkDyndrvBootstrap.override {
      cargo-dyndrv = cargo-dyndrv.overrideAttrs { name = "driver-changed"; };
    } { };
    worker = mkDyndrvBootstrap.override {
      cargo-dyndrv-worker = cargo-dyndrv-worker.overrideAttrs { name = "worker-changed"; };
    } { };
  };
  compilerChanges = {
    buildInputs = mkDyndrvBootstrap { buildInputs = [ zlib ]; };
    nativeBuildInputs = mkDyndrvBootstrap { nativeBuildInputs = [ hello ]; };
    rustFlags = mkDyndrvBootstrap { rustFlags = "-C debuginfo=0"; };
    extraCompilerEnv = mkDyndrvBootstrap { extraCompilerEnv.EXAMPLE = "1"; };
  };
in
{
  bootstrap-separation =
    assert lib.assertMsg (lib.all (changed: compiler changed == compiler base) (
      lib.attrValues sessionChanges
    )) "session tools must not change the compiler environment or closure";
    assert lib.assertMsg (lib.all (changed: changed.drvPath != base.drvPath) (
      lib.attrValues sessionChanges
    )) "session tools must change the bootstrap";
    assert lib.assertMsg (lib.all (
      changed: lib.all (path: !lib.elem path (compiler base)) (compiler changed)
    ) (lib.attrValues compilerChanges)) "compiler inputs must change the compiler closure";
    runCommand "cargo-dyndrv-bootstrap-separation" { } ''
      closure=${base}/compiler-closure/store-paths
      # The driver brings the builder it names in compiler derivations along.
      for tool in ${git} ${cargo-dyndrv} ${cargo-dyndrv-builder} ${cargo-dyndrv-worker} ${cargo-nextest}; do
        grep -qxF "$tool" ${base}/closure/store-paths
        if grep -xF "$tool" "$closure"; then
          exit 1
        fi
      done
      grep -qxF ${base.toolchain} "$closure"
      touch "$out"
    '';

  dev-shell =
    (mkDyndrvDevShell {
      name = "cargo-dyndrv-dev-shell-check";
      autoPromote = true;
      packages = [ hello ];
      buildInputs = [ zlib ];
      extraCompilerEnv = {
        EXAMPLE_COMPILER = "1";
        EXAMPLE_FORWARDED = "4";
      };
      forwardEnvironmentNames = [ "EXAMPLE_FORWARDED" ];
      env.EXAMPLE_ENV = "2";
      EXAMPLE_ATTRIBUTE = "3";
      shellHook = ''
        EXAMPLE_HOOK="$(command -v cargo)"
        export PATH=${writeShellScriptBin "cargo" "exit 99"}/bin:"$PATH"
        [ "$(command -v cargo)" != "$EXAMPLE_HOOK" ] || exit 1
        # No newline follows this comment'';
    }).overrideAttrs
      {
        buildPhase = ''
          export HOME="$PWD"
          eval "$shellHook"
          [ "$(command -v cargo)" = ${cargo-dyndrv-shim}/bin/cargo ]
          [ "$EXAMPLE_HOOK" = "$(command -v cargo)" ]
          command -v cargo-dyndrv-run hello rustc cargo-clippy cargo-nextest
          [ "$EXAMPLE_COMPILER$EXAMPLE_ENV$EXAMPLE_ATTRIBUTE" = 123 ]
          specification="$CARGO_DYNDRV_BOOTSTRAP/environment.json"
          grep -qF '"forward_environment_names": ["CARGO_BUILD_TARGET", "EXAMPLE_COMPILER", "EXAMPLE_FORWARDED"]' "$specification"
          grep -qF '"fixed_environment_names": ["EXAMPLE_COMPILER"]' "$specification"
          [ "$CARGO_DYNDRV_MODE$CARGO_DYNDRV_AUTO_PROMOTE" = hybrid1 ]
          (CARGO_DYNDRV_MODE=nix CARGO_DYNDRV_AUTO_PROMOTE=0; eval "$shellHook"
           [ "$CARGO_DYNDRV_MODE$CARGO_DYNDRV_AUTO_PROMOTE" = nix0 ])
          [ "$(cargo --version)" = "$("$CARGO_DYNDRV_REAL_CARGO" --version)" ]
          cargo new --vcs none example
          cd example
          cargo metadata --offline --format-version 1 > "$out"
        '';
      };
}
