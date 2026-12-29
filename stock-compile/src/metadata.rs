//! Bounded, integrity-checked metadata delivery over stock Nix build logs.
use crate::{CompilerOutput, digest, scratch};
use data_encoding::BASE64;
use eyre::bail;
use serde::{Deserialize, Serialize};
use std::{fs, io::Write, path::PathBuf};

pub const PREFIX: &str = "DYNDRV_STOCK_METADATA ";
pub const CHUNK: usize = 16 * 1024;
pub const LIMIT: usize = 512 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", deny_unknown_fields)]
pub enum Frame {
    Start {
        path: PathBuf,
        size: usize,
        digest: String,
        notification: Vec<u8>,
    },
    Chunk {
        index: usize,
        data: String,
    },
    End,
}

/// Return the metadata file announced by one compiler message, if any.
pub fn announced_path(line: &[u8], output: &CompilerOutput) -> eyre::Result<Option<PathBuf>> {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
        return Ok(None);
    };
    if value["$message_type"] != "artifact" || value["emit"] != "metadata" {
        return Ok(None);
    }
    let Some(path) = value["artifact"].as_str() else {
        bail!("metadata notification lacks artifact path")
    };
    let path = PathBuf::from(path);
    scratch(&path)?;
    if !matches!(output, CompilerOutput::Directory(directory) if path.parent() == Some(directory.as_path()))
        || path
            .extension()
            .is_none_or(|extension| extension != "rmeta")
    {
        bail!("metadata notification escapes declared output");
    }
    Ok(Some(path))
}

/// Copy the metadata announced by one compiler message into the build log.
pub fn emit(line: &[u8], output: &CompilerOutput, log: &mut impl Write) -> eyre::Result<()> {
    let Some(path) = announced_path(line, output)? else {
        return Ok(());
    };
    if !path.symlink_metadata()?.is_file() {
        bail!("metadata must be a regular file")
    }
    let size = usize::try_from(path.metadata()?.len())?;
    if size > LIMIT {
        bail!("metadata exceeds transport limit")
    }
    let bytes = fs::read(&path)?;
    if bytes.len() != size {
        bail!("metadata changed while reading")
    }
    write_frame(
        &Frame::Start {
            path,
            size,
            digest: digest(&bytes),
            notification: line.to_vec(),
        },
        log,
    )?;
    for (index, bytes) in bytes.chunks(CHUNK).enumerate() {
        write_frame(
            &Frame::Chunk {
                index,
                data: BASE64.encode(bytes),
            },
            log,
        )?;
    }
    write_frame(&Frame::End, log)?;
    log.flush()?;
    Ok(())
}

fn write_frame(frame: &Frame, log: &mut impl Write) -> eyre::Result<()> {
    write!(log, "{PREFIX}")?;
    serde_json::to_writer(&mut *log, frame)?;
    log.write_all(b"\n")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TemporaryDirectory;

    // The driver's receiver tests decode the same frames.
    #[test]
    fn announcements_are_framed_and_other_messages_are_ignored() {
        let root = TemporaryDirectory::new();
        let output = CompilerOutput::Directory(root.0.clone());
        let path = root.0.join("libfixture.rmeta");
        fs::write(&path, vec![7; CHUNK + 1]).unwrap();
        let announce = |path: &std::path::Path| {
            serde_json::to_vec(&serde_json::json!({
                "$message_type": "artifact", "emit": "metadata", "artifact": path,
            }))
            .unwrap()
        };
        let mut log = Vec::new();
        for ignored in [b"warning: text\n".as_slice(), br#"{"emit":"link"}"#] {
            emit(ignored, &output, &mut log).unwrap();
        }
        assert!(log.is_empty());
        emit(&announce(&path), &output, &mut log).unwrap();
        let frames: Vec<Frame> = String::from_utf8(log)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line.strip_prefix(PREFIX).unwrap()).unwrap())
            .collect();
        assert!(matches!(
            frames.as_slice(),
            [
                Frame::Start { size, .. },
                Frame::Chunk { index: 0, .. },
                Frame::Chunk { index: 1, .. },
                Frame::End,
            ] if *size == CHUNK + 1
        ));
        for escaped in ["/tmp/elsewhere/libfixture.rmeta", "/etc/libfixture.rmeta"] {
            let line = announce(escaped.as_ref());
            assert!(emit(&line, &output, &mut Vec::new()).is_err(), "{escaped}");
        }
        assert!(emit(&announce(&root.0.join("a.rlib")), &output, &mut Vec::new()).is_err());
    }
}
