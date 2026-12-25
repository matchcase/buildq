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

#[cfg(any(target_os = "linux", test))]
fn parse_mem(data: &str) -> Option<u64> {
    let mut lines = data.lines().filter_map(|l| l.strip_prefix("MemAvailable:"));
    let mut it = lines.next()?.split_whitespace();
    let raw = it.next()?;
    if lines.next().is_some()
        || !raw.bytes().all(|b| b.is_ascii_digit())
        || it.next() != Some("kB")
        || it.next().is_some()
    {
        return None;
    }
    raw.parse::<u64>().ok()?.checked_mul(1024)
}
#[cfg(target_os = "linux")]
fn available() -> Option<u64> {
    parse_mem(&std::fs::read_to_string("/proc/meminfo").ok()?)
}
#[cfg(target_os = "macos")]
fn available() -> Option<u64> {
    // HOST_VM_INFO64 reports speculative pages within free_count.
    unsafe {
        let mut vm: libc::vm_statistics64 = std::mem::zeroed();
        let mut count = libc::HOST_VM_INFO64_COUNT;
        if libc::host_statistics64(
            libc::mach_host_self(),
            libc::HOST_VM_INFO64,
            (&raw mut vm).cast(),
            &mut count,
        ) != 0
        {
            return None;
        }
        let size = u64::try_from(libc::sysconf(libc::_SC_PAGESIZE)).ok()?;
        (vm.free_count as u64 + vm.inactive_count as u64).checked_mul(size)
    }
}
pub fn memory(floor: f64, ev: &mut crate::supervise::Events) -> Result<()> {
    let mut samples = 0;
    if floor <= 0. {
        return Ok(());
    }
    loop {
        let bytes = available().ok_or_else(|| temp("available memory measurement failed"))?;
        if bytes as f64 >= floor * GB {
            break;
        }
        if samples % 20 == 0 {
            warn(format!(
                "waiting for memory, estimated {:.2} GB available, need {floor} GB",
                bytes as f64 / GB
            ))
        }
        samples += 1;
        ev.sleep(15000)?
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn meminfo() {
        assert_eq!(
            parse_mem("MemFree: 5 kB\nMemAvailable: 100 kB\n"),
            Some(102400)
        );
        for s in [
            "",
            "MemAvailable: -1 kB",
            "MemAvailable: 4 MB",
            "MemAvailable: 18446744073709551615 kB",
        ] {
            assert_eq!(parse_mem(s), None)
        }
    }
}
