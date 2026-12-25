//! Descriptor-relative operations. Child names are always single components.
use std::{
    ffi::{CStr, CString, OsStr, OsString},
    fs::{File, Metadata},
    io::{self, Write},
    os::{
        fd::{AsRawFd, FromRawFd, RawFd},
        unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::MetadataExt,
        },
    },
    path::Path,
};
pub fn uid() -> u32 {
    unsafe { libc::getuid() }
}
pub fn random() -> io::Result<String> {
    let mut b = [0; 16];
    getrandom::fill(&mut b).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(format!("{:032x}", u128::from_be_bytes(b)))
}
pub fn errno() -> *mut libc::c_int {
    // libc exposes per-thread errno through different functions on Darwin and Linux.
    #[cfg(target_os = "linux")]
    unsafe {
        libc::__errno_location()
    }
    #[cfg(target_os = "macos")]
    unsafe {
        libc::__error()
    }
}
pub fn cv(v: i32) -> io::Result<i32> {
    if v < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(v)
    }
}
pub fn cstr(s: &OsStr) -> io::Result<CString> {
    CString::new(s.as_bytes()).map_err(Into::into)
}
fn child(s: &OsStr) -> io::Result<CString> {
    if s.is_empty() || s == "." || s == ".." || s.as_bytes().contains(&b'/') {
        return Err(io::Error::other("unsafe path component"));
    }
    cstr(s)
}
pub fn same(a: &Metadata, b: &Metadata) -> bool {
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}
pub fn owned(m: &Metadata) -> io::Result<()> {
    if m.uid() != uid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "foreign owner",
        ));
    }
    Ok(())
}
pub fn openat(fd: RawFd, name: &CStr, flags: i32) -> io::Result<File> {
    // openat returns a fresh descriptor. The fourth argument is used only with O_CREAT.
    let raw = cv(unsafe {
        libc::openat(
            fd,
            name.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0o600 as libc::c_int,
        )
    })?;
    Ok(unsafe { File::from_raw_fd(raw) })
}
#[derive(Debug)]
pub struct Dir(pub File);
impl AsRawFd for Dir {
    fn as_raw_fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}
