# The executable that Nix runs for every compiler derivation. Its store path is
# part of every cached compiler key, so its source must contain nothing that
# changes with the driver: not the workspace manifest, lock file or other crates.
{ lib, rustPlatform }:
rustPlatform.buildRustPackage (finalAttrs: {
  pname = "cargo-dyndrv-builder";
  version = "0.1.0";

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../stock-compile
      ../source-wrap
      ../compile-wrap
    ];
  };
  sourceRoot = "${finalAttrs.src.name}/stock-compile";
  cargoLock.lockFile = ../stock-compile/Cargo.lock;

  checkFlags = [ "--test-threads=1" ];

  meta.mainProgram = "cargo-dyndrv-builder";
})
