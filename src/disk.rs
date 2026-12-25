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
mod mach {
    // The libc wrappers for mach_host_self and mach_task_self are deprecated.
    // Darwin defines mach_task_self() as the task's borrowed mach_task_self_.
    unsafe extern "C" {
        fn mach_host_self() -> libc::mach_port_t;
        static mach_task_self_: libc::mach_port_t;
        fn mach_port_deallocate(
            task: libc::mach_port_t,
            name: libc::mach_port_t,
        ) -> libc::kern_return_t;
    }

    struct HostRight(libc::mach_port_t);
    impl HostRight {
        fn acquire() -> Option<Self> {
            // Each successful call adds one user reference to the send right.
            let port = unsafe { mach_host_self() };
            if port == 0 { None } else { Some(Self(port)) }
        }
    }
    impl Drop for HostRight {
        fn drop(&mut self) {
            // Drop only our host reference, including on failed statistics calls.
            unsafe {
                mach_port_deallocate(mach_task_self_, self.0);
            }
        }
    }

    pub(super) fn available() -> Option<u64> {
        let host = HostRight::acquire()?;
        let mut vm = std::mem::MaybeUninit::<libc::vm_statistics64>::zeroed();
        let mut count = libc::HOST_VM_INFO64_COUNT;
        // Count is in integer_t words. Only read a successful complete reply.
        let result = unsafe {
            libc::host_statistics64(
                host.0,
                libc::HOST_VM_INFO64,
                vm.as_mut_ptr().cast(),
                &mut count,
            )
        };
        // Older or non-MTE kernels write a shorter prefix of vm_statistics64
        // than newer libc headers declare; require at least free_count and
        // inactive_count, leaving any unwritten tail zeroed.
        let needed_bytes = (std::mem::offset_of!(libc::vm_statistics64, free_count)
            .max(std::mem::offset_of!(libc::vm_statistics64, inactive_count)))
            + size_of::<libc::natural_t>();
        let written_bytes = (count as usize).saturating_mul(size_of::<libc::integer_t>());
        if result != 0 || count > libc::HOST_VM_INFO64_COUNT || written_bytes < needed_bytes {
            return None;
        }
        let vm = unsafe { vm.assume_init() };
        let size = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
        // HOST_VM_INFO64 includes speculative pages in free_count.
        (u64::from(vm.free_count) + u64::from(vm.inactive_count)).checked_mul(size)
    }

    #[test]
    fn repeated_samples_release_host_right() {
        unsafe extern "C" {
            fn mach_port_get_refs(
                task: libc::mach_port_t,
                name: libc::mach_port_t,
                right: u32,
                refs: *mut u32,
            ) -> libc::kern_return_t;
        }
        let host = HostRight::acquire().unwrap();
        let refs = || {
            let mut n = 0;
            // MACH_PORT_RIGHT_SEND is zero. Keep one reference throughout.
            assert_eq!(
                unsafe { mach_port_get_refs(mach_task_self_, host.0, 0, &mut n) },
                0
            );
            n
        };
        let before = refs();
        for _ in 0..32 {
            assert!(available().is_some());
        }
        assert_eq!(refs(), before);
    }
}
#[cfg(target_os = "macos")]
use mach::available;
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
