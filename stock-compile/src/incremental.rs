//! Each rustc-selected incremental child is an immutable input/output pair.
//! This half runs in the sandbox; the driver binds and delivers local state.
use crate::{CompilerOutput, digest, resolve_target_directory, scratch, store_path};
use eyre::bail;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fs::{self, File},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::MetadataExt,
    },
    path::{Path, PathBuf},
};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    pub directory: PathBuf,
    pub input: Option<PathBuf>,
    pub unit: String,
    pub observe: bool,
    pub child: Option<String>,
}

// Research-only observation. Keep old objects open so their inode numbers cannot
// be recycled; require a new session path and unchanged bytes after compilation.
// Production restoration does not pay this file hashing/descriptor overhead.
pub struct Products {
    files: BTreeMap<(u64, u64), (File, PathBuf, String)>,
    paths: BTreeSet<PathBuf>,
}

impl Products {
    fn paths(root: &Path, files: &mut Vec<PathBuf>) -> eyre::Result<()> {
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                Self::paths(&entry.path(), files)?;
            } else if kind.is_file() {
                let name = entry.file_name();
                if name.as_bytes().ends_with(b".o") || name.as_bytes().ends_with(b".pre-lto.bc") {
                    files.push(entry.path());
                }
            } else {
                bail!("incremental observer encountered an unsupported entry");
            }
        }
        Ok(())
    }

    pub fn capture(root: &Path) -> eyre::Result<Self> {
        let mut paths = Vec::new();
        Self::paths(root, &mut paths)?;
        let previous_paths = paths.iter().cloned().collect();
        let mut files = BTreeMap::new();
        for path in paths {
            let file = File::open(&path)?;
            let info = file.metadata()?;
            let digest = digest(&fs::read(&path)?);
            files.insert((info.dev(), info.ino()), (file, path, digest));
        }
        Ok(Self {
            files,
            paths: previous_paths,
        })
    }

    fn reused(&self, root: &Path) -> eyre::Result<Vec<serde_json::Value>> {
        let mut paths = Vec::new();
        Self::paths(root, &mut paths)?;
        let mut reused = Vec::new();
        for path in paths {
            let info = path.metadata()?;
            if let Some((_held_file, previous, digest)) = self.files.get(&(info.dev(), info.ino()))
                && !self.paths.contains(&path)
                && previous.parent() != path.parent()
                && *digest == crate::digest(&fs::read(&path)?)
            {
                reused.push(serde_json::json!({"before":previous,"after":path,"sha256":digest,"bytes":info.len()}));
            }
        }
        Ok(reused)
    }

    pub fn report(self, root: &Path) -> eyre::Result<()> {
        eprintln!(
            "DYNDRV_STOCK_INCREMENTAL_REUSE {}",
            serde_json::json!({
                "directory":root,"inputProducts":self.files.len(),"reusedProducts":self.reused(root)?,
                "method":"New session paths hard-linked to held pre-compile object descriptors with identical complete bytes"
            })
        );
        Ok(())
    }
}

impl State {
    pub fn from_args(
        args: &[OsString],
        target: &Path,
        output: &CompilerOutput,
    ) -> eyre::Result<Option<Self>> {
        let mut remaining = args.iter();
        let mut directory = None;
        while let Some(arg) = remaining.next() {
            let option = if arg == "-C" || arg == "--codegen" {
                remaining.next().map(|arg| arg.as_bytes())
            } else {
                arg.as_bytes()
                    .strip_prefix(b"-C")
                    .or_else(|| arg.as_bytes().strip_prefix(b"--codegen="))
            };
            if let Some(value) = option.and_then(|option| option.strip_prefix(b"incremental=")) {
                if value.is_empty() || directory.is_some() {
                    bail!("incremental output requires one nonempty directory");
                }
                directory = Some(PathBuf::from(OsString::from_vec(value.to_vec())));
            }
        }
        let Some(directory) = directory else {
            return Ok(None);
        };
        scratch(&directory)?;
        if !directory.starts_with(target)
            || directory.file_name() != Some(OsStr::new("incremental"))
            || resolve_target_directory(&directory)? != directory
        {
            bail!("incremental root must be a normalized directory inside target");
        }
        let CompilerOutput::Directory(artifacts) = output else {
            bail!("incremental compilation requires directory artifact output");
        };
        if directory.starts_with(artifacts) || artifacts.starts_with(&directory) {
            bail!("incremental state and compiler artifacts must be disjoint");
        }
        Ok(Some(Self {
            directory,
            input: None,
            unit: digest(&serde_json::to_vec(
                &args.iter().map(|a| a.as_bytes()).collect::<Vec<_>>(),
            )?),
            child: None,
            observe: false,
        }))
    }

    pub fn produced_child(root: &Path) -> eyre::Result<Option<String>> {
        source_wrap::validate_tree(root)?;
        let mut entries = fs::read_dir(root)?;
        let Some(entry) = entries.next() else {
            return Ok(None);
        };
        let entry = entry?;
        if !entry.file_type()?.is_dir() || entries.next().is_some() {
            bail!("one compiler must own at most one rustc incremental child");
        }
        Ok(Some(entry.file_name().into_string().map_err(|_| {
            eyre::eyre!("non-UTF8 rustc incremental child")
        })?))
    }

