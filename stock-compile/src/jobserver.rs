//! Receive Cargo's existing jobserver pipe from the driver, outside the store.
//! The private same-user daemon must mount the driver's directory at ROOT.
use std::{
    io::{self, Write},
    mem::{self, MaybeUninit},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{net::UnixStream, process::CommandExt},
    },
    path::Path,
    process::Command,
};

pub const ROOT: &str = "/dyndrv-jobserver";

pub struct Pipe {
    fds: [OwnedFd; 2],
}

impl Pipe {
    /// Own both ends of one pipe, read end first.
    pub fn new(fds: [OwnedFd; 2]) -> io::Result<Self> {
        let pipe = Self { fds };
        pipe.validate()?;
        Ok(pipe)
    }

    pub fn fds(&self) -> &[OwnedFd; 2] {
        &self.fds
    }

    fn validate(&self) -> io::Result<()> {
        let mut identity = None;
        for (fd, access) in self.fds.iter().zip([libc::O_RDONLY, libc::O_WRONLY]) {
            let mut info = MaybeUninit::<libc::stat>::uninit();
            // SAFETY: the owned FD is live and fstat initializes info on success.
            if unsafe { libc::fstat(fd.as_raw_fd(), info.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: fstat succeeded above.
            let info = unsafe { info.assume_init() };
            // SAFETY: F_GETFL only reads flags from the live FD.
            let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
            if flags < 0 {
                return Err(io::Error::last_os_error());
            }
            let pair = (info.st_dev, info.st_ino);
            if info.st_mode & libc::S_IFMT != libc::S_IFIFO
                || flags & libc::O_ACCMODE != access
                || identity.is_some_and(|old| old != pair)
            {
                return Err(io::Error::other(
                    "jobserver requires matching read/write pipe ends",
                ));
            }
            identity = Some(pair);
        }
        Ok(())
    }

    pub fn same_user(peer: &UnixStream) -> io::Result<()> {
        let mut credentials = MaybeUninit::<libc::ucred>::uninit();
        let mut size = mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: the live socket, output buffer and length have their required types.
        if unsafe {
            libc::getsockopt(
                peer.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                credentials.as_mut_ptr().cast(),
                &mut size,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: getsockopt succeeded and Linux returns a ucred for SO_PEERCRED.
        if size as usize != mem::size_of::<libc::ucred>()
            || unsafe { credentials.assume_init().uid != libc::geteuid() }
        {
            return Err(io::Error::other(
                "jobserver requires a private same-user Nix builder",
            ));
        }
        Ok(())
    }

    pub fn receive_from(path: &Path, key: &str) -> io::Result<Self> {
        let mut peer = UnixStream::connect(path)?;
        Self::same_user(&peer)?;
        peer.write_all(key.as_bytes())?;
        let mut byte = 0u8;
        let mut vector = libc::iovec {
            iov_base: (&mut byte as *mut u8).cast(),
            iov_len: 1,
        };
        let mut control = [0usize; 8];
        // SAFETY: an all-zero msghdr is valid before assigning its pointer fields.
        let mut message: libc::msghdr = unsafe { mem::zeroed() };
        message.msg_iov = &mut vector;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = mem::size_of_val(&control);
        // SAFETY: all buffers are live, correctly sized and aligned through recvmsg.
        let count =
            unsafe { libc::recvmsg(peer.as_raw_fd(), &mut message, libc::MSG_CMSG_CLOEXEC) };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut fds = Vec::new();
        // SAFETY: recvmsg initialized the ancillary headers. Immediately own every
        // received FD, including malformed/excess responses, so rejection closes it.
        unsafe {
            let mut header = libc::CMSG_FIRSTHDR(&message);
            while !header.is_null() {
                if (*header).cmsg_level == libc::SOL_SOCKET
                    && (*header).cmsg_type == libc::SCM_RIGHTS
                {
                    let bytes = (*header)
                        .cmsg_len
                        .saturating_sub(libc::CMSG_LEN(0) as usize);
                    for i in 0..bytes / mem::size_of::<RawFd>() {
                        fds.push(OwnedFd::from_raw_fd(
                            *libc::CMSG_DATA(header).cast::<RawFd>().add(i),
                        ));
                    }
                }
                header = libc::CMSG_NXTHDR(&message, header);
            }
        }
        if count != 1 || byte != b'P' || message.msg_flags & libc::MSG_CTRUNC != 0 || fds.len() != 2
        {
            return Err(io::Error::other("invalid jobserver descriptor response"));
        }
        Self::new(fds.try_into().unwrap())
    }

    pub fn receive(key: &str) -> io::Result<Self> {
        Self::receive_from(&Path::new(ROOT).join(key), key)
    }

    pub fn configure(&self, command: &mut Command) {
        let [read, write] = self.fds.each_ref().map(AsRawFd::as_raw_fd);
        command.env(
            "CARGO_MAKEFLAGS",
            format!("-j --jobserver-fds={read},{write} --jobserver-auth={read},{write}"),
        );
        // SAFETY: this child-only callback uses only async-signal-safe fcntl.
        // Pipe remains live through spawn; the parent's CLOEXEC bits stay intact.
        unsafe {
            command.pre_exec(move || {
                for fd in [read, write] {
                    if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TemporaryDirectory;
    use std::{io::Read, os::unix::net::UnixListener, thread};

    fn pipe() -> [OwnedFd; 2] {
        let mut fds = [-1; 2];
        // SAFETY: pipe2 initializes both FD slots on success; this helper owns them.
        assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
        fds.map(|fd| unsafe { OwnedFd::from_raw_fd(fd) })
    }

    #[test]
    fn pipes_require_matching_read_and_write_ends() {
        Pipe::new(pipe()).unwrap();
        let [read, write] = pipe();
        let [other_read, other_write] = pipe();
        assert!(Pipe::new([write, read]).is_err());
        let [read, _write] = pipe();
        assert!(Pipe::new([read, other_write]).is_err());
        assert!(Pipe::new([other_read.try_clone().unwrap(), other_read]).is_err());
        let (left, right) = UnixStream::pair().unwrap();
        assert!(Pipe::new([left.into(), right.into()]).is_err());
    }

    #[test]
    fn responses_without_descriptors_are_rejected() {
        let root = TemporaryDirectory::new();
        let path = root.0.join("socket");
        for response in [b"P".as_slice(), b""] {
            let listener = UnixListener::bind(&path).unwrap();
            let server = thread::spawn(move || {
                let (mut peer, _) = listener.accept().unwrap();
                let mut request = [0; 3];
                peer.read_exact(&mut request).unwrap();
                peer.write_all(response).unwrap();
                request
            });
            assert!(Pipe::receive_from(&path, "key").is_err());
            assert_eq!(&server.join().unwrap(), b"key");
            std::fs::remove_file(&path).unwrap();
        }
    }
}
