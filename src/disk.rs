use crate::{
    config::{Settings, var},
    error::*,
    fs,
};
use std::{io, path::Path};
pub const GB: f64 = 1_000_000_000.;
pub fn fs_info(p: &Path) -> io::Result<(u128, u128, bool)> {
    let c = fs::cstr(p.as_os_str())?;
    // statvfs fills the entire result on success.
    let (avail, total) = unsafe {
        let mut s = std::mem::zeroed();
        fs::cv(libc::statvfs(c.as_ptr(), &mut s))?;
        (
            s.f_bavail as u128 * s.f_frsize as u128,
            s.f_blocks as u128 * s.f_frsize as u128,
        )
    };
    #[cfg(target_os = "linux")]
    let is_tmpfs = unsafe {
        let mut s: libc::statfs = std::mem::zeroed();
        libc::statfs(c.as_ptr(), &mut s) == 0 && (s.f_type as u64) == (libc::TMPFS_MAGIC as u64)
    };
    #[cfg(not(target_os = "linux"))]
    let is_tmpfs = false;
    Ok((avail, total, is_tmpfs))
}
pub fn free(p: &Path) -> io::Result<u128> {
    Ok(fs_info(p)?.0)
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
    explicit_floor: bool,
    explicit_warn: bool,
}
impl Gate {
    pub fn new(lane: &str) -> Result<Self> {
        let (key, default) = if lane == "fast" {
            ("BUILDQ_FAST_MIN_FREE_GB", 2.)
        } else {
            ("BUILDQ_MIN_FREE_GB", 10.)
        };
        let read = |k, d| {
            var(k).map_or(Ok((d, false)), |v| {
                number(&v.to_string_lossy())
                    .map(|n| (n, true))
                    .map_err(|e| e.context(k))
            })
        };
        let (floor, explicit_floor) = read(key, default)?;
        let (warn, explicit_warn) = read("BUILDQ_WARN_FREE_GB", 40.)?;
        Ok(Self {
            floor,
            warn,
            key,
            explicit_floor,
            explicit_warn,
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
        let Ok((bytes, total, is_tmpfs)) = fs_info(&p) else {
            return Ok(());
        };
        let total_gb = total as f64 / GB;
        let floor = if !self.explicit_floor && is_tmpfs && total_gb > 0. {
            self.floor.min(total_gb * 0.25)
        } else {
            self.floor
        };
        let warn_gb = if !self.explicit_warn && is_tmpfs && total_gb > 0. {
            self.warn.min(total_gb * 0.50)
        } else {
            self.warn
        };
        let msg = format!("{} has {:.1} GB available", p.display(), bytes as f64 / GB);
        if (bytes as f64) < floor * GB {
            return Err(temp(format!(
                "{msg}, below {}={floor:.1} GB. Clean up space or use --fast for small checks.",
                self.key
            )));
        }
        if (bytes as f64) < warn_gb * GB {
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
pub fn available_bytes() -> Option<u64> {
    available()
}
pub fn memory_poll_hook(
    floor: f64,
    poll_ms: u64,
    ev: &mut crate::supervise::Events,
    mut on_wait: impl FnMut(),
) -> Result<()> {
    let mut samples = 0u64;
    if floor <= 0. {
        return Ok(());
    }
    let warn_every = (30_000 / poll_ms.max(1)).max(1);
    loop {
        let bytes = available().ok_or_else(|| temp("available memory measurement failed"))?;
        if bytes as f64 >= floor * GB {
            break;
        }
        if samples == 0 {
            on_wait();
        }
        if samples.is_multiple_of(warn_every) {
            warn(format!(
                "waiting for memory, estimated {:.2} GB available, need {floor} GB",
                bytes as f64 / GB
            ))
        }
        samples += 1;
        ev.sleep(poll_ms)?
    }
    Ok(())
}
pub fn memory(floor: f64, ev: &mut crate::supervise::Events) -> Result<()> {
    memory_poll_hook(floor, 15_000, ev, || {})
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn read_temp_from(
    hwmon_root: &Path,
    thermal_root: &Path,
    sensor: Option<&str>,
) -> Option<(f64, String)> {
    let mut readings: Vec<(f64, String, String, String)> = Vec::new();
    let parse_millic = |s: &str| -> Option<f64> {
        let v = s.trim().parse::<i64>().ok()?;
        let c = v as f64 / 1000.0;
        (-40.0..=150.0).contains(&c).then_some(c)
    };
    if let Ok(rd) = std::fs::read_dir(hwmon_root) {
        for e in rd.flatten() {
            let dir = e.path();
            let chip = std::fs::read_to_string(dir.join("name"))
                .ok()
                .map(|s| s.trim().to_owned())
                .unwrap_or_default();
            let Ok(files) = std::fs::read_dir(&dir) else {
                continue;
            };
            for f in files.flatten() {
                let fname = f.file_name();
                let Some(s) = fname.to_str() else { continue };
                let Some(stem) = s.strip_suffix("_input") else {
                    continue;
                };
                if !stem.starts_with("temp") {
                    continue;
                }
                let Some(c) = std::fs::read_to_string(f.path())
                    .ok()
                    .and_then(|v| parse_millic(&v))
                else {
                    continue;
                };
                let label = std::fs::read_to_string(dir.join(format!("{stem}_label")))
                    .ok()
                    .map(|l| l.trim().to_owned())
                    .filter(|l| !l.is_empty())
                    .unwrap_or_else(|| stem.to_owned());
                let full = if chip.is_empty() {
                    label.clone()
                } else {
                    format!("{chip}/{label}")
                };
                readings.push((c, chip.clone(), label, full));
            }
        }
    }
    if let Ok(rd) = std::fs::read_dir(thermal_root) {
        for e in rd.flatten() {
            let dir = e.path();
            let Some(c) = std::fs::read_to_string(dir.join("temp"))
                .ok()
                .and_then(|v| parse_millic(&v))
            else {
                continue;
            };
            let kind = std::fs::read_to_string(dir.join("type"))
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| e.file_name().to_string_lossy().into_owned());
            readings.push((c, kind.clone(), kind.clone(), kind));
        }
    }
    let pick_max = |iter: Vec<(f64, String)>| -> Option<(f64, String)> {
        iter.into_iter()
            .max_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)))
    };
    if let Some(query) = sensor {
        let q = query.to_ascii_lowercase();
        let exact: Vec<_> = readings
            .iter()
            .filter(|(_, chip, label, full)| {
                label.to_ascii_lowercase() == q
                    || chip.to_ascii_lowercase() == q
                    || full.to_ascii_lowercase() == q
            })
            .map(|(c, _, _, full)| (*c, full.clone()))
            .collect();
        if !exact.is_empty() {
            return pick_max(exact);
        }
        let sub: Vec<_> = readings
            .iter()
            .filter(|(_, _, _, full)| full.to_ascii_lowercase().contains(&q))
            .map(|(c, _, _, full)| (*c, full.clone()))
            .collect();
        return pick_max(sub);
    }
    let cpu: Vec<_> = readings
        .iter()
        .filter(|(_, chip, _, _)| {
            matches!(
                chip.to_ascii_lowercase().as_str(),
                "k10temp" | "coretemp" | "zenpower" | "cpu_thermal" | "x86_pkg_temp" | "acpitz"
            )
        })
        .map(|(c, _, _, full)| (*c, full.clone()))
        .collect();
    if !cpu.is_empty() {
        return pick_max(cpu);
    }
    pick_max(
        readings
            .into_iter()
            .map(|(c, _, _, full)| (c, full))
            .collect(),
    )
}

#[cfg(target_os = "linux")]
pub fn current_temp(sensor: Option<&str>) -> Option<(f64, String)> {
    read_temp_from(
        Path::new("/sys/class/hwmon"),
        Path::new("/sys/class/thermal"),
        sensor,
    )
}
#[cfg(not(target_os = "linux"))]
pub fn current_temp(_sensor: Option<&str>) -> Option<(f64, String)> {
    None
}
#[cfg(target_os = "linux")]
pub fn temperature_hook(
    max_c: f64,
    sensor: Option<&str>,
    ev: &mut crate::supervise::Events,
    mut on_wait: impl FnMut(),
) -> Result<()> {
    let mut samples = 0u64;
    let hwmon = Path::new("/sys/class/hwmon");
    let thermal = Path::new("/sys/class/thermal");
    loop {
        let Some((temp_c, name)) = read_temp_from(hwmon, thermal, sensor) else {
            warn(match sensor {
                Some(q) => format!("thermal sensor {q:?} not found; skipping temperature gate"),
                None => "no readable thermal sensor found; skipping temperature gate".into(),
            });
            return Ok(());
        };
        if temp_c <= max_c {
            break;
        }
        if samples == 0 {
            on_wait();
        }
        if samples.is_multiple_of(15) {
            warn(format!(
                "waiting to cool down: {temp_c:.1} C > {max_c} C ({name})"
            ))
        }
        samples += 1;
        ev.sleep(2_000)?
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn temperature_hook(
    _max_c: f64,
    _sensor: Option<&str>,
    _ev: &mut crate::supervise::Events,
    _on_wait: impl FnMut(),
) -> Result<()> {
    warn("max_temp_c is only supported on Linux; skipping temperature gate");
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
    #[test]
    fn hwmon_and_thermal_sensor_selection() {
        let root = std::env::temp_dir().join(format!("buildq-temp-{}", fs::random().unwrap()));
        let hw = root.join("hwmon");
        let tz = root.join("thermal");
        std::fs::create_dir_all(hw.join("hwmon0")).unwrap();
        std::fs::create_dir_all(hw.join("hwmon1")).unwrap();
        std::fs::create_dir_all(tz.join("thermal_zone0")).unwrap();
        std::fs::write(hw.join("hwmon0/name"), "k10temp\n").unwrap();
        std::fs::write(hw.join("hwmon0/temp1_label"), "Tctl\n").unwrap();
        std::fs::write(hw.join("hwmon0/temp1_input"), "70500\n").unwrap();
        std::fs::write(hw.join("hwmon0/temp2_input"), "250000\n").unwrap();
        std::fs::write(hw.join("hwmon1/name"), "amdgpu\n").unwrap();
        std::fs::write(hw.join("hwmon1/temp1_label"), "edge\n").unwrap();
        std::fs::write(hw.join("hwmon1/temp1_input"), "48000\n").unwrap();
        std::fs::write(tz.join("thermal_zone0/type"), "acpitz\n").unwrap();
        std::fs::write(tz.join("thermal_zone0/temp"), "53000\n").unwrap();

        let (c, label) = read_temp_from(&hw, &tz, None).unwrap();
        assert!((c - 70.5).abs() < 1e-6 && label == "k10temp/Tctl");
        let (c, label) = read_temp_from(&hw, &tz, Some("Tctl")).unwrap();
        assert!((c - 70.5).abs() < 1e-6 && label == "k10temp/Tctl");
        let (c, label) = read_temp_from(&hw, &tz, Some("amdgpu/edge")).unwrap();
        assert!((c - 48.0).abs() < 1e-6 && label == "amdgpu/edge");
        let (c, label) = read_temp_from(&hw, &tz, Some("acpitz")).unwrap();
        assert!((c - 53.0).abs() < 1e-6 && label == "acpitz");
        assert!(read_temp_from(&hw, &tz, Some("nonexistent")).is_none());

        let _ = std::fs::remove_dir_all(&root);
    }
}
