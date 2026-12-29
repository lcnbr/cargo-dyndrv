use eyre::bail;
use std::ffi::OsString;

fn main() -> eyre::Result<()> {
    let arguments: Vec<OsString> = std::env::args_os().skip(1).collect();
    match arguments.split_first() {
        Some((command, request)) if command == stock_compile::COMMAND => {
            stock_compile::run(request)
        }
        _ => bail!("usage: cargo-dyndrv-builder stock-compile REQUEST"),
    }
}
