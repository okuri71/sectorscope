use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::device::TargetInfo;
use crate::util;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SmartAttribute {
    pub id: u64,
    pub name: String,
    pub value: Option<i64>,
    pub worst: Option<i64>,
    pub threshold: Option<i64>,
    pub raw: Option<u64>,
    pub raw_string: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SmartInfo {
    pub available: bool,
    pub tool: Option<String>,
    pub error: Option<String>,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub firmware: Option<String>,
    pub smart_passed: Option<bool>,
    pub power_on_hours: Option<u64>,
    pub power_cycles: Option<u64>,
    pub temperature_c: Option<f64>,
    pub reallocated_sectors: Option<u64>,
    pub pending_sectors: Option<u64>,
    pub uncorrectable_sectors: Option<u64>,
    pub crc_errors: Option<u64>,
    pub spin_retry_count: Option<u64>,
    pub nvme_percentage_used: Option<u64>,
    pub nvme_available_spare: Option<u64>,
    pub nvme_data_units_written: Option<u64>,
    pub total_bytes_written: Option<u64>,
    pub nvme_media_errors: Option<u64>,
    pub rotation_rate: Option<u64>,
    pub attributes: Vec<SmartAttribute>,
    pub notes: Vec<String>,
}

impl SmartInfo {
    fn unavailable(reason: impl Into<String>) -> Self {
        Self {
            available: false,
            error: Some(reason.into()),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthGrade {
    Unknown,
    Good,
    Aging,
    Warning,
    Critical,
}

impl HealthGrade {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "UNKNOWN",
            Self::Good => "GOOD",
            Self::Aging => "AGING",
            Self::Warning => "WARNING",
            Self::Critical => "CRITICAL",
        }
    }

    pub fn explanation(self) -> &'static str {
        match self {
            Self::Unknown => "Not enough telemetry to grade this device",
            Self::Good => "No SMART warnings; monitor periodically",
            Self::Aging => "Wear or usage is elevated; keep backups current",
            Self::Warning => "Attention advised; copy important data now",
            Self::Critical => "Failure indicators present; stop using for critical data",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthAssessment {
    pub grade: HealthGrade,
    pub score: Option<u8>,
    pub summary: String,
    pub reasons: Vec<String>,
    pub usage_age_days: Option<f64>,
    pub calendar_age_note: String,
    pub media_kind: String,
}

fn severity_rank(grade: HealthGrade) -> u8 {
    match grade {
        HealthGrade::Unknown => 0,
        HealthGrade::Good => 1,
        HealthGrade::Aging => 2,
        HealthGrade::Warning => 3,
        HealthGrade::Critical => 4,
    }
}

fn apply(
    grade: &mut HealthGrade,
    score: &mut i32,
    reasons: &mut Vec<String>,
    severity: HealthGrade,
    points: i32,
    reason: String,
) {
    *score = (*score - points).clamp(0, 100);
    if severity_rank(severity) > severity_rank(*grade) {
        *grade = severity;
    }
    reasons.push(reason);
}

/// smartctl wants `/dev/diskN` on macOS; SectorScope reads `/dev/rdiskN`.
/// Other platforms (including Windows `\\.\PhysicalDriveN`) pass through.
pub fn smart_device_path(path: &Path) -> PathBuf {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return path.to_path_buf();
    };
    if let Some(rest) = name.strip_prefix("rdisk") {
        return path
            .parent()
            .unwrap_or_else(|| Path::new("/dev"))
            .join(format!("disk{rest}"));
    }
    path.to_path_buf()
}

/// Read SMART data through smartmontools.  smartctl is intentionally used
/// instead of reimplementing dozens of vendor protocols: it is the de-facto
/// portable back-end on Linux, macOS and Windows.
pub fn read_smart(target: &TargetInfo) -> SmartInfo {
    if target.is_image() {
        return SmartInfo::unavailable("SMART is not available for image files");
    }

    let Some(tool) = util::which("smartctl") else {
        return SmartInfo::unavailable(
            "smartctl not found. Install smartmontools to read health/age telemetry.",
        );
    };

    let disk = smart_device_path(&target.parent_disk_path());
    let mut attempts: Vec<Vec<String>> = vec![vec!["-a".into(), "-j".into()]];
    if target
        .transport
        .as_deref()
        .map(|transport| transport.eq_ignore_ascii_case("usb"))
        .unwrap_or(false)
    {
        attempts.push(vec!["-a".into(), "-j".into(), "-d".into(), "sat".into()]);
    }

    let mut last_error = String::new();
    for extra in attempts {
        let output = Command::new(&tool)
            .args(&extra)
            .arg(&disk)
            .output();
        let output = match output {
            Ok(output) => output,
            Err(error) => {
                last_error = format!("could not run smartctl: {error}");
                continue;
            }
        };

        if let Ok(json) = serde_json::from_slice::<Value>(&output.stdout) {
            let mut info = parse_smart_json(&json);
            info.tool = Some(tool.display().to_string());
            if !output.status.success() {
                info.notes.push(format!(
                    "smartctl exit status {} (bit 3 means the drive is failing)",
                    output.status
                ));
            }
            if info.available {
                return info;
            }
            last_error = info
                .error
                .clone()
                .unwrap_or_else(|| "smartctl returned no usable SMART data".to_string());
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            last_error = if stderr.is_empty() {
                "smartctl returned no JSON (the device may not support SMART)".to_string()
            } else {
                stderr
            };
        }
    }

    SmartInfo::unavailable(last_error)
}

fn parse_smart_json(json: &Value) -> SmartInfo {
    let mut info = SmartInfo {
        tool: None,
        model: first_string(json, &["model_name", "device/model", "scsi_model_name"]),
        serial: first_string(json, &["serial_number", "device/serial_number"]),
        firmware: first_string(json, &["firmware_version", "device/firmware_version"]),
        smart_passed: json
            .pointer("/smart_status/passed")
            .and_then(Value::as_bool),
        power_on_hours: json
            .pointer("/power_on_time/hours")
            .and_then(value_u64),
        power_cycles: json.get("power_cycle_count").and_then(value_u64),
        temperature_c: json
            .pointer("/temperature/current")
            .and_then(value_f64),
        rotation_rate: json.get("rotation_rate").and_then(value_u64),
        ..Default::default()
    };

    if let Some(table) = json
        .pointer("/ata_smart_attributes/table")
        .and_then(Value::as_array)
    {
        for row in table {
            let attribute = SmartAttribute {
                id: row.get("id").and_then(value_u64).unwrap_or(0),
                name: row
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string(),
                value: row.get("value").and_then(value_i64),
                worst: row.get("worst").and_then(value_i64),
                threshold: row.get("thresh").and_then(value_i64),
                raw: row.pointer("/raw/value").and_then(value_u64),
                raw_string: row
                    .pointer("/raw/string")
                    .and_then(Value::as_str)
                    .map(str::to_string),
            };

            match attribute.id {
                5 => info.reallocated_sectors = attribute.raw,
                9 => info.power_on_hours = info.power_on_hours.or(attribute.raw),
                12 => info.power_cycles = info.power_cycles.or(attribute.raw),
                194 => {
                    if info.temperature_c.is_none() {
                        info.temperature_c = attribute.raw.map(|raw| raw as f64);
                    }
                }
                197 => info.pending_sectors = attribute.raw,
                198 => info.uncorrectable_sectors = attribute.raw,
                199 => info.crc_errors = attribute.raw,
                10 => info.spin_retry_count = attribute.raw,
                _ => {}
            }
            info.attributes.push(attribute);
        }
    }

    if let Some(nvme) = json.get("nvme_smart_health_information_log") {
        info.nvme_percentage_used = nvme.get("percentage_used").and_then(value_u64);
        info.nvme_available_spare = nvme.get("available_spare").and_then(value_u64);
        info.nvme_media_errors = nvme.get("media_errors").and_then(value_u64);
        info.nvme_data_units_written = nvme.get("data_units_written").and_then(value_u64);
        info.total_bytes_written = info
            .nvme_data_units_written
            .map(|units| units.saturating_mul(512_000));
        info.power_on_hours = info
            .power_on_hours
            .or_else(|| nvme.get("power_on_hours").and_then(value_u64));
        info.power_cycles = info
            .power_cycles
            .or_else(|| nvme.get("power_cycles").and_then(value_u64));
        if info.temperature_c.is_none() {
            info.temperature_c = nvme.get("temperature").and_then(value_f64);
        }
    }

    if let Some(messages) = json
        .pointer("/smartctl/messages")
        .and_then(Value::as_array)
    {
        let text = messages
            .iter()
            .filter_map(|message| message.get("string").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("; ");
        if !text.is_empty() {
            info.notes.push(text.clone());
            info.error = Some(text);
        }
    }
    if let Some(exit_status) = json.pointer("/smartctl/exit_status").and_then(value_u64) {
        if exit_status != 0 {
            info.notes.push(format!("smartctl exit_status={exit_status}"));
        }
    }

    info.available = info.smart_passed.is_some()
        || info.power_on_hours.is_some()
        || info.power_cycles.is_some()
        || !info.attributes.is_empty()
        || info.nvme_percentage_used.is_some()
        || info.nvme_media_errors.is_some();

    if !info.available {
        if info.error.is_none() {
            info.error = Some("smartctl returned JSON but no recognised SMART fields".to_string());
        }
    } else {
        info.error = None;
    }
    info
}

fn first_string(json: &Value, pointers: &[&str]) -> Option<String> {
    pointers.iter().find_map(|pointer| {
        json.pointer(&format!("/{pointer}"))
            .or_else(|| json.get(*pointer))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    })
}

fn value_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number.as_u64().or_else(|| {
            number
                .as_f64()
                .filter(|value| *value >= 0.0)
                .map(|value| value as u64)
        }),
        Value::String(text) => parse_leading_u64(text),
        _ => None,
    }
}

fn value_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
}

fn value_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
}

