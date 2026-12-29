//! The command line is a contract with every registered compiler derivation.
use std::process::{Command, Output};

fn builder(arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cargo-dyndrv-builder"))
        .args(arguments)
        .current_dir("/")
        .output()
        .unwrap()
}

#[test]
fn only_the_derivation_command_is_accepted() {
    let request = "/nix/store/00000000000000000000000000000000-stock-cargo-invocation.json";
    for arguments in [&[][..], &["--help"], &[request], &["hybrid-cargo", request]] {
        let output = builder(arguments);
        assert_eq!(output.status.code(), Some(1), "{arguments:?}");
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("stock-compile REQUEST"),
            "{arguments:?}"
        );
    }
    let output = builder(&["stock-compile", request]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("private Nix /build"));
}
