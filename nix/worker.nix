{
  lib,
  runCommand,
  runtimeShell,
  makeWrapper,
  python3,
  cargo,
  cargo-nextest,
  clippy,
  rustc,
  git,
  jujutsu,
}:
let
  python = python3.withPackages (ps: [ ps.tomli-w ]);
  pythonFiles = path: lib.fileset.fileFilter (file: lib.hasSuffix ".py" file.name) path;
  source = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      (pythonFiles ../worker)
      ../tests/worker/test_sources.py
      ../tests/worker/test_worker.py
      ../tests/worker/test_evidence.py
      ../tests/worker/test_shim.py
    ];
  };
  testsSource = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      (pythonFiles ../worker)
      (pythonFiles ../tests/worker)
    ];
  };
  # `bin/cargo` lives in its own package: installing the worker must never
  # replace a Cargo. The shim recognizes itself by resolving these links.
  cargoShim =
    runCommand "cargo-dyndrv-shim"
      {
        meta.mainProgram = "cargo";
        meta.platforms = lib.platforms.linux;
      }
      ''
        mkdir -p "$out/bin"
        ln -s ${worker}/bin/cargo-dyndrv-shim "$out/bin/cargo"
        ln -s ${worker}/bin/cargo-dyndrv-run "$out/bin/cargo-dyndrv-run"
      '';
  worker =
    runCommand "cargo-dyndrv-worker"
      {
        nativeBuildInputs = [
          makeWrapper
          python
          # Suites compare the shim and worker with the real commands.
          cargo
          cargo-nextest
          clippy
          rustc
          git
          jujutsu
        ];
        meta.mainProgram = "cargo-dyndrv-worker";
        meta.platforms = lib.platforms.linux;
        passthru = { inherit testsSource cargoShim; };
      }
      ''
        export PYTHONDONTWRITEBYTECODE=1
        tests=()
        for suite in test_sources test_worker test_evidence test_shim; do
          python3 ${source}/tests/worker/$suite.py &
          tests+=($!)
        done
        for test in "''${tests[@]}"; do
          wait "$test"
        done
        mkdir -p "$out/share/cargo-dyndrv" "$out/bin"
        cp ${source}/worker/*.py "$out/share/cargo-dyndrv/"
        makeWrapper ${python}/bin/python3 "$out/bin/cargo-dyndrv-worker" \
          --add-flags "$out/share/cargo-dyndrv/worker.py"
        makeWrapper ${python}/bin/python3 "$out/bin/cargo-dyndrv-evidence" \
          --add-flags "$out/share/cargo-dyndrv/evidence.py"
        # Isolated and without site packages: the caller's Python settings must not
        # reach the shim, nor the shim's interpreter settings the caller's Cargo.
        cat > "$out/bin/cargo-dyndrv-shim" <<EOF
        #!${runtimeShell}
        exec ${python3}/bin/python3 -IS $out/share/cargo-dyndrv/shim.py "\$@"
        EOF
        chmod +x "$out/bin/cargo-dyndrv-shim"
        ln -s cargo-dyndrv-shim "$out/bin/cargo-dyndrv-run"
      '';
in
worker
