# A `mkShell` whose `cargo` compiles through cargo-dyndrv.
{
  lib,
  mkShell,
  cargo-dyndrv-shim,
  mkDyndrvBootstrap,
}:
{
  # A prebuilt bootstrap; by default one is built from the arguments below.
  bootstrap ? null,
  # Defaults for the shell. Values already exported by the user win.
  mode ? "hybrid",
  autoPromote ? false,
  ...
}@args:
let
  own = [
    "bootstrap"
    "mode"
    "autoPromote"
  ];
  bootstrapArguments = lib.functionArgs mkDyndrvBootstrap;
  # Native inputs belong to both the shell and the compiler environment.
  shared = [
    "name"
    "nativeBuildInputs"
    "buildInputs"
  ];
  selected =
    if bootstrap != null then
      bootstrap
    else
      mkDyndrvBootstrap (removeAttrs (lib.intersectAttrs bootstrapArguments args) [ "name" ]);
  shellArguments = removeAttrs args (
    own ++ lib.subtractLists shared (lib.attrNames bootstrapArguments)
  );

  toolchain = selected.toolchain or null;
  nextest = selected.nextest or null;
  prependShim = ''
    export PATH=${lib.makeBinPath [ cargo-dyndrv-shim ]}:"$PATH"
  '';
  # A prebuilt bootstrap without metadata still exposes its tools.
  realCargo = if toolchain != null then "${toolchain}/bin/cargo" else "${selected}/tools/bin/cargo";
in
mkShell (
  shellArguments
  // {
    packages = [
      (lib.hiPrio cargo-dyndrv-shim)
    ]
    ++ lib.optional (toolchain != null) toolchain
    ++ lib.optional (nextest != null) nextest
    ++ args.packages or [ ];

    # Delegated commands (`cargo doc`, ...) need the same native settings.
    env =
      removeAttrs (lib.mapAttrs (_: toString) (args.extraCompilerEnv or { })) (
        [ "PATH" ] ++ lib.attrNames shellArguments
      )
      // (args.env or { })
      // {
        CARGO_DYNDRV_BOOTSTRAP = "${selected}";
        CARGO_DYNDRV_REAL_CARGO = realCargo;
      };

    # The caller's hook already sees the shim, and may put another Cargo first.
    shellHook = ''
      ${prependShim}
      export CARGO_DYNDRV_MODE="''${CARGO_DYNDRV_MODE:-${mode}}"
      export CARGO_DYNDRV_AUTO_PROMOTE="''${CARGO_DYNDRV_AUTO_PROMOTE:-${
        if autoPromote then "1" else "0"
      }}"
    ''
    + args.shellHook or ""
    + "\n"
    + prependShim;

    passthru = (args.passthru or { }) // {
      bootstrap = selected;
    };
  }
)
