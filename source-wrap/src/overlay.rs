//! Private Linux mounts owned by one single-threaded compiler builder.
use super::{Materializer, Writable};
use std::{
    ffi::{CString, c_char, c_int, c_ulong, c_void},
    fs, io,
    os::unix::ffi::OsStrExt,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
};

// Keep the standalone source helper std-only, as required by makeHelper.
unsafe extern "C" {
    fn unshare(flags: c_int) -> c_int;
    fn getuid() -> u32;
    fn getgid() -> u32;
    fn open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn close(fd: c_int) -> c_int;
    fn chdir(path: *const c_char) -> c_int;
    fn mount(
        source: *const c_char,
        target: *const c_char,
        filesystem: *const c_char,
        flags: c_ulong,
        data: *const c_void,
    ) -> c_int;
}

const CLONE_NEWUSER: c_int = 0x10000000;
const CLONE_NEWNS: c_int = 0x00020000;
const MS_BIND: c_ulong = 4096;
const MS_REC: c_ulong = 16384;
const MS_PRIVATE: c_ulong = 262144;
const O_WRONLY: c_int = 1;

pub struct Mounts {
    root: PathBuf,
    next: usize,
}

impl Mounts {
    pub(super) fn new(root: &Path) -> io::Result<Self> {
        if std::env::current_dir()? != Path::new("/build")
            || root.parent() != Some(Path::new("/build"))
            || root.file_name().is_none()
        {
            return Err(io::Error::other("overlay requires a private /build owner"));
        }
        // A builder may only use an exclusively created mount owner.
        fs::create_dir(root)?;
        private_namespace()?;
        Ok(Self {
            root: root.into(),
            next: 0,
        })
    }

