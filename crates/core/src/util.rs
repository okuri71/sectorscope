use std::ffi::CString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{SecondsFormat, Utc};

/// Human readable decimal size (disk vendors use decimal units).
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 7] = ["B", "KB", "MB", "GB", "TB", "PB", "EB"];
    if bytes == 0 {
        return "0 B".to_string();
    }
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1000.0 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

/// IEC size (used where powers of two are useful, e.g. chunk sizes).
pub fn human_bytes_iec(bytes: u64) -> String {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    if bytes == 0 {
        return "0 B".to_string();
    }
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.2} {}", UNITS[unit])
    }
}

pub fn human_rate(bytes_per_second: f64) -> String {
    if !bytes_per_second.is_finite() || bytes_per_second <= 0.0 {
        return "--".to_string();
    }
    format!("{}/s", human_bytes(bytes_per_second.round() as u64))
}

/// H:MM:SS, or "unknown" for non-finite values.
pub fn format_duration(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "--:--".to_string();
    }
    let total = seconds.round() as u64;
    let days = total / 86_400;
    let hours = (total % 86_400) / 3_600;
    let minutes = (total % 3_600) / 60;
    let secs = total % 60;
    if days > 0 {
        format!("{days}d {hours:02}:{minutes:02}:{secs:02}")
    } else {
        format!("{hours:02}:{minutes:02}:{secs:02}")
    }
}

/// Parse a byte count used by CLI flags and GUI fields.
///
/// Accepts decimal (`512`), hexadecimal (`0x200`) and binary/decimal suffixes
/// (`4MiB`, `4M`, `1.5GB`, `10k`).  The empty string, negative values and
/// non-finite numbers are rejected.
pub fn parse_size(text: &str) -> Result<u64, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("empty size".to_string());
    }
    let lower = trimmed.to_ascii_lowercase();

    if let Some(hex) = lower.strip_prefix("0x") {
        let hex = hex.trim();
        return u64::from_str_radix(hex, 16).map_err(|_| format!("invalid size `{text}`"));
    }

    const UNITS: [(&str, u64); 15] = [
        ("kib", 1024),
        ("mib", 1024 * 1024),
        ("gib", 1024 * 1024 * 1024),
        ("tib", 1024u64.pow(4)),
        ("pib", 1024u64.pow(5)),
        ("kb", 1_000),
        ("mb", 1_000_000),
        ("gb", 1_000_000_000),
        ("tb", 1_000_000_000_000),
        ("pb", 1_000_000_000_000_000),
        ("k", 1_000),
        ("m", 1_000_000),
        ("g", 1_000_000_000),
        ("t", 1_000_000_000_000),
        ("b", 1),
    ];

    let (number, multiplier) = UNITS
        .iter()
        .find_map(|(suffix, multiplier)| {
            lower
                .strip_suffix(suffix)
                .map(|number| (number.trim(), *multiplier))
        })
        .unwrap_or((lower.as_str(), 1));

    let value: f64 = number
        .parse()
        .map_err(|_| format!("invalid size `{text}`"))?;
    if !value.is_finite() || value < 0.0 {
        return Err(format!("invalid size `{text}`"));
    }
    let product = value * multiplier as f64;
    if product > u64::MAX as f64 {
        return Err(format!("size `{text}` is too large"));
    }
    Ok(product as u64)
}

pub fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

pub fn unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Find an executable without invoking a shell.  Includes sbin directories so
/// the tool still works when a desktop session has a reduced PATH.
pub fn which(command: &str) -> Option<PathBuf> {
    if command.contains('/') {
        let path = PathBuf::from(command);
        return path.is_file().then_some(path);
    }

    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();

    for extra in [
        "/sbin",
        "/usr/sbin",
        "/usr/local/sbin",
        "/bin",
        "/usr/bin",
        "/usr/local/bin",
    ] {
        let path = PathBuf::from(extra);
        if !dirs.contains(&path) {
            dirs.push(path);
        }
    }

    for dir in dirs {
        let candidate = dir.join(command);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub fn which_any(commands: &[&str]) -> Option<PathBuf> {
    commands.iter().find_map(|command| which(command))
}

#[cfg(unix)]
pub fn is_root() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

/// Parse the `True`/`False` printed by the Windows elevation probe.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn parse_windows_elevation(text: &str) -> bool {
    text.trim().eq_ignore_ascii_case("true")
}

/// Windows has no uid 0; "root" means an elevated administrator token. The
/// probe runs once and is cached, because check-plan previews ask repeatedly.
#[cfg(target_os = "windows")]
pub fn is_root() -> bool {
    use std::sync::OnceLock;

    static ELEVATED: OnceLock<bool> = OnceLock::new();
    *ELEVATED.get_or_init(|| {
        let script = "([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)";
        std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .output()
            .map(|output| {
                output.status.success()
                    && parse_windows_elevation(&String::from_utf8_lossy(&output.stdout))
            })
            .unwrap_or(false)
    })
}

#[cfg(not(any(unix, target_os = "windows")))]
pub fn is_root() -> bool {
    false
}

/// Free bytes and the allocation unit at `path`.
#[cfg(unix)]
pub fn fs_space(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    // SAFETY: statvfs writes into a fully owned, zero-initialised struct.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    let free = (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64);
    let block = (stat.f_frsize as u64).max(512);
    Ok((free, block))
}

#[cfg(not(unix))]
pub fn fs_space(_path: &Path) -> io::Result<(u64, u64)> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "free-space query is not implemented on this platform yet",
    ))
}