fn parse_leading_u64(text: &str) -> Option<u64> {
    let digits: String = text
        .chars()
        .skip_while(|c| c.is_whitespace())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

/// Turn raw telemetry into a conservative, explainable grade.  This is a
/// heuristic, not a manufacturer warranty prediction.
pub fn assess(smart: &SmartInfo, rotational: Option<bool>) -> HealthAssessment {
    if !smart.available {
        return HealthAssessment {
            grade: HealthGrade::Unknown,
            score: None,
            summary: "No SMART telemetry available".to_string(),
            reasons: vec![smart
                .error
                .clone()
                .unwrap_or_else(|| "SMART is unsupported or inaccessible".to_string())],
            usage_age_days: None,
            calendar_age_note: "Calendar age cannot be determined without SMART power-on hours. \
                                Many USB enclosures do not pass SMART through."
                .to_string(),
            media_kind: media_kind(rotational, smart),
        };
    }

    let mut grade = HealthGrade::Good;
    let mut score = 100i32;
    let mut reasons = Vec::new();
    let kind = media_kind(rotational, smart);

    if smart.smart_passed == Some(false) {
        apply(
            &mut grade,
            &mut score,
            &mut reasons,
            HealthGrade::Critical,
            60,
            "SMART overall self-assessment FAILED".to_string(),
        );
    }

    if let Some(value) = smart.pending_sectors.filter(|value| *value > 0) {
        apply(
            &mut grade,
            &mut score,
            &mut reasons,
            HealthGrade::Critical,
            35,
            format!("{value} unstable/pending sector(s)"),
        );
    }
    if let Some(value) = smart.uncorrectable_sectors.filter(|value| *value > 0) {
        apply(
            &mut grade,
            &mut score,
            &mut reasons,
            HealthGrade::Critical,
            35,
            format!("{value} uncorrectable sector(s)"),
        );
    }
    if let Some(value) = smart.nvme_media_errors.filter(|value| *value > 0) {
        apply(
            &mut grade,
            &mut score,
            &mut reasons,
            HealthGrade::Critical,
            35,
            format!("{value} NVMe media error(s)"),
        );
    }
    if let Some(value) = smart.reallocated_sectors.filter(|value| *value > 0) {
        let (severity, points) = if value >= 100 {
            (HealthGrade::Critical, 30)
        } else if value >= 10 {
            (HealthGrade::Warning, 18)
        } else {
            (HealthGrade::Warning, 8)
        };
        apply(
            &mut grade,
            &mut score,
            &mut reasons,
            severity,
            points,
            format!("{value} reallocated sector(s)"),
        );
    }
    if let Some(value) = smart.crc_errors.filter(|value| *value > 0) {
        apply(
            &mut grade,
            &mut score,
            &mut reasons,
            HealthGrade::Warning,
            10,
            format!("{value} interface CRC error(s); check cable/enclosure"),
        );
    }
    if let Some(value) = smart.spin_retry_count.filter(|value| *value > 0) {
        apply(
            &mut grade,
            &mut score,
            &mut reasons,
            HealthGrade::Warning,
            10,
            format!("{value} spin retry event(s)"),
        );
    }

    if let Some(temp) = smart.temperature_c {
        if temp >= 65.0 {
            apply(
                &mut grade,
                &mut score,
                &mut reasons,
                HealthGrade::Critical,
                25,
                format!("temperature {temp:.0} C is critically high"),
            );
        } else if temp >= 55.0 {
            apply(
                &mut grade,
                &mut score,
                &mut reasons,
                HealthGrade::Warning,
                10,
                format!("temperature {temp:.0} C is high"),
            );
        } else if temp >= 50.0 {
            apply(
                &mut grade,
                &mut score,
                &mut reasons,
                HealthGrade::Aging,
                4,
                format!("temperature {temp:.0} C is elevated"),
            );
        }
    }

    if let Some(used) = smart.nvme_percentage_used {
        let (severity, points) = if used >= 100 {
            (HealthGrade::Critical, 50)
        } else if used >= 90 {
            (HealthGrade::Critical, 30)
        } else if used >= 80 {
            (HealthGrade::Warning, 20)
        } else if used >= 70 {
            (HealthGrade::Warning, 12)
        } else if used >= 50 {
            (HealthGrade::Aging, 6)
        } else {
            (HealthGrade::Good, 0)
        };
        if points > 0 {
            apply(
                &mut grade,
                &mut score,
                &mut reasons,
                severity,
                points,
                format!("NVMe endurance used: {used}%"),
            );
        }
    }

    if let Some(hours) = smart.power_on_hours {
        let is_hdd = rotational == Some(true) || smart.rotation_rate.unwrap_or(0) > 0;
        let (severity, points) = if is_hdd {
            if hours >= 60_000 {
                (HealthGrade::Critical, 30)
            } else if hours >= 40_000 {
                (HealthGrade::Warning, 15)
            } else if hours >= 20_000 {
                (HealthGrade::Aging, 5)
            } else {
                (HealthGrade::Good, 0)
            }
        } else if hours >= 80_000 {
            (HealthGrade::Critical, 25)
        } else if hours >= 50_000 {
            (HealthGrade::Warning, 10)
        } else if hours >= 20_000 {
            (HealthGrade::Aging, 4)
        } else {
            (HealthGrade::Good, 0)
        };
        if points > 0 {
            apply(
                &mut grade,
                &mut score,
                &mut reasons,
                severity,
                points,
                format!("{hours} power-on hours ({:.1} years of use)", hours as f64 / 8760.0),
            );
        }
    }

    if reasons.is_empty() {
        reasons.push(
            "SMART reports healthy; no reallocated/pending sectors, normal temperature and wear"
                .to_string(),
        );
    }

    let usage_age_days = smart.power_on_hours.map(|hours| hours as f64 / 24.0);
    let summary = match grade {
        HealthGrade::Good => "Drive telemetry looks healthy".to_string(),
        HealthGrade::Aging => "Drive is aging; keep a current backup".to_string(),
        HealthGrade::Warning => "Drive needs attention; copy important data now".to_string(),
        HealthGrade::Critical => {
            "Failure indicators present; stop using for critical data".to_string()
        }
        HealthGrade::Unknown => "Health could not be graded".to_string(),
    };

    HealthAssessment {
        grade,
        score: Some(score as u8),
        summary,
        reasons,
        usage_age_days,
        calendar_age_note: "SMART exposes usage age (power-on hours), not a manufacture date. \
                            Calendar age is therefore reported as unknown."
            .to_string(),
        media_kind: kind,
    }
}

fn media_kind(rotational: Option<bool>, smart: &SmartInfo) -> String {
    if rotational == Some(true) || smart.rotation_rate.unwrap_or(0) > 0 {
        "HDD".to_string()
    } else if rotational == Some(false) || smart.nvme_percentage_used.is_some() {
        "SSD / NVMe".to_string()
    } else {
        "unknown media".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_attribute_raw_strings() {
        assert_eq!(parse_leading_u64(" 1234 (Min/Max 10/50)"), Some(1234));
        assert_eq!(parse_leading_u64("abc"), None);
    }

    #[test]
    fn failed_smart_is_critical() {
        let smart = SmartInfo {
            available: true,
            smart_passed: Some(false),
            ..Default::default()
        };
        let health = assess(&smart, Some(true));
        assert_eq!(health.grade, HealthGrade::Critical);
    }

    #[test]
    fn raw_disk_path_is_normalised_for_smartctl() {
        assert_eq!(
            smart_device_path(Path::new("/dev/rdisk2")),
            PathBuf::from("/dev/disk2")
        );
        assert_eq!(
            smart_device_path(Path::new("/dev/sda")),
            PathBuf::from("/dev/sda")
        );
        assert_eq!(
            smart_device_path(Path::new(r"\\.\PhysicalDrive0")),
            PathBuf::from(r"\\.\PhysicalDrive0")
        );
    }

    #[test]
    fn pending_sector_is_critical() {
        let smart = SmartInfo {
            available: true,
            smart_passed: Some(true),
            pending_sectors: Some(2),
            ..Default::default()
        };
        let health = assess(&smart, Some(true));
        assert_eq!(health.grade, HealthGrade::Critical);
        assert!(health.reasons.iter().any(|reason| reason.contains("pending")));
    }
}
