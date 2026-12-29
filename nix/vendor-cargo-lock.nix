# The default `vendor_expression`. The worker evaluates it impurely for every
# new lockfile; the result depends only on these arguments and the lock bytes.
{
  nixpkgs,
  system,
  outputHashes ? { },
}:
let
  pkgs = import nixpkgs {
    inherit system;
    config = { };
    overlays = [ ];
  };
  vendor = pkgs.rustPlatform.importCargoLock {
    lockFileContents = builtins.readFile (/. + builtins.getEnv "CARGO_DYNDRV_CARGO_LOCK");
    inherit outputHashes;
    # A lockfile pins Git dependencies to a commit, so hashes are optional.
    allowBuiltinFetchGit = true;
  };
in
# The worker reads `config.toml` with absolute directories, and requires each
# entry of a source directory to be a package. Resolving the package links keeps
# every package an independent store path.
pkgs.runCommand "cargo-dyndrv-vendor" { } ''
  mkdir -p "$out/packages"
  for package in ${vendor}/*; do
    if [ -d "$package" ]; then
      ln -s "$(readlink -f "$package")" "$out/packages/''${package##*/}"
    fi
  done
  substitute ${vendor}/.cargo/config.toml "$out/config.toml" \
    --replace-fail 'directory = "cargo-vendor-dir"' "directory = \"$out/packages\""
''
