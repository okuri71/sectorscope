//! Flash-media identity and health.
//!
//! USB sticks and SD cards rarely expose SMART, and when they do it is often
//! the USB bridge answering rather than the flash controller. This module
//! collects what the kernel does expose (SD/MMC CID identity and manufacture
//! date, USB bridge strings, capacity) and combines it with `smartctl` when the
//! bridge passes telemetry through. Everything here is read-only.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::device::TargetInfo;
use crate::smart::{self, HealthAssessment, HealthGrade, SmartInfo};
use crate::util;
use crate::REPORT_SCHEMA;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SdCardInfo {
    pub cid: String,
    pub csd: Option<String>,
    pub manufacturer_id: u8,
    pub oem_id: String,
    pub product: String,
    pub serial: u32,
    pub manufacture_year: Option<u32>,
    pub manufacture_month: Option<u32>,
    pub manufacture_date: Option<String>,
    pub age_years: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlashHealth {
    pub schema: u32,
    pub tool_version: String,
    pub generated_at: String,
    pub target: TargetInfo,
    pub block_device: String,
    pub transport: String,
    pub is_flash: bool,
    pub capacity_bytes: u64,
    pub sd: Option<SdCardInfo>,
    pub smart: SmartInfo,
    pub health: HealthAssessment,
    pub notes: Vec<String>,
}

/// Inspect one target. Images and rotational disks return a report with
/// `is_flash` unset rather than an error, so callers can render a uniform list.
pub fn inspect(target: &TargetInfo) -> FlashHealth {
    let mut notes = Vec::new();
    let disk = target
        .parent_disk_path()
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| target.name.clone());
    let transport = detect_transport(target);
    let is_flash = !target.is_image()
        && target.rotational != Some(true)
        && matches!(transport.as_str(), "USB" | "SD/MMC" | "NVMe" | "SATA");

    if target.is_image() {
        notes.push("Image files have no live flash telemetry.".to_string());
    }
    if target.rotational == Some(true) {
        notes.push("This is a rotational disk, not flash media.".to_string());
    }

    let device_dir = sysfs_device_dir(&disk);
    let sd = if transport == "SD/MMC" {
        read_sd_card(&device_dir)
    } else {
        None
    };
    let smart_info = if target.is_image() {
        SmartInfo::default()
    } else {
        smart::read_smart(target)
    };
    let mut health = if target.is_image() {
        HealthAssessment {
            grade: HealthGrade::Unknown,
            score: None,
            summary: "No live telemetry for an image file".to_string(),
            reasons: Vec::new(),
            usage_age_days: None,
            calendar_age_note: String::new(),
            media_kind: "image".to_string(),
        }
    } else {
        smart::assess(&smart_info, target.rotational)
    };
    health.media_kind = if let Some(card) = &sd {
        format!("SD card ({})", card.product)
    } else if is_flash {
        "flash media".to_string()
    } else {
        health.media_kind.clone()
    };

    if let Some(card) = &sd {
        if let Some(years) = card.age_years {
            health.calendar_age_note = format!(
                "SD card manufactured {} (about {:.1} years old); flash wear is separate from calendar age.",
                card.manufacture_date.as_deref().unwrap_or("at an unknown date"),
                years
            );
            if !smart_info.available && years >= 10.0 {
                health.grade = health.grade.max(HealthGrade::Aging);
                health.reasons.push(format!(
                    "the SD card is about {:.1} years old and exposes no wear telemetry",
                    years
                ));
                health.summary =
                    "Old flash with no wear telemetry; keep a verified backup".to_string();
            }
        }
    } else if health.calendar_age_note.is_empty() {
        health.calendar_age_note =
            "Flash media normally exposes no power-on hours; calendar age is not in sysfs."
                .to_string();
    }

    if is_flash && !smart_info.available {
        notes.push(
            "SMART is unavailable through this bridge. That is normal for many USB sticks and \
             SD readers and does not by itself mean the media is failing."
                .to_string(),
        );
    }
    if is_flash {
        notes.push(
            "Flash can fail suddenly after apparently healthy reads. Keep a separate, verified \
             backup of anything important."
                .to_string(),
        );
    }
    if let Some(vendor) = target.vendor.as_deref() {
        if !vendor.trim().is_empty() {
            notes.push(format!("Bridge/device vendor: {}", vendor.trim()));
        }
    }

    FlashHealth {
        schema: REPORT_SCHEMA,
        tool_version: crate::VERSION.to_string(),
        generated_at: util::now_rfc3339(),
        target: target.clone(),
        block_device: disk,
        transport,
        is_flash,
        capacity_bytes: target.size_bytes,
        sd,
        smart: smart_info,
        health,
        notes,
    }
}

