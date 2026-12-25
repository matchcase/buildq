use crate::{
    config::{Settings, var},
    error::*,
    fs,
};
use std::{io, path::Path};
pub const GB: f64 = 1_000_000_000.;
pub fn free(p: &Path) -> io::Result<u128> {
    let p = fs::cstr(p.as_os_str())?;
    // statvfs fills the entire result on success.
    unsafe {
        let mut s = std::mem::zeroed();
        fs::cv(libc::statvfs(p.as_ptr(), &mut s))?;
        Ok(s.f_bavail as u128 * s.f_frsize as u128)
    }
}
pub fn number(s: &str) -> Result<f64> {
    s.parse::<f64>()
        .ok()
        .filter(|x| x.is_finite())
        .ok_or_else(|| usage(format!("invalid disk threshold {s:?}")))
}
pub struct Gate {
    floor: f64,
    warn: f64,
    key: &'static str,
}
impl Gate {
    pub fn new(lane: &str) -> Result<Self> {
        let (key, default) = if lane == "fast" {
            ("BUILDQ_FAST_MIN_FREE_GB", 2.)
        } else {
            ("BUILDQ_MIN_FREE_GB", 10.)
        };
        let read = |k, d| {
            var(k).map_or(Ok(d), |v| {
                number(&v.to_string_lossy()).map_err(|e| e.context(k))
            })
        };
        Ok(Self {
            floor: read(key, default)?,
            warn: read("BUILDQ_WARN_FREE_GB", 40.)?,
            key,
        })
    }
    pub fn check(&self, s: &Settings) -> Result<()> {
        if self.floor <= 0. {
            return Ok(());
        }
        let mut p = s.cwd.join(var("CARGO_TARGET_DIR").unwrap_or_default());
        while matches!(p.try_exists(), Ok(false)) {
            if !p.pop() {
                return Ok(());
            }
        }
        let Ok(bytes) = free(&p) else { return Ok(()) };
        let msg = format!("{} has {:.1} GB available", p.display(), bytes as f64 / GB);
        if (bytes as f64) < self.floor * GB {
            return Err(temp(format!(
                "{msg}, below {}={} GB. Clean up space or use --fast for small checks.",
                self.key, self.floor
            )));
        }
        if (bytes as f64) < self.warn * GB {
            warn(format!("{msg}, consider cargo-prune"))
        }
        Ok(())
    }
}
