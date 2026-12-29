//! The immutable compiler request shared by the driver and the sandbox builder.
//! Its serialized bytes are an input of every compiler derivation.
use crate::{incremental, scratch};
use eyre::bail;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Invocation {
    pub trees: BTreeMap<PathBuf, PathBuf>,
    pub source: PathBuf,
    pub target: PathBuf,
    pub cwd: PathBuf,
    pub output: CompilerOutput,
    pub incremental: Option<incremental::State>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hybrid: bool,
    pub jobserver: bool,
    pub source_overlay: bool,
    #[serde(default)]
    pub private_target: bool,
    pub program: Vec<u8>,
    pub arguments: Vec<Vec<u8>>,
    pub stdin: Option<Vec<u8>>,
    pub environment: Vec<(Vec<u8>, Vec<u8>)>,
    // Original Cargo path -> immutable Nix input, including transitive files.
    pub dependencies: BTreeMap<PathBuf, PathBuf>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub enum CompilerOutput {
    Directory(PathBuf),
    File(PathBuf),
    Stdout,
}

impl CompilerOutput {
    pub fn from_args(args: &[OsString], target: &Path) -> eyre::Result<Self> {
        let mut output = None;
        let mut remaining = args.iter();
        while let Some(arg) = remaining.next() {
            let candidate = if arg == "--out-dir" {
                Self::Directory(
                    remaining
                        .next()
                        .ok_or_else(|| eyre::eyre!("missing output directory"))?
                        .into(),
                )
            } else if arg == "-o" {
                match remaining
                    .next()
                    .ok_or_else(|| eyre::eyre!("missing output file"))?
                {
                    path if path == "-" => Self::Stdout,
                    path => Self::File(path.into()),
                }
            } else {
                continue;
            };
            if output.replace(candidate).is_some() {
                bail!("multiple compiler output locations are not supported");
            }
        }
        let output =
            output.ok_or_else(|| eyre::eyre!("compiler lacks an explicit output location"))?;
        output.validate(target)?;
        // The observed rustix probes emit metadata only. Other explicit emit
        // layouts need their own artifact contract, including side outputs.
        if !matches!(output, Self::Directory(_))
            && args
                .iter()
                .filter(|arg| arg.as_bytes().starts_with(b"--emit"))
                .map(OsString::as_os_str)
                .collect::<Vec<_>>()
                != [OsStr::new("--emit=metadata")]
        {
            bail!("explicit file/stdout output currently requires --emit=metadata");
        }
        Ok(output)
    }

    pub fn validate(&self, target: &Path) -> eyre::Result<()> {
        let path = match self {
            Self::Directory(path) | Self::File(path) => path,
            Self::Stdout => return Ok(()),
        };
        scratch(path)?;
        if !path.starts_with(target) || path == target {
            bail!("compiler output must be inside the Cargo target");
        }
        Ok(())
    }

    pub fn directory(&self) -> Option<&Path> {
        match self {
            Self::Directory(path) => Some(path),
            Self::File(path) => path.parent(),
            Self::Stdout => None,
        }
    }

    fn writable<'a>(&'a self, root: &Path, cwd: &'a Path) -> Option<source_wrap::Writable<'a>> {
        match self {
            Self::Directory(path) if path.starts_with(root) => {
                Some(source_wrap::Writable::Directory(path))
            }
            Self::File(path) if path.starts_with(root) => Some(source_wrap::Writable::File(path)),
            Self::Stdout if cwd.starts_with(root) => {
                Some(source_wrap::Writable::ScratchDirectory(cwd))
            }
            _ => None,
        }
    }
}

impl Invocation {
    pub fn writable<'a>(&'a self, root: &Path) -> Vec<source_wrap::Writable<'a>> {
        let mut writable = Vec::new();
        if self.target.starts_with(root) && self.target != root {
            // The source image has an empty target placeholder. Generated trees
            // are materialized beneath it and verified independently below.
            writable.push(if self.private_target {
                source_wrap::Writable::EmptyDirectory(&self.target)
            } else {
                source_wrap::Writable::Directory(&self.target)
            });
            if matches!(self.output, CompilerOutput::Stdout)
                && self.cwd.starts_with(root)
                && !self.cwd.starts_with(&self.target)
            {
                writable.push(source_wrap::Writable::ScratchDirectory(&self.cwd));
            }
        } else if let Some(output) = self.output.writable(root, &self.cwd) {
            writable.push(output);
        }
        writable
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::digest;

    #[test]
    fn private_target_policy_is_explicit_and_only_selects_the_workspace_placeholder() {
        let source = PathBuf::from("/build/source");
        let target = source.join("target");
        let generated = target.join("generated");
        let mut invocation = Invocation {
            trees: BTreeMap::new(),
            source: source.clone(),
            target: target.clone(),
            cwd: source.clone(),
            output: CompilerOutput::Stdout,
            incremental: None,
            hybrid: false,
            jobserver: false,
            source_overlay: true,
            private_target: false,
            program: Vec::new(),
            arguments: Vec::new(),
            stdin: None,
            environment: Vec::new(),
            dependencies: BTreeMap::new(),
        };
        let copying = serde_json::to_vec(&invocation).unwrap();
        let request = serde_json::to_value(&invocation).unwrap();
        assert!(request.get("artifact_delivery").is_none());
        assert!(matches!(
            invocation.writable(&source).as_slice(),
            [source_wrap::Writable::Directory(path), source_wrap::Writable::ScratchDirectory(cwd)]
                if **path == target && **cwd == source
        ));
        invocation.private_target = true;
        let private = serde_json::to_vec(&invocation).unwrap();
        assert_ne!(digest(&copying), digest(&private));
        assert!(
            serde_json::from_slice::<Invocation>(&private)
                .unwrap()
                .private_target
        );
        assert!(matches!(
            invocation.writable(&source).as_slice(),
            [source_wrap::Writable::EmptyDirectory(path), source_wrap::Writable::ScratchDirectory(cwd)]
                if **path == target && **cwd == source
        ));
        invocation.output = CompilerOutput::Directory(generated.join("outputs"));
        assert!(matches!(
            invocation.writable(&generated).as_slice(),
            [source_wrap::Writable::Directory(path)] if path.starts_with(&generated)
        ));
        invocation.output = CompilerOutput::File(generated.join("output"));
        assert!(matches!(
            invocation.writable(&generated).as_slice(),
            [source_wrap::Writable::File(_)]
        ));
        invocation.target = PathBuf::from("/build/external-target");
        invocation.output = CompilerOutput::Directory(invocation.target.join("deps"));
        assert!(invocation.writable(&source).is_empty());
    }

    // The request is hashed into every derivation. A changed encoding rebuilds all
    // cached units even when the compiler command is the same.
    #[test]
    fn request_encoding_is_stable_and_rejects_unknown_fields() {
        let encoded = r#"{"trees":{"/build/source":"/nix/store/source"},"source":"/build/source","target":"/build/target","cwd":"/build/source","output":{"Directory":"/build/target/deps"},"incremental":{"directory":"/build/target/incremental","input":null,"unit":"unit","observe":false,"child":null},"hybrid":true,"jobserver":false,"source_overlay":false,"private_target":false,"program":[114],"arguments":[[97]],"stdin":null,"environment":[[[78],[118]]],"dependencies":{}}"#;
        let mut invocation: Invocation = serde_json::from_str(encoded).unwrap();
        assert_eq!(serde_json::to_string(&invocation).unwrap(), encoded);
        invocation.hybrid = false;
        assert_eq!(
            serde_json::to_string(&invocation).unwrap(),
            encoded.replace(r#""hybrid":true,"#, "")
        );
        let unknown = encoded.replacen("\"trees\"", "\"unknown\":0,\"trees\"", 1);
        assert!(serde_json::from_str::<Invocation>(&unknown).is_err());
    }

    #[test]
    fn explicit_probe_outputs_require_one_owned_location_and_metadata_only() {
        let parse = |args: &[&str]| {
            CompilerOutput::from_args(
                &args.iter().map(OsString::from).collect::<Vec<_>>(),
                Path::new("/tmp/target"),
            )
        };
        assert!(matches!(
            parse(&["--emit=metadata", "-o", "-"]).unwrap(),
            CompilerOutput::Stdout
        ));
        assert!(matches!(
            parse(&["--emit=metadata", "-o", "/tmp/target/out/probe"]).unwrap(),
            CompilerOutput::File(_)
        ));
        assert!(matches!(
            parse(&["--out-dir", "/tmp/target/deps"]).unwrap(),
            CompilerOutput::Directory(_)
        ));
        for args in [
            vec!["--emit=metadata", "-o"],
            vec!["--emit=metadata", "-o", "relative"],
            vec!["--emit=metadata", "-o", "/tmp/elsewhere"],
            vec!["--emit=metadata", "-o", "/tmp/target/../escape"],
            vec!["--emit=metadata", "-o", "/tmp/target"],
            vec!["--emit=metadata", "-o", "-", "--out-dir", "/tmp/target/out"],
            vec!["--emit=metadata", "-o", "-", "-o", "-"],
            vec!["--emit=metadata,link", "-o", "-"],
            vec!["--emit=metadata", "--emit=metadata=/tmp/other", "-o", "-"],
            vec!["--crate-type=rlib", "-o", "-"],
        ] {
            assert!(parse(&args).is_err(), "{args:?}");
        }
    }
}