fn detect_transport(target: &TargetInfo) -> String {
    if let Some(value) = target.transport.as_deref() {
        let value = value.trim();
        if !value.is_empty() {
            let lower = value.to_lowercase();
            return match lower.as_str() {
                "usb" => "USB".to_string(),
                "mmc" | "sd" | "sdio" => "SD/MMC".to_string(),
                "nvme" => "NVMe".to_string(),
                "ata" | "sata" => "SATA".to_string(),
                _ => value.to_string(),
            };
        }
    }
    if let Some(sysfs) = &target.sysfs {
        if let Ok(path) = std::fs::canonicalize(sysfs) {
            let text = path.to_string_lossy();
            if text.contains("/usb") {
                return "USB".to_string();
            }
            if text.contains("/mmc") {
                return "SD/MMC".to_string();
            }
            if text.contains("/nvme") {
                return "NVMe".to_string();
            }
            if text.contains("/ata") {
                return "SATA".to_string();
            }
        }
    }
    if target.removable {
        "Removable".to_string()
    } else {
        "Unknown".to_string()
    }
}

fn sysfs_device_dir(disk: &str) -> PathBuf {
    Path::new("/sys/class/block").join(disk).join("device")
}

fn read_attr(dir: &Path, name: &str) -> Option<String> {
    let text = std::fs::read_to_string(dir.join(name)).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn read_sd_card(device_dir: &Path) -> Option<SdCardInfo> {
    let cid_hex = read_attr(device_dir, "cid")?;
    let mut card = parse_cid(&cid_hex)?;
    card.csd = read_attr(device_dir, "csd");
    if let Some(name) = read_attr(device_dir, "name") {
        if !name.trim().is_empty() && name != "00000" {
            card.product = name.trim().to_string();
        }
    }
    if let Some(serial) = read_attr(device_dir, "serial") {
        if let Ok(value) = serial.trim_start_matches("0x").parse::<u32>() {
            card.serial = value;
        }
    }
    if card.manufacture_year.is_some() {
        card.age_years = card
            .manufacture_year
            .zip(card.manufacture_month)
            .map(|(year, month)| age_years(year, month));
        card.manufacture_date = Some(format!(
            "{:04}-{:02}",
            card.manufacture_year.unwrap_or(0),
            card.manufacture_month.unwrap_or(0)
        ));
    }
    Some(card)
}

/// Parse a 16-byte SD CID. The kernel exposes it as 32 hex characters.
pub fn parse_cid(hex: &str) -> Option<SdCardInfo> {
    let clean: String = hex.chars().filter(|ch| ch.is_ascii_hexdigit()).collect();
    if clean.len() != 32 {
        return None;
    }
    let mut bytes = [0u8; 16];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&clean[index * 2..index * 2 + 2], 16).ok()?;
    }
    let manufacturer_id = bytes[0];
    let oem_id = String::from_utf8_lossy(&bytes[1..3]).trim().to_string();
    let product = String::from_utf8_lossy(&bytes[3..8]).trim().to_string();
    let serial = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    let date = u16::from_be_bytes([bytes[12], bytes[13]]);
    let month = (date >> 8) & 0x0F;
    let year = 2000 + (date & 0xFF) as u32;
    let (manufacture_year, manufacture_month) = if (1..=12).contains(&month) {
        (Some(year), Some(month as u32))
    } else {
        (None, None)
    };
    Some(SdCardInfo {
        cid: clean.to_lowercase(),
        csd: None,
        manufacturer_id,
        oem_id,
        product,
        serial,
        manufacture_year,
        manufacture_month,
        manufacture_date: None,
        age_years: None,
    })
}

fn age_years(year: u32, month: u32) -> f64 {
    let days = days_from_civil(year as i64, month, 1);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64 / 86_400)
        .unwrap_or(0);
    ((now - days).max(0) as f64) / 365.25
}

/// Days since 1970-01-01 for a civil date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month = month as i64;
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5
        + day as i64
        - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sd_cid_identity_and_date() {
        // manufacturer 0x03, OEM "SD", product "SL08G", serial 0x8012a3b3,
        // manufacture date 2020-06.
        let cid = "035344534c3038478012a3b30614aa55";
        let card = parse_cid(cid).expect("valid CID");
        assert_eq!(card.manufacturer_id, 0x03);
        assert_eq!(card.oem_id, "SD");
        assert_eq!(card.product, "SL08G");
        assert_eq!(card.serial, 0x8012_a3b3);
        assert_eq!(card.manufacture_year, Some(2020));
        assert_eq!(card.manufacture_month, Some(6));
        assert!(card.age_years.is_none());
        assert!(parse_cid("not-a-cid").is_none());
    }

    #[test]
    fn image_targets_report_no_flash_telemetry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("card.img");
        std::fs::write(&path, vec![0u8; 4096]).unwrap();
        let target = crate::device::inspect_target(&path).unwrap();
        let health = inspect(&target);
        assert!(!health.is_flash);
        assert!(health.sd.is_none());
        assert!(health.notes.iter().any(|note| note.contains("Image files")));
    }
}