    pub fn validate_input(input: &Path) -> eyre::Result<()> {
        if input != store_path(input)?.join("incremental") {
            bail!("incremental input must belong to a compiler result");
        }
        Ok(())
    }

    pub fn restore(&self) -> eyre::Result<()> {
        fs::create_dir_all(self.directory.parent().unwrap())?;
        if let Some(input) = &self.input {
            Self::validate_input(input)?;
            if Self::produced_child(input)? != self.child {
                bail!("incremental restore child mismatch");
            }
            source_wrap::Materializer::Copy.materialize(
                input,
                &self.directory,
                &[source_wrap::Writable::Directory(&self.directory)],
            )?;
        } else {
            fs::create_dir(&self.directory)?;
        }
        Ok(())
    }

    pub fn publish(&self, output: &Path) -> eyre::Result<()> {
        let child = Self::produced_child(&self.directory)?;
        if self.child.is_some() && child != self.child {
            bail!("compiler changed its incremental child identity");
        }
        compile_wrap::publish(&self.directory, &output.join("incremental"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    fn root() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "dyndrv-incremental-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&path).unwrap();
        path
    }

    #[test]
    fn product_observer_requires_a_new_hard_link_and_unchanged_bytes() {
        let root = root();
        let old = root.join("old");
        let new = root.join("new");
        fs::create_dir(&old).unwrap();
        fs::create_dir(&new).unwrap();
        fs::write(old.join("reused.o"), "cached object").unwrap();
        let earlier = root.join("earlier");
        fs::create_dir(&earlier).unwrap();
        fs::hard_link(old.join("reused.o"), earlier.join("already-reused.o")).unwrap();
        let products = Products::capture(&root).unwrap();
        assert!(products.reused(&root).unwrap().is_empty());
        fs::copy(old.join("reused.o"), new.join("copied.o")).unwrap();
        assert!(products.reused(&root).unwrap().is_empty());
        fs::hard_link(old.join("reused.o"), new.join("reused.o")).unwrap();
        fs::remove_file(old.join("reused.o")).unwrap();
        assert_eq!(products.reused(&root).unwrap().len(), 1);
        fs::write(new.join("reused.o"), "changed object").unwrap();
        assert!(products.reused(&root).unwrap().is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cold_state_publishes_one_child_and_never_reuses_a_directory() {
        let root = root();
        let state = State {
            directory: root.join("target/incremental"),
            input: None,
            unit: "unit".into(),
            observe: false,
            child: None,
        };
        state.restore().unwrap();
        assert!(state.restore().is_err(), "cold state needs an empty root");
        let session = state.directory.join("fixture-child/session");
        fs::create_dir_all(&session).unwrap();
        fs::write(session.join("object.o"), "object").unwrap();
        let output = root.join("output");
        fs::create_dir(&output).unwrap();
        state.publish(&output).unwrap();
        assert_eq!(
            fs::read(output.join("incremental/fixture-child/session/object.o")).unwrap(),
            b"object"
        );
        fs::create_dir(state.directory.join("second-child")).unwrap();
        assert!(state.publish(&root.join("other")).is_err());
        assert!(State::validate_input(&output.join("incremental")).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn compiler_options_bind_one_disjoint_normalized_cargo_unit() {
        let root = root();
        let target = root.join("target");
        fs::create_dir(&target).unwrap();
        let directory = target.join("ci/incremental");
        let output = CompilerOutput::Directory(target.join("ci/deps"));
        let value = format!("incremental={}", directory.display());
        for args in [
            vec!["-C".into(), value.clone().into()],
            vec![format!("-C{value}").into()],
            vec!["--codegen".into(), value.clone().into()],
            vec![format!("--codegen={value}").into()],
        ] {
            assert_eq!(
                State::from_args(&args, &target, &output)
                    .unwrap()
                    .unwrap()
                    .directory,
                directory
            );
        }
        assert!(
            State::from_args(&["-Ccodegen-units=16".into()], &target, &output)
                .unwrap()
                .is_none()
        );
        for value in [
            String::new(),
            "relative".into(),
            target.to_string_lossy().into_owned(),
            root.join("outside/incremental")
                .to_string_lossy()
                .into_owned(),
            target
                .join("ci/incremental/../unit")
                .to_string_lossy()
                .into_owned(),
        ] {
            assert!(
                State::from_args(&[format!("-Cincremental={value}").into()], &target, &output)
                    .is_err()
            );
        }
        let args = vec![format!("-C{value}").into()];
        assert!(
            State::from_args(
                &args,
                &target,
                &CompilerOutput::Directory(directory.clone())
            )
            .is_err()
        );
        assert!(State::from_args(&args, &target, &CompilerOutput::Stdout).is_err());
        assert!(State::from_args(&[args[0].clone(), args[0].clone()], &target, &output).is_err());
        fs::create_dir_all(target.join("ci")).unwrap();
        std::os::unix::fs::symlink(&root, &directory).unwrap();
        assert!(State::from_args(&args, &target, &output).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
