use crate::{error::*, fs::uid};
use std::{
    env,
    ffi::{CStr, OsString},
    path::PathBuf,
};
pub fn var(k: &str) -> Option<OsString> {
    env::var_os(k).filter(|v| !v.is_empty())
}
pub fn account_home() -> Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut buf = vec![0u8; 16384];
    loop {
        // The passwd pointers borrow buf until the path is copied.
        unsafe {
            let mut user = std::mem::zeroed();
            let mut found = std::ptr::null_mut();
            let e = libc::getpwuid_r(
                uid(),
                &mut user,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut found,
            );
            if e == libc::ERANGE {
                buf.resize(buf.len() * 2, 0);
                continue;
            }
            if e != 0 || found.is_null() || user.pw_dir.is_null() {
                return Err(fail("cannot resolve account home"));
            }
            return Ok(std::ffi::OsStr::from_bytes(CStr::from_ptr(user.pw_dir).to_bytes()).into());
        }
    }
}
pub struct Settings {
    pub cwd: PathBuf,
    pub base: PathBuf,
    pub remote: bool,
}
impl Settings {
    pub fn new() -> Result<Self> {
        let cwd = env::current_dir()?;
        let base = match var("BUILDQ_STATE") {
            Some(v) => cwd.join(v),
            None => account_home()?.join(".local/state/buildq"),
        };
        if base.file_name().is_none() {
            return Err(usage("invalid state path"));
        }
        Ok(Self {
            cwd,
            base,
            remote: var("BUILDQ_REMOTE").is_some(),
        })
    }
    pub fn path(&self, lane: &str) -> PathBuf {
        let mut name = self.base.file_name().unwrap().to_owned();
        if lane != "main" {
            name.push(format!("-{lane}"))
        }
        self.base.with_file_name(name)
    }
}