/// Free bytes available to an unprivileged writer at `path`.
pub fn free_bytes(path: &Path) -> io::Result<u64> {
    fs_space(path).map(|(free, _)| free)
}

/// Single-quote a string for a copy/pasteable shell command preview.
pub fn shell_escape(value: &str) -> String {
    if value
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_./:=+@%".contains(c))
    {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub fn shell_join<I, S>(parts: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    parts
        .into_iter()
        .map(|part| shell_escape(part.as_ref()))
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Debug, Clone)]
pub struct MountEntry {
    pub source: String,
    pub target: PathBuf,
    pub fstype: String,
    pub options: String,
}

impl MountEntry {
    pub fn is_read_write(&self) -> bool {
        self.options.split(',').any(|option| option == "rw")
    }
}

fn unescape_mount(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = String::with_capacity(value.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let octal = &value[i + 1..i + 4];
            if let Ok(byte) = u8::from_str_radix(octal, 8) {
                out.push(byte as char);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

/// Parse /proc/self/mounts on Linux.  Returns an empty list on other platforms.
pub fn mounts() -> Vec<MountEntry> {
    let Ok(text) = std::fs::read_to_string("/proc/self/mounts") else {
        return Vec::new();
    };
    let mut result = Vec::new();
    for line in text.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 4 {
            continue;
        }
        result.push(MountEntry {
            source: unescape_mount(fields[0]),
            target: PathBuf::from(unescape_mount(fields[1])),
            fstype: fields[2].to_string(),
            options: fields[3].to_string(),
        });
    }
    result
}

pub fn mount_for_path<'a>(entries: &'a [MountEntry], path: &Path) -> Option<&'a MountEntry> {
    entries
        .iter()
        .filter(|entry| path.starts_with(&entry.target))
        .max_by_key(|entry| entry.target.components().count())
}

pub fn read_trim(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn read_u64(path: &Path) -> Option<u64> {
    read_trim(path)?.parse().ok()
}

pub fn trim_opt(value: Option<String>) -> Option<String> {
    value.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

pub fn command_output(command: &str, args: &[&str]) -> io::Result<std::process::Output> {
    Command::new(command).args(args).output()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_elevation_output_is_parsed() {
        assert!(parse_windows_elevation("True\r\n"));
        assert!(parse_windows_elevation("true"));
        assert!(!parse_windows_elevation("False"));
        assert!(!parse_windows_elevation(""));
    }

    #[test]
    fn bytes_are_decimal() {
        assert_eq!(human_bytes(999), "999 B");
        assert_eq!(human_bytes(1_000), "1.00 KB");
        assert_eq!(human_bytes(1_000_000_000), "1.00 GB");
    }

    #[test]
    fn iec_bytes() {
        assert_eq!(human_bytes_iec(1024), "1.00 KiB");
        assert_eq!(human_bytes_iec(4 * 1024 * 1024), "4.00 MiB");
    }

    #[test]
    fn shell_escaping() {
        assert_eq!(shell_escape("simple"), "simple");
        assert_eq!(shell_escape("a b"), "'a b'");
        assert_eq!(shell_escape("it's"), "'it'\\''s'");
    }

    #[test]
    fn duration_format() {
        assert_eq!(format_duration(65.0), "00:01:05");
        assert_eq!(format_duration(90_061.0), "1d 01:01:01");
    }

    #[test]
    fn size_parsing() {
        assert_eq!(parse_size("512").unwrap(), 512);
        assert_eq!(parse_size("0x200").unwrap(), 512);
        assert_eq!(parse_size("4MiB").unwrap(), 4 * 1024 * 1024);
        assert_eq!(parse_size("1.5M").unwrap(), 1_500_000);
        assert_eq!(parse_size("10k").unwrap(), 10_000);
        assert!(parse_size("").is_err());
        assert!(parse_size("-1").is_err());
        assert!(parse_size("nope").is_err());
    }
}