    pub(super) fn materialize(
        &mut self,
        source: &Path,
        destination: &Path,
        writable: &[Writable<'_>],
    ) -> io::Result<()> {
        if !source.starts_with("/nix/store")
            || source == Path::new("/nix/store")
            || !["/build", "/tmp"]
                .iter()
                .any(|root| destination.starts_with(root) && destination != Path::new(root))
        {
            return Err(io::Error::other(
                "overlay requires an immutable store input and private /build or /tmp destination",
            ));
        }
        if source.starts_with(&self.root)
            || self.root.starts_with(source)
            || destination.starts_with(&self.root)
            || self.root.starts_with(destination)
        {
            return Err(io::Error::other(
                "overlay state overlaps source or destination",
            ));
        }
        let state = self.root.join(self.next.to_string());
        self.next += 1;
        fs::create_dir(&state)?;
        let upper = state.join("upper");
        fs::create_dir(&upper)?;
        Materializer::prepare_upper(source, destination, &upper, writable)?;
        mount_overlay(source, destination, &state, None)
    }

    pub(super) fn empty_directory(&mut self, destination: &Path) -> io::Result<()> {
        // Materializer validated an empty immutable placeholder before mounting
        // its source tree. Check the live slot too: never hide generated inputs.
        let info = fs::symlink_metadata(destination)?;
        if !info.is_dir() || fs::read_dir(destination)?.next().is_some() {
            return Err(io::Error::other(
                "private output slot is not an empty directory",
            ));
        }
        let storage = self.root.join(self.next.to_string());
        self.next += 1;
        fs::create_dir(&storage)?;
        fs::set_permissions(&storage, info.permissions())?;
        bind_directory(&storage, destination)
    }
}

pub fn mount_overlay(
    source: &Path,
    destination: &Path,
    state: &Path,
    mask: Option<&Path>,
) -> io::Result<()> {
    let upper = state.join("upper");
    let work = state.join("work");
    fs::create_dir_all(&upper)?;
    fs::create_dir(&work)?;
    // mount(2)'s option list uses commas and colons as delimiters. Reject
    // ambiguous paths instead of allowing them to select another input.
    let mut options = b"lowerdir=".to_vec();
    let layers = mask.into_iter().map(|path| (path, b":".as_slice())).chain([
        (source, b",upperdir=".as_slice()),
        (&upper, b",workdir="),
        (&work, b""),
    ]);
    for (path, suffix) in layers {
        let bytes = path.as_os_str().as_bytes();
        if bytes.iter().any(|b| matches!(b, b',' | b':' | b'\\' | 0)) {
            return Err(io::Error::other("unsupported overlay path delimiter"));
        }
        options.extend_from_slice(bytes);
        options.extend_from_slice(suffix);
    }
    options.extend_from_slice(b",userxattr");
    let options = CString::new(options)?;
    let target = CString::new(destination.as_os_str().as_bytes())?;
    fs::create_dir(destination)?;
    // SAFETY: the option and target buffers live for the synchronous call.
    // The private namespace was established by new; the lower input is
    // immutable, and exclusively owned upper/work directories hold writes.
    if unsafe {
        mount(
            c"overlay".as_ptr(),
            target.as_ptr(),
            c"overlay".as_ptr(),
            0,
            options.as_ptr().cast(),
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

struct Namespace {
    uid_map: Vec<u8>,
    gid_map: Vec<u8>,
}

impl Namespace {
    fn new() -> Self {
        // SAFETY: these calls read process credentials without pointer arguments.
        let (uid, gid) = unsafe { (getuid(), getgid()) };
        Self {
            uid_map: format!("{uid} {uid} 1\n").into_bytes(),
            gid_map: format!("{gid} {gid} 1\n").into_bytes(),
        }
    }

    fn write_map(path: &std::ffi::CStr, value: &[u8]) -> io::Result<()> {
        // SAFETY: the path is NUL terminated. Opening the procfs map requires
        // only O_WRONLY, with no mode argument.
        let fd = unsafe { open(path.as_ptr(), O_WRONLY) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the descriptor is owned by this function and value is live.
        let written = unsafe { write(fd, value.as_ptr().cast(), value.len()) };
        let result = if written < 0 {
            Err(io::Error::last_os_error())
        } else if written as usize != value.len() {
            Err(io::ErrorKind::WriteZero.into())
        } else {
            Ok(())
        };
        // SAFETY: fd was opened above and has no other owner.
        unsafe { close(fd) };
        result
    }

    fn enter(&self) -> io::Result<()> {
        // SAFETY: unshare changes only the calling thread. The caller is a
        // standalone launcher or the single-threaded child after fork.
        if unsafe { unshare(CLONE_NEWUSER | CLONE_NEWNS) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Self::write_map(c"/proc/self/uid_map", &self.uid_map)?;
        Self::write_map(c"/proc/self/setgroups", b"deny\n")?;
        Self::write_map(c"/proc/self/gid_map", &self.gid_map)?;
        // SAFETY: the mount propagation change stays inside this namespace.
        if unsafe {
            mount(
                std::ptr::null(),
                c"/".as_ptr(),
                std::ptr::null(),
                MS_REC | MS_PRIVATE,
                std::ptr::null(),
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

pub fn private_namespace() -> io::Result<()> {
    if fs::read_dir("/proc/self/task")?.count() != 1 {
        return Err(io::Error::other("overlay owner must be single-threaded"));
    }
    Namespace::new().enter()
}

pub fn bind_for_command(
    command: &mut Command,
    source: &Path,
    target: &Path,
    cwd: &Path,
) -> io::Result<()> {
    let namespace = Namespace::new();
    let source = CString::new(source.as_os_str().as_bytes())?;
    let target = CString::new(target.as_os_str().as_bytes())?;
    let cwd = CString::new(cwd.as_os_str().as_bytes())?;
    // SAFETY: the child uses only syscalls and their errno after fork. All
    // buffers come from the parent and remain live through the callback.
    unsafe {
        command.pre_exec(move || {
            namespace.enter()?;
            bind(&source, &target)?;
            // The inherited cwd descriptor still refers to the original mount.
            if chdir(cwd.as_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(())
}

pub fn bind_directory(source: &Path, target: &Path) -> io::Result<()> {
    let source = CString::new(source.as_os_str().as_bytes())?;
    let target = CString::new(target.as_os_str().as_bytes())?;
    bind(&source, &target)
}

fn bind(source: &std::ffi::CStr, target: &std::ffi::CStr) -> io::Result<()> {
    // SAFETY: both strings live through mount. Callers own a private mount namespace.
    if unsafe {
        mount(
            source.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            MS_BIND | MS_REC,
            std::ptr::null(),
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::bind_for_command;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::process::Command;

    #[test]
    fn prepared_child_bind_rejects_nul_paths_before_forking() {
        let mut command = Command::new("unused");
        let invalid = Path::new(OsStr::from_bytes(b"/workspace\0suffix"));
        assert!(
            bind_for_command(
                &mut command,
                invalid,
                Path::new("/build/source"),
                Path::new("/")
            )
            .is_err()
        );
    }
}
