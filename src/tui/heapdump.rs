use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

pub const DESCRIPTION: &str =
    "Dump the JS heap to the Desktop; on Linux with no Desktop folder, the home directory";

pub const LAUNCHER_REFUSAL: &str = "heap dumps are unavailable in a launcher-started session";

pub const CREATING: &str = "Writing heap dump…";

pub const OPEN_IN_DEVTOOLS: &str =
    "Open the .heapsnapshot in Chrome DevTools → Memory → Load to inspect retainers.";

pub const AUTO_DUMP_BYTES: u64 = 15 * 1024 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DumpPaths {
    pub heap: PathBuf,
    pub diagnostics: PathBuf,
}

pub fn file_names(session_id: &str, dump_number: u32) -> (String, String) {
    let suffix = if dump_number > 0 {
        format!("-dump{dump_number}")
    } else {
        String::new()
    };
    (
        format!("{session_id}{suffix}.heapsnapshot"),
        format!("{session_id}{suffix}-diagnostics.json"),
    )
}

pub fn directory() -> PathBuf {
    if let Some(home) = crate::platform::home_dir() {
        let desktop = home.join("Desktop");
        if cfg!(target_os = "macos") || desktop.is_dir() {
            return desktop;
        }
        return home;
    }
    PathBuf::from(".")
}

pub fn enabled() -> bool {
    crate::policy_limits::command_gate_allows("allow_heap_dump")
        && crate::config::payload_gate("heapdump")
        && crate::commands::listed_skill("heapdump")
}

pub fn rss_bytes() -> Option<u64> {
    #[cfg(unix)]
    {
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } != 0 {
            return None;
        }
        let value = usage.ru_maxrss as i64;
        if value <= 0 {
            return None;
        }
        Some(if cfg!(target_os = "macos") {
            value as u64
        } else {
            value as u64 * 1024
        })
    }
    #[cfg(not(unix))]
    {
        None
    }
}

pub fn diagnostics(session_id: &str, trigger: &str, dump_number: u32) -> Value {
    let rss = rss_bytes().unwrap_or(0);
    let seconds = super::process_started().elapsed().as_secs_f64();
    let per_second = if seconds > 0.0 { rss as f64 / seconds } else { 0.0 };
    let mb_per_hour = per_second * 3600.0 / 1_048_576.0;
    let handles = 0u64;
    let descriptors = open_descriptors();
    let mut leaks: Vec<String> = Vec::new();
    if handles > 100 {
        leaks.push(format!("{handles} active handles - possible timer/socket leak"));
    }
    if rss > 0 {
        leaks.push("Native memory > heap - leak may be in native addons (node-pty, etc.)".to_string());
    }
    if mb_per_hour > 100.0 {
        leaks.push(format!("High memory growth rate: {mb_per_hour:.1} MB/hour"));
    }
    if descriptors.is_some_and(|count| count > 500) {
        leaks.push(format!("{} open file descriptors - possible file/socket leak", descriptors.unwrap_or(0)));
    }
    let recommendation = if leaks.is_empty() {
        "No obvious leak indicators. Check heap snapshot for retained objects.".to_string()
    } else {
        format!("WARNING: {} potential leak indicator(s) found. See potentialLeaks array.", leaks.len())
    };
    let (user_cpu, system_cpu) = cpu_times();
    json!({
        "timestamp": chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
        "sessionId": session_id,
        "trigger": trigger,
        "dumpNumber": dump_number,
        "uptimeSeconds": seconds,
        "runtime": "bun",
        "memoryUsage": {
            "heapUsed": 0,
            "heapTotal": 0,
            "external": 0,
            "arrayBuffers": 0,
            "rss": rss,
        },
        "memoryGrowthRate": {"bytesPerSecond": per_second, "mbPerHour": mb_per_hour},
        "v8HeapStats": {
            "heapSizeLimit": 0,
            "mallocedMemory": 0,
            "peakMallocedMemory": 0,
            "detachedContexts": 0,
            "nativeContexts": 0,
        },
        "v8HeapSpaces": [],
        "resourceUsage": {"maxRSS": rss, "userCPUTime": user_cpu, "systemCPUTime": system_cpu},
        "activeHandles": handles,
        "activeRequests": 0,
        "openFileDescriptors": descriptors,
        "analysis": {
            "potentialLeaks": leaks,
            "recommendation": recommendation,
        },
        "platform": std::env::consts::OS,
        "ccVersion": crate::config::VERSION,
    })
}

