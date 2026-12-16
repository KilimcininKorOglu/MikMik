#[cfg(windows)]
const FILETIME_UNIX_EPOCH: u64 = 116_444_736_000_000_000;

pub(crate) fn process_start(pid: u32) -> Option<String> {
    // Session start reads its own stamp several times; it never changes.
    static OWN: std::sync::LazyLock<Option<String>> = std::sync::LazyLock::new(|| read_start(std::process::id()));
    if pid == std::process::id() {
        return OWN.clone();
    }
    read_start(pid)
}

fn read_start(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    #[cfg(windows)]
    {
        windows_creation_time(pid).map(|ticks| ticks.to_string())
    }
    #[cfg(not(windows))]
    if i32::try_from(pid).is_err() {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        start_ticks_text(&stat).map(str::to_string)
    }
    // The text `ps -o lstart=` prints under `LC_ALL=C TZ=UTC`, as `C` (2.1.337
    // @326185452) runs it, read through the sysctl `ps` reads. Unlike
    // `proc_pidinfo`, it answers for other users' processes and zombies too.
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid as libc::c_int];
        // Larger than a `kinfo_proc`; the kernel reports the size it wrote,
        // 0 for no such process.
        let mut info = [0i64; 128];
        let mut size = std::mem::size_of_val(&info);
        // SAFETY: `size` is the buffer's length in bytes.
        let read = unsafe { libc::sysctl(mib.as_mut_ptr(), 4, info.as_mut_ptr().cast(), &mut size, std::ptr::null_mut(), 0) };
        if read != 0 || size == 0 {
            return None;
        }
        // A `kinfo_proc` opens with `kp_proc.p_starttime`, a `timeval`.
        let start = chrono::DateTime::from_timestamp(info[0], 0)?;
        Some(start.format("%a %b %e %H:%M:%S %Y").to_string())
    }
}

pub(crate) fn process_start_ms(pid: u32) -> Option<i64> {
    #[cfg(target_os = "linux")]
    {
        let ticks: f64 = process_start(pid)?.parse().ok()?;
        let boot = std::fs::read_to_string("/proc/stat").ok()?;
        let btime: f64 = boot.lines().find_map(|line| line.strip_prefix("btime "))?.trim().parse().ok()?;
        (ticks.is_finite() && btime.is_finite()).then(|| (btime * 1000.0 + ticks / 100.0 * 1000.0) as i64)
    }
    #[cfg(windows)]
    {
        let ticks = windows_creation_time(pid)?.checked_sub(FILETIME_UNIX_EPOCH)?;
        i64::try_from(ticks / 10_000).ok()
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let text = process_start(pid)?;
        chrono::NaiveDateTime::parse_from_str(&text.split_whitespace().collect::<Vec<_>>().join(" "), "%a %b %d %H:%M:%S %Y")
            .ok()
            .map(|start| start.and_utc().timestamp_millis())
    }
}

#[cfg(windows)]
fn windows_creation_time(pid: u32) -> Option<u64> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    // SAFETY: opening a process by id has no preconditions.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let mut times = [FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 }; 4];
    let [created, exited, kernel, user] = &mut times;
    // SAFETY: an open process handle and four valid out pointers.
    let read = unsafe { GetProcessTimes(handle, created, exited, kernel, user) } != 0;
    // SAFETY: the handle opened above, closed once.
    unsafe { CloseHandle(handle) };
    let created = (u64::from(times[0].dwHighDateTime) << 32) | u64::from(times[0].dwLowDateTime);
    (read && created != 0).then_some(created)
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn start_ticks_text(stat: &str) -> Option<&str> {
    let rest = stat.get(stat.rfind(')')? + 2..)?;
    rest.split(' ').nth(19).filter(|word| !word.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_ticks_follow_the_last_parenthesis() {
        let stat = "4242 (a) b (c)) S 1 4242 4242 0 -1 4194560 100 0 0 0 1 2 0 0 20 0 1 0 987654 1000 200 18446744073709551615";
        assert_eq!(start_ticks_text(stat), Some("987654"));
        assert_eq!(start_ticks_text("1 (x) S 0"), None);
    }

    #[test]
    fn this_process_has_a_start() {
        let text = process_start(std::process::id()).expect("own start");
        assert!(!text.is_empty());
        let ms = process_start_ms(std::process::id()).expect("own start ms");
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64;
        assert!(ms <= now + 2_000 && ms > now - 86_400_000 * 30, "{ms} vs {now}");
        assert_eq!(process_start(0), None);
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    #[test]
    fn start_text_is_what_ps_prints_in_utc() {
        let mut child = std::process::Command::new("/bin/sleep").arg("30").spawn().unwrap();
        for pid in [std::process::id(), child.id(), 1] {
            let ps = std::process::Command::new("/bin/ps")
                .args(["-o", "lstart=", "-p", &pid.to_string()])
                .env("LC_ALL", "C")
                .env("TZ", "UTC")
                .output()
                .unwrap();
            assert_eq!(process_start(pid).as_deref(), Some(String::from_utf8_lossy(&ps.stdout).trim()), "pid {pid}");
        }
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(process_start(child.id()), None);
    }
}
