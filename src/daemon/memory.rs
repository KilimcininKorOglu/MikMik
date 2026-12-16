const CRITICAL: i32 = 4;

pub const LOW_MEMORY_HINT: &str = " \u{2014} possibly low memory \u{2014} free some up and retry";

fn threshold_bytes() -> f64 {
    let mb = crate::config::growthbook_feature("tengu_bg_low_mem_mb")
        .and_then(|value| value.as_f64())
        .unwrap_or(1024.0);
    mb * 1024.0 * 1024.0
}

pub fn status() -> (bool, Option<i32>) {
    let threshold = threshold_bytes();
    if threshold.is_nan() || threshold <= 0.0 {
        return (false, None);
    }
    if cfg!(target_os = "macos") {
        let level = pressure_level();
        return (level.is_some_and(|level| level >= CRITICAL), level);
    }
    (free_bytes().is_some_and(|free| (free as f64) < threshold), None)
}

pub fn low_memory() -> bool {
    status().0
}

pub fn free_mb() -> u64 {
    free_bytes().map_or(0, |free| (free as f64 / 1_048_576.0).round() as u64)
}

#[cfg(target_os = "macos")]
fn pressure_level() -> Option<i32> {
    let name = c"kern.memorystatus_vm_pressure_level";
    let mut level: libc::c_int = 0;
    let mut size = std::mem::size_of::<libc::c_int>();
    // SAFETY: the name is NUL-terminated and `level`/`size` describe a valid,
    // correctly sized output buffer; no input value is passed.
    let status = unsafe {
        libc::sysctlbyname(name.as_ptr(), (&mut level as *mut libc::c_int).cast(), &mut size, std::ptr::null_mut(), 0)
    };
    if status != 0 {
        crate::skills::debug_log_at(
            "WARN",
            &format!("bg low-mem: memoryPressureLevel failed: {}", std::io::Error::last_os_error()),
        );
        return None;
    }
    Some(level)
}

#[cfg(not(target_os = "macos"))]
fn pressure_level() -> Option<i32> {
    None
}

fn free_bytes() -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = meminfo.lines().find(|line| line.starts_with("MemAvailable:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib * 1024)
}
