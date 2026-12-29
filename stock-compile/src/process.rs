//! Child-process capture with streamed stderr.
use std::{
    io::{BufRead, BufReader, Read, Write},
    process::{Command, Stdio},
};

// Own the child until its pipes are drained and it is reaped. In particular,
// an early metadata decoder/import error must cancel the live Nix client.
pub struct CapturedProcess {
    child: std::process::Child,
    stdout: Option<std::thread::JoinHandle<std::io::Result<Vec<u8>>>>,
    stdin: Option<std::thread::JoinHandle<std::io::Result<()>>>,
    stderr: BufReader<std::process::ChildStderr>,
    bytes: Vec<u8>,
}

impl CapturedProcess {
    pub fn spawn(command: &mut Command, input: Option<Vec<u8>>) -> std::io::Result<Self> {
        let mut child = command
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdin = input.map(|input| {
            let mut pipe = child.stdin.take().unwrap();
            std::thread::spawn(move || pipe.write_all(&input))
        });
        let mut stdout = child.stdout.take().unwrap();
        let stdout = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            stdout.read_to_end(&mut bytes)?;
            Ok(bytes)
        });
        let stderr = BufReader::new(child.stderr.take().unwrap());
        Ok(Self {
            child,
            stdout: Some(stdout),
            stdin,
            stderr,
            bytes: Vec::new(),
        })
    }

    pub fn line(&mut self) -> std::io::Result<&[u8]> {
        let offset = self.bytes.len();
        self.stderr.read_until(b'\n', &mut self.bytes)?;
        Ok(&self.bytes[offset..])
    }

    pub fn finish(mut self) -> std::io::Result<std::process::Output> {
        let status = self.child.wait()?;
        let stdout = self
            .stdout
            .take()
            .unwrap()
            .join()
            .map_err(|_| std::io::Error::other("compiler stdout reader panicked"))??;
        if let Some(writer) = self.stdin.take() {
            match writer
                .join()
                .map_err(|_| std::io::Error::other("compiler stdin writer panicked"))?
            {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {}
                Err(error) => return Err(error),
            }
        }
        Ok(std::process::Output {
            status,
            stdout,
            stderr: std::mem::take(&mut self.bytes),
        })
    }
}

impl Drop for CapturedProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub(crate) fn children_cpu() -> std::io::Result<(f64, f64)> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: getrusage writes a complete rusage on success; the allocation
    // remains live and correctly aligned throughout the call.
    if unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, usage.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the successful call above initialized the complete value.
    let usage = unsafe { usage.assume_init() };
    let seconds = |value: libc::timeval| value.tv_sec as f64 + value.tv_usec as f64 / 1e6;
    Ok((seconds(usage.ru_utime), seconds(usage.ru_stime)))
}

pub fn monotonic_seconds() -> std::io::Result<f64> {
    let mut time = std::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: a successful clock_gettime initializes the live, aligned timespec.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, time.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the call above succeeded.
    let time = unsafe { time.assume_init() };
    Ok(time.tv_sec as f64 + time.tv_nsec as f64 / 1e9)
}

pub(crate) fn compiler_output(
    command: &mut Command,
    input: Option<Vec<u8>>,
    mut observe: impl FnMut(&[u8]) -> std::io::Result<()>,
) -> std::io::Result<std::process::Output> {
    // Drain compiler output while feeding input: neither pipe may block
    // the other. A compiler rejecting its options may close stdin early.
    let mut process = CapturedProcess::spawn(command, input)?;
    loop {
        let line = process.line()?;
        if line.is_empty() {
            break;
        }
        observe(line)?;
    }
    process.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiler_stdin_preserves_bytes_without_output_pipe_deadlock() {
        let input = vec![b'x'; 262_144];
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "head -c 131072 /dev/zero >&2; cat"]);
        let result = compiler_output(&mut command, Some(input.clone()), |_| Ok(())).unwrap();
        assert!(result.status.success());
        assert_eq!(result.stdout, input);
        assert_eq!(result.stderr, vec![0; 131_072]);
        let mut early_exit = Command::new("/bin/sh");
        early_exit.args(["-c", "exit 23"]);
        let result =
            compiler_output(&mut early_exit, Some(vec![0; 1_048_576]), |_| Ok(())).unwrap();
        assert_eq!(result.status.code(), Some(23));
    }

    #[test]
    fn abandoning_a_stream_kills_and_reaps_its_child() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "printf 'ready\\n' >&2; exec sleep 30"]);
        let mut process = CapturedProcess::spawn(&mut command, None).unwrap();
        let pid = process.child.id();
        assert_eq!(process.line().unwrap(), b"ready\n");
        drop(process);
        let mut status = 0;
        // SAFETY: status is a valid writeable integer; only our recorded child
        // PID is queried, and WNOHANG prevents waiting for any other process.
        assert_eq!(
            unsafe { libc::waitpid(pid as i32, &mut status, libc::WNOHANG) },
            -1
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }
}