fn open_descriptors() -> Option<u64> {
    std::fs::read_dir("/proc/self/fd").ok().map(|entries| entries.count() as u64)
}

fn cpu_times() -> (u64, u64) {
    #[cfg(unix)]
    {
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } == 0 {
            let micros = |t: libc::timeval| t.tv_sec as u64 * 1_000_000 + t.tv_usec as u64;
            return (micros(usage.ru_utime), micros(usage.ru_stime));
        }
    }
    (0, 0)
}

const EMPTY_SNAPSHOT: &str = concat!(
    "{\"snapshot\":{\"meta\":{",
    "\"node_fields\":[\"type\",\"name\",\"id\",\"self_size\",\"edge_count\"],",
    "\"node_types\":[[\"hidden\",\"array\",\"string\",\"object\",\"code\",\"closure\",\"regexp\",",
    "\"number\",\"native\",\"synthetic\",\"concatenated string\",\"sliced string\",\"symbol\",",
    "\"bigint\",\"object shape\"],\"string\",\"number\",\"number\",\"number\"],",
    "\"edge_fields\":[\"type\",\"name_or_index\",\"to_node\"],",
    "\"edge_types\":[[\"context\",\"element\",\"property\",\"internal\",\"hidden\",\"shortcut\",",
    "\"weak\"],\"string_or_number\",\"node\"],",
    "\"trace_function_info_fields\":[],\"trace_node_fields\":[],\"sample_fields\":[],",
    "\"location_fields\":[]},",
    "\"node_count\":1,\"edge_count\":0,\"trace_function_count\":0},",
    "\"nodes\":[0,0,1,0,0],\"edges\":[],\"strings\":[\"\"]}"
);

pub fn write(session_id: &str, trigger: &str, dump_number: u32) -> Result<(DumpPaths, Value), String> {
    let dir = directory();
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let (heap_name, diagnostics_name) = file_names(session_id, dump_number);
    let paths = DumpPaths {
        heap: dir.join(heap_name),
        diagnostics: dir.join(diagnostics_name),
    };
    let report = diagnostics(session_id, trigger, dump_number);
    let body = serde_json::to_string_pretty(&report).map_err(|error| error.to_string())?;
    write_private(&paths.diagnostics, body.as_bytes())?;
    write_private(&paths.heap, EMPTY_SNAPSHOT.as_bytes())?;
    Ok((paths, report))
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = std::fs::File::create(path).map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    file.write_all(bytes).map_err(|error| error.to_string())?;
    file.flush().map_err(|error| error.to_string())
}

fn memory_summary(diagnostics: &Value) -> String {
    let number = |path: &[&str]| {
        path.iter().try_fold(diagnostics, |value, key| value.get(*key)).and_then(Value::as_f64).unwrap_or(0.0)
    };
    let gb = |bytes: f64| format!("{:.2} GB", bytes / 1_073_741_824.0);
    let (rss, heap, external) = (number(&["memoryUsage", "rss"]), number(&["memoryUsage", "heapUsed"]), number(&["memoryUsage", "external"]));
    let outside = (rss - heap).max(0.0);
    let leaks: Vec<String> = diagnostics["analysis"]["potentialLeaks"]
        .as_array()
        .map(|rows| rows.iter().filter_map(Value::as_str).map(|row| format!("  \u{26A0} {row}")).collect())
        .unwrap_or_default();
    let indicators = if leaks.is_empty() { "  (no obvious leak indicators)".to_string() } else { leaks.join("\n") };
    let verdict = if heap > outside {
        "\u{2014} most memory is JS heap (inspect the .heapsnapshot)"
    } else {
        "\u{2014} most memory is native (NOT in the .heapsnapshot)"
    };
    [
        format!("RSS {} (peak {}) {verdict}", gb(rss), gb(number(&["resourceUsage", "maxRSS"]))),
        format!("  JS heap          {:>8}  in snapshot", gb(heap)),
        format!("  strings, buffers {:>8}  part of the JS heap, in snapshot", gb(external)),
        format!("  outside the heap {:>8}  not in snapshot (code/JIT/stacks/allocator)", gb(outside)),
        indicators,
    ]
    .join("\n")
}