impl Dir {
    pub fn open(path: &Path, create: bool) -> io::Result<Self> {
        // Walk from a trusted root, never following a substituted parent.
        #[cfg(target_os = "macos")]
        let expanded;
        #[cfg(target_os = "macos")]
        let path = if path.starts_with("/tmp") || path.starts_with("/var") {
            expanded = Path::new("/private").join(path.strip_prefix("/").unwrap());
            &expanded
        } else {
            path
        };
        let root = if path.is_absolute() { c"/" } else { c"." };
        let mut d = Self(openat(libc::AT_FDCWD, root, libc::O_DIRECTORY)?);
        for part in path.components() {
            use std::path::Component;
            let name = match part {
                Component::Normal(n) => n,
                Component::ParentDir => OsStr::new(".."),
                _ => continue,
            };
            let c = cstr(name)?;
            let next = || openat(d.as_raw_fd(), &c, libc::O_DIRECTORY);
            d = Self(match next() {
                Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                    if let Err(e) = d.mkdir(name)
                        && e.kind() != io::ErrorKind::AlreadyExists
                    {
                        return Err(e);
                    }
                    next()?
                }
                res => res?,
            });
        }
        owned(&d.0.metadata()?)?;
        Ok(d)
    }
    pub fn secure(&self, mask: u32) -> io::Result<()> {
        if self.0.metadata()?.mode() & mask != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unsafe directory permissions",
            ));
        }
        Ok(())
    }
    pub fn mkdir(&self, n: impl AsRef<OsStr>) -> io::Result<()> {
        let n = child(n.as_ref())?;
        cv(unsafe { libc::mkdirat(self.as_raw_fd(), n.as_ptr(), 0o700) })?;
        Ok(())
    }
    pub fn dir(&self, n: impl AsRef<OsStr>, create: bool) -> io::Result<Self> {
        if create
            && let Err(e) = self.mkdir(n.as_ref())
            && e.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(e);
        }
        let f = openat(self.as_raw_fd(), &child(n.as_ref())?, libc::O_DIRECTORY)?;
        owned(&f.metadata()?)?;
        Ok(Self(f))
    }
    pub fn file(&self, n: impl AsRef<OsStr>, flags: i32) -> io::Result<File> {
        let f = openat(self.as_raw_fd(), &child(n.as_ref())?, flags)?;
        let m = f.metadata()?;
        owned(&m)?;
        if !m.is_file() || m.nlink() != 1 {
            return Err(io::Error::other("expected a private regular file"));
        }
        Ok(f)
    }
    pub fn read(&self, n: impl AsRef<OsStr>) -> io::Result<File> {
        self.file(n, libc::O_RDONLY)
    }
    pub fn new_file(&self, n: impl AsRef<OsStr>) -> io::Result<File> {
        self.file(n, libc::O_CREAT | libc::O_EXCL | libc::O_RDWR)
    }
    pub fn lockfile(&self, n: &str) -> io::Result<File> {
        self.file(n, libc::O_CREAT | libc::O_APPEND | libc::O_WRONLY)
    }
    pub fn remove(&self, n: impl AsRef<OsStr>, directory: bool) -> io::Result<()> {
        let n = child(n.as_ref())?;
        cv(unsafe {
            libc::unlinkat(
                self.as_raw_fd(),
                n.as_ptr(),
                if directory { libc::AT_REMOVEDIR } else { 0 },
            )
        })?;
        Ok(())
    }
    pub fn rename(&self, a: &str, b: &str) -> io::Result<()> {
        let (a, b) = (child(a.as_ref())?, child(b.as_ref())?);
        cv(unsafe { libc::renameat(self.as_raw_fd(), a.as_ptr(), self.as_raw_fd(), b.as_ptr()) })?;
        Ok(())
    }
    pub fn rename_exclusive(&self, a: &str, b: &str) -> io::Result<()> {
        let (a, b) = (child(a.as_ref())?, child(b.as_ref())?);
        let fd = self.as_raw_fd();
        // Publish a fully initialized directory in one operation, never
        // replacing even an empty directory at the final name.
        #[cfg(target_os = "linux")]
        let result =
            unsafe { libc::renameat2(fd, a.as_ptr(), fd, b.as_ptr(), libc::RENAME_NOREPLACE) };
        #[cfg(target_os = "macos")]
        let result =
            unsafe { libc::renameatx_np(fd, a.as_ptr(), fd, b.as_ptr(), libc::RENAME_EXCL) };
        cv(result)?;
        self.sync()
    }
    pub fn atomic(&self, n: &str, data: &[u8]) -> io::Result<()> {
        let tmp = format!(".{}.tmp", random()?);
        let mut f = self.new_file(&tmp)?;
        let publish = (|| {
            f.write_all(data)?;
            f.sync_all()?;
            self.rename(&tmp, n)
        })();
        if publish.is_err() {
            let _ = self.remove(&tmp, false);
        }
        publish?;
        self.sync()
    }
    pub fn sync(&self) -> io::Result<()> {
        match self.0.sync_all() {
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => Ok(()),
            r => r,
        }
    }
    pub fn names(&self) -> io::Result<Vec<OsString>> {
        use std::os::fd::IntoRawFd;
        let fd = openat(self.as_raw_fd(), c".", libc::O_DIRECTORY)?.into_raw_fd();
        // fdopendir owns fd on success. Copy d_name before the next readdir.
        unsafe {
            let stream = libc::fdopendir(fd);
            if stream.is_null() {
                let e = io::Error::last_os_error();
                libc::close(fd);
                return Err(e);
            }
            let mut names = vec![];
            loop {
                *errno() = 0;
                let e = libc::readdir(stream);
                if e.is_null() {
                    let err = *errno();
                    libc::closedir(stream);
                    if err != 0 {
                        return Err(io::Error::from_raw_os_error(err));
                    }
                    break;
                }
                let s = CStr::from_ptr((*e).d_name.as_ptr()).to_bytes();
                if s != b"." && s != b".." {
                    names.push(OsString::from_vec(s.to_vec()))
                }
            }
            names.sort_unstable();
            Ok(names)
        }
    }
}