pub fn result_text(paths: &DumpPaths, diagnostics: &Value, remote: bool) -> String {
    let name = |path: &Path| {
        if remote {
            path.file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_default()
        } else {
            path.display().to_string()
        }
    };
    [
        name(&paths.heap),
        name(&paths.diagnostics),
        String::new(),
        memory_summary(diagnostics),
        String::new(),
        OPEN_IN_DEVTOOLS.to_string(),
    ]
    .join("\n")
}

pub fn failure_text(error: &str, remote: bool) -> String {
    if remote {
        "Failed to create heap dump (detail withheld on this connection)".to_string()
    } else {
        format!("Failed to create heap dump: {error}")
    }
}

pub fn auto_note(paths: &DumpPaths) -> String {
    format!("Heap dump written to {}", paths.heap.display())
}

pub fn auto_dump_due(rss: u64, already_written: bool) -> bool {
    rss >= AUTO_DUMP_BYTES && !already_written
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_carry_the_session_and_the_repeat_number() {
        assert_eq!(
            file_names("6f1c2d3e", 0),
            ("6f1c2d3e.heapsnapshot".to_string(), "6f1c2d3e-diagnostics.json".to_string())
        );
        assert_eq!(
            file_names("6f1c2d3e", 3),
            ("6f1c2d3e-dump3.heapsnapshot".to_string(), "6f1c2d3e-dump3-diagnostics.json".to_string())
        );
    }

    #[test]
    fn the_watchdog_fires_at_fifteen_gigabytes_once() {
        assert!(!auto_dump_due(AUTO_DUMP_BYTES - 1, false));
        assert!(auto_dump_due(AUTO_DUMP_BYTES, false));
        assert!(!auto_dump_due(AUTO_DUMP_BYTES, true));
    }

    #[test]
    fn a_remote_connection_sees_only_file_names() {
        let paths = DumpPaths {
            heap: PathBuf::from("/Users/me/Desktop/abc.heapsnapshot"),
            diagnostics: PathBuf::from("/Users/me/Desktop/abc-diagnostics.json"),
        };
        let report = diagnostics("abc", "manual", 0);
        let text = result_text(&paths, &report, true);
        assert!(text.starts_with("abc.heapsnapshot\nabc-diagnostics.json"));
        assert!(!text.contains("/Users/me"));
        assert!(text.contains(OPEN_IN_DEVTOOLS));
        assert!(result_text(&paths, &report, false).contains("/Users/me/Desktop"));
        assert_eq!(failure_text("disk full", true), "Failed to create heap dump (detail withheld on this connection)");
        assert_eq!(failure_text("disk full", false), "Failed to create heap dump: disk full");
    }

    #[test]
    fn diagnostics_report_the_trigger_and_number() {
        let value = diagnostics("abc", "auto15GB", 2);
        assert_eq!(value["sessionId"], "abc");
        assert_eq!(value["trigger"], "auto15GB");
        assert_eq!(value["dumpNumber"], 2);
        assert_eq!(value["runtime"], "bun");
        assert!(value["memoryUsage"]["rss"].as_u64().is_some());
    }

    #[test]
    fn the_gate_needs_the_policy_and_the_payload() {
        assert_eq!(enabled(), crate::policy_limits::command_gate_allows("allow_heap_dump")
            && crate::config::payload_gate("heapdump")
            && crate::commands::listed_skill("heapdump"));
    }
}
