//! Flash-media identity and health.
//!
//! USB sticks and SD cards rarely expose SMART, and when they do it is often
//! the USB bridge answering rather than the flash controller. This module
//! collects what the kernel does expose (SD/MMC CID identity and manufacture
//! date, SD CSD/SSR speed data, eMMC lifetime estimates, USB bridge strings,
//! capacity) and combines it with `smartctl` when the bridge passes telemetry
//! through. Everything here is read-only.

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
    /// CSD structure version: 0 = 1.0, 1 = 2.0 (SDHC/SDXC), 2 = 3.0 (SDUC).
    #[serde(default)]
    pub csd_structure: Option<u8>,
    /// Capacity decoded from C_SIZE in the CSD.
    #[serde(default)]
    pub capacity_bytes: Option<u64>,
    #[serde(default)]
    pub read_block_bytes: Option<u32>,
    #[serde(default)]
    pub write_protected: Option<bool>,
    /// SD Status register (speed class, UHS grade, allocation unit).
    #[serde(default)]
    pub status: Option<SdStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SdStatus {
    pub speed_class: Option<String>,
    pub uhs_speed_grade: Option<String>,
    pub video_speed_class: Option<String>,
    pub allocation_unit_bytes: Option<u64>,
    pub discard_supported: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SdCsd {
    pub structure: u8,
    pub capacity_bytes: Option<u64>,
    pub read_block_bytes: Option<u32>,
    pub write_block_bytes: Option<u32>,
    pub permanent_write_protect: bool,
    pub temporary_write_protect: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MmcInfo {
    pub name: Option<String>,
    pub manufacturer_id: Option<u32>,
    pub oem_id: Option<u32>,
    pub serial: Option<u32>,
    pub manufacture_date: Option<String>,
    pub manufacture_year: Option<u32>,
    pub manufacture_month: Option<u32>,
    pub age_years: Option<f64>,
    pub firmware: Option<String>,
    pub hardware: Option<String>,
    /// EXT_CSD DEVICE_LIFE_TIME_EST_TYP_A (SLC area), 0x01-0x0B.
    pub life_time_a: Option<u8>,
    /// EXT_CSD DEVICE_LIFE_TIME_EST_TYP_B (MLC/TLC area), 0x01-0x0B.
    pub life_time_b: Option<u8>,
    /// Midpoint of the reported lifetime band, 5..100 percent.
    pub life_used_percent: Option<u8>,
    /// EXT_CSD PRE_EOL_INFO: 1 normal, 2 warning, 3 urgent.
    pub pre_eol_info: Option<u8>,
    pub pre_eol: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UsbBridge {
    pub vid: String,
    pub pid: String,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub serial: Option<String>,
    pub speed_mbps: Option<u64>,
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
    #[serde(default)]
    pub mmc: Option<MmcInfo>,
    #[serde(default)]
    pub usb: Option<UsbBridge>,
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
    let mut transport = detect_transport(target);
    let is_flash = !target.is_image()
        && target.rotational != Some(true)
        && matches!(
            transport.as_str(),
            "USB" | "SD/MMC" | "eMMC" | "NVMe" | "SATA"
        );

    if target.is_image() {
        notes.push("Image files have no live flash telemetry.".to_string());
    }
    if target.rotational == Some(true) {
        notes.push("This is a rotational disk, not flash media.".to_string());
    }

    let device_dir = sysfs_device_dir(&disk);
    let resolved_dir = std::fs::canonicalize(&device_dir).unwrap_or_else(|_| device_dir.clone());
    let (sd, mmc) = if transport == "SD/MMC" {
        read_mmc_device(&resolved_dir)
    } else {
        (None, None)
    };
    if mmc.is_some() {
        transport = "eMMC".to_string();
    }
    let usb = if target.is_image() {
        None
    } else {
        read_usb_bridge(&resolved_dir)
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
    } else if let Some(emmc) = &mmc {
        emmc.name
            .as_deref()
            .map(|name| format!("eMMC ({name})"))
            .unwrap_or_else(|| "eMMC".to_string())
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
    } else if let Some(emmc) = &mmc {
        if let Some(years) = emmc.age_years {
            health.calendar_age_note = format!(
                "eMMC manufactured {} (about {:.1} years old); lifetime estimates come from the device, not calendar age.",
                emmc.manufacture_date.as_deref().unwrap_or("at an unknown date"),
                years
            );
        }
        apply_mmc_wear(&mut health, emmc);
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
    if let Some(bridge) = &usb {
        let label = bridge
            .product
            .as_deref()
            .or(bridge.manufacturer.as_deref())
            .unwrap_or("unknown device");
        notes.push(format!(
            "USB bridge {}:{} ({label}); bridge firmware, not the flash controller, usually owns SMART.",
            bridge.vid, bridge.pid
        ));
    } else if let Some(vendor) = target.vendor.as_deref() {
        if !vendor.trim().is_empty() {
            notes.push(format!("Bridge/device vendor: {}", vendor.trim()));
        }
    }
    if let Some(emmc) = &mmc {
        if emmc.life_used_percent.is_none() && emmc.pre_eol_info.is_none() {
            notes.push(
                "This eMMC exposes no life_time/pre_eol_info; the kernel provides them on \
                 eMMC 5.0 and later."
                    .to_string(),
            );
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
        mmc,
        usb,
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
                "emmc" => "eMMC".to_string(),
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

fn parse_hex_u8(text: &str) -> Option<u8> {
    let trimmed = text.trim();
    let digits = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    u8::from_str_radix(digits, 16).ok()
}

fn parse_hex_u32(text: &str) -> Option<u32> {
    let trimmed = text.trim();
    let digits = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    u32::from_str_radix(digits, 16).ok()
}

fn parse_hex_bytes16(hex: &str) -> Option<[u8; 16]> {
    let clean: String = hex.chars().filter(|ch| ch.is_ascii_hexdigit()).collect();
    if clean.len() != 32 {
        return None;
    }
    let mut bytes = [0u8; 16];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&clean[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

/// Read a big-endian bit field from a 16-byte card register (CID/CSD). Bit 127
/// is the most significant bit of byte 0, matching the on-wire order.
fn register_bits(bytes: &[u8; 16], high: usize, low: usize) -> u64 {
    let mut value = 0u64;
    for bit in (low..=high).rev() {
        let byte = 15 - bit / 8;
        value = (value << 1) | ((bytes[byte] >> (bit % 8)) & 1) as u64;
    }
    value
}

fn read_mmc_device(device_dir: &Path) -> (Option<SdCardInfo>, Option<MmcInfo>) {
    let kind = read_attr(device_dir, "type").unwrap_or_default();
    let looks_like_emmc = kind.eq_ignore_ascii_case("MMC")
        || (read_attr(device_dir, "life_time").is_some()
            && !kind.eq_ignore_ascii_case("SD"));
    if looks_like_emmc {
        (None, read_emmc(device_dir))
    } else {
        (read_sd_card(device_dir), None)
    }
}

fn read_sd_card(device_dir: &Path) -> Option<SdCardInfo> {
    let cid_hex = read_attr(device_dir, "cid")?;
    let mut card = parse_cid(&cid_hex)?;
    card.csd = read_attr(device_dir, "csd");
    if let Some(csd) = card.csd.as_deref().and_then(parse_csd) {
        card.csd_structure = Some(csd.structure);
        card.capacity_bytes = csd.capacity_bytes;
        card.read_block_bytes = csd.read_block_bytes;
        card.write_protected =
            Some(csd.permanent_write_protect || csd.temporary_write_protect);
    }
    if let Some(status) = read_attr(device_dir, "ssr").and_then(|hex| parse_ssr(&hex)) {
        card.status = Some(status);
    }
    if let Some(name) = read_attr(device_dir, "name") {
        if !name.trim().is_empty() && name != "00000" {
            card.product = name.trim().to_string();
        }
    }
    if let Some(serial) = read_attr(device_dir, "serial") {
        if let Some(value) = parse_hex_u32(&serial) {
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

fn read_emmc(device_dir: &Path) -> Option<MmcInfo> {
    let name = read_attr(device_dir, "name");
    let life = read_attr(device_dir, "life_time");
    let eol = read_attr(device_dir, "pre_eol_info");
    let date = read_attr(device_dir, "date");
    if name.is_none() && life.is_none() && eol.is_none() && date.is_none() {
        return None;
    }

    let (life_time_a, life_time_b) = life
        .as_deref()
        .map(parse_life_time)
        .unwrap_or((None, None));
    let life_used_percent = life_time_a
        .and_then(life_percent)
        .max(life_time_b.and_then(life_percent));
    let pre_eol_info = eol.as_deref().and_then(parse_hex_u8);
    let (manufacture_year, manufacture_month) = date
        .as_deref()
        .map(parse_mmc_date)
        .unwrap_or((None, None));

    let mut info = MmcInfo {
        name,
        manufacturer_id: read_attr(device_dir, "manfid").as_deref().and_then(parse_hex_u32),
        oem_id: read_attr(device_dir, "oemid").as_deref().and_then(parse_hex_u32),
        serial: read_attr(device_dir, "serial").as_deref().and_then(parse_hex_u32),
        firmware: read_attr(device_dir, "fwrev").or_else(|| read_attr(device_dir, "prv")),
        hardware: read_attr(device_dir, "hwrev"),
        life_time_a,
        life_time_b,
        life_used_percent,
        pre_eol_info,
        pre_eol: pre_eol_info.and_then(pre_eol_label),
        ..Default::default()
    };
    if let (Some(year), Some(month)) = (manufacture_year, manufacture_month) {
        info.manufacture_date = Some(format!("{year:04}-{month:02}"));
        info.age_years = Some(age_years(year, month));
    }
    Some(info)
}

/// Walk from a sysfs block-device path up to the USB device directory that
/// owns `idVendor`/`idProduct`. This identifies the bridge rather than the
/// flash controller, which is what the kernel actually exposes.
fn read_usb_bridge(start: &Path) -> Option<UsbBridge> {
    let mut current = Some(start.to_path_buf());
    for _ in 0..12 {
        let dir = current?;
        let vid = read_attr(&dir, "idVendor");
        let pid = read_attr(&dir, "idProduct");
        if let (Some(vid), Some(pid)) = (vid, pid) {
            return Some(UsbBridge {
                vid,
                pid,
                manufacturer: read_attr(&dir, "manufacturer"),
                product: read_attr(&dir, "product"),
                serial: read_attr(&dir, "serial"),
                speed_mbps: read_attr(&dir, "speed").and_then(|value| value.parse().ok()),
            });
        }
        current = dir.parent().map(Path::to_path_buf);
    }
    None
}

/// Parse a 16-byte SD CID. The kernel exposes it as 32 hex characters.
pub fn parse_cid(hex: &str) -> Option<SdCardInfo> {
    let bytes = parse_hex_bytes16(hex)?;
    let clean: String = hex
        .chars()
        .filter(|ch| ch.is_ascii_hexdigit())
        .collect::<String>()
        .to_lowercase();
    let manufacturer_id = bytes[0];
    let oem_id = String::from_utf8_lossy(&bytes[1..3]).trim().to_string();
    let product = String::from_utf8_lossy(&bytes[3..8]).trim().to_string();
    // PSN is bits 55:24 and MDT bits 19:8: year in 19:12, month in 11:8.
    let serial = u32::from_be_bytes([bytes[9], bytes[10], bytes[11], bytes[12]]);
    let month = bytes[14] & 0x0F;
    let year = 2000 + ((((bytes[13] & 0x0F) as u32) << 4) | (bytes[14] >> 4) as u32);
    let (manufacture_year, manufacture_month) = if (1..=12).contains(&month) {
        (Some(year), Some(month as u32))
    } else {
        (None, None)
    };
    Some(SdCardInfo {
        cid: clean,
        csd: None,
        manufacturer_id,
        oem_id,
        product,
        serial,
        manufacture_year,
        manufacture_month,
        manufacture_date: None,
        age_years: None,
        csd_structure: None,
        capacity_bytes: None,
        read_block_bytes: None,
        write_protected: None,
        status: None,
    })
}

/// Parse a 16-byte SD CSD. Structure 2.0/3.0 carry a 22/28-bit C_SIZE in
/// 512 KiB units; structure 1.0 uses the older block-count formula.
pub fn parse_csd(hex: &str) -> Option<SdCsd> {
    let bytes = parse_hex_bytes16(hex)?;
    let structure = register_bits(&bytes, 127, 126) as u8;
    let read_bl_len = register_bits(&bytes, 83, 80) as u32;
    let write_bl_len = register_bits(&bytes, 25, 22) as u32;
    let capacity_bytes = match structure {
        0 => {
            let c_size = register_bits(&bytes, 73, 62);
            let c_size_mult = register_bits(&bytes, 49, 47);
            let block = 1u64 << read_bl_len.min(20);
            Some(
                (c_size + 1)
                    .saturating_mul(1u64 << (c_size_mult + 2))
                    .saturating_mul(block),
            )
        }
        1 => {
            let c_size = register_bits(&bytes, 69, 48);
            Some((c_size + 1) * 512 * 1024)
        }
        2 => {
            let c_size = register_bits(&bytes, 75, 48);
            Some((c_size + 1) * 512 * 1024)
        }
        _ => None,
    };
    Some(SdCsd {
        structure,
        capacity_bytes,
        read_block_bytes: (1..32).contains(&read_bl_len).then(|| 1 << read_bl_len),
        write_block_bytes: (1..32).contains(&write_bl_len).then(|| 1 << write_bl_len),
        permanent_write_protect: register_bits(&bytes, 13, 13) == 1,
        temporary_write_protect: register_bits(&bytes, 12, 12) == 1,
    })
}

/// Parse the 512-bit SD Status register exposed as 128 hex characters.
pub fn parse_ssr(hex: &str) -> Option<SdStatus> {
    let clean: String = hex.chars().filter(|ch| ch.is_ascii_hexdigit()).collect();
    if clean.len() != 128 {
        return None;
    }
    let byte = |index: usize| -> Option<u8> {
        u8::from_str_radix(&clean[index * 2..index * 2 + 2], 16).ok()
    };
    let speed_class = speed_class_label(byte(8)?);
    let uhs_speed_grade = uhs_speed_label(byte(14)? >> 4);
    let video_speed_class = video_speed_label(byte(15)?);
    let au_code = byte(10)? >> 4;
    let allocation_unit_bytes = (au_code > 0).then(|| 16 * 1024u64 << au_code);
    let discard_supported = Some(byte(24)? & 0x02 != 0);
    Some(SdStatus {
        speed_class,
        uhs_speed_grade,
        video_speed_class,
        allocation_unit_bytes,
        discard_supported,
    })
}

fn speed_class_label(value: u8) -> Option<String> {
    match value {
        0 => None,
        1 => Some("Class 2".to_string()),
        2 => Some("Class 4".to_string()),
        3 => Some("Class 6".to_string()),
        4 => Some("Class 10".to_string()),
        other => Some(format!("class code 0x{other:02x}")),
    }
}

fn uhs_speed_label(value: u8) -> Option<String> {
    match value {
        0 => None,
        1 => Some("U1 (10 MB/s)".to_string()),
        2 => Some("U3 (30 MB/s)".to_string()),
        other => Some(format!("UHS grade 0x{other:x}")),
    }
}

fn video_speed_label(value: u8) -> Option<String> {
    match value {
        0 => None,
        1 => Some("V6 (6 MB/s)".to_string()),
        2 => Some("V10 (10 MB/s)".to_string()),
        3 => Some("V30 (30 MB/s)".to_string()),
        4 => Some("V60 (60 MB/s)".to_string()),
        5 => Some("V90 (90 MB/s)".to_string()),
        other => Some(format!("video class 0x{other:02x}")),
    }
}

fn parse_life_time(text: &str) -> (Option<u8>, Option<u8>) {
    let values: Vec<u8> = text
        .split_whitespace()
        .filter_map(parse_hex_u8)
        .filter(|value| *value > 0)
        .collect();
    (values.first().copied(), values.get(1).copied())
}

/// Each eMMC lifetime code covers a 10% band (0x01 = 0-10%, 0x0A = 90-100%,
/// 0x0B = exceeded). Return the band midpoint so "about 85%" is not rounded
/// down to "80%" nor up to "90%".
fn life_percent(value: u8) -> Option<u8> {
    match value {
        0 => None,
        1..=10 => Some(value * 10 - 5),
        _ => Some(100),
    }
}

fn pre_eol_label(value: u8) -> Option<String> {
    match value {
        1 => Some("normal (under 80% of reserved blocks used)".to_string()),
        2 => Some("warning (80% of reserved blocks used)".to_string()),
        3 => Some("urgent (90% of reserved blocks used)".to_string()),
        _ => None,
    }
}

fn parse_mmc_date(text: &str) -> (Option<u32>, Option<u32>) {
    let mut parts = text.split('/');
    let month = parts.next().and_then(|value| value.trim().parse::<u32>().ok());
    let year = parts.next().and_then(|value| value.trim().parse::<u32>().ok());
    match (year, month) {
        (Some(year), Some(month)) if year >= 1997 && (1..=12).contains(&month) => {
            (Some(year), Some(month))
        }
        _ => (None, None),
    }
}

fn bump(health: &mut HealthAssessment, severity: HealthGrade, points: u8, reason: String) {
    health.score = Some(health.score.unwrap_or(100).saturating_sub(points));
    if severity > health.grade {
        health.grade = severity;
    }
    health.reasons.push(reason);
}

fn apply_mmc_wear(health: &mut HealthAssessment, mmc: &MmcInfo) {
    if mmc.life_used_percent.is_none() && mmc.pre_eol_info.is_none() {
        return;
    }
    let before = health.grade;

    if let Some(percent) = mmc.life_used_percent {
        let (severity, points) = if percent >= 90 {
            (HealthGrade::Critical, 30)
        } else if percent >= 80 {
            (HealthGrade::Warning, 18)
        } else if percent >= 50 {
            (HealthGrade::Aging, 8)
        } else {
            (HealthGrade::Good, 0)
        };
        bump(
            health,
            severity,
            points,
            format!("eMMC lifetime estimate: about {percent}% used"),
        );
    }
    match mmc.pre_eol_info {
        Some(3) => bump(
            health,
            HealthGrade::Critical,
            30,
            "eMMC reserved blocks are nearly exhausted (PRE_EOL urgent)".to_string(),
        ),
        Some(2) => bump(
            health,
            HealthGrade::Warning,
            18,
            "eMMC has used 80% of its reserved blocks (PRE_EOL warning)".to_string(),
        ),
        _ => {}
    }

    if health.grade > before || before == HealthGrade::Unknown {
        health.summary = match health.grade {
            HealthGrade::Critical => {
                "eMMC wear is at or past its rated life; copy data and replace it".to_string()
            }
            HealthGrade::Warning => {
                "eMMC wear is advanced; copy important data and plan a replacement".to_string()
            }
            HealthGrade::Aging => "eMMC is showing wear; keep a verified backup".to_string(),
            _ => "eMMC wear telemetry looks healthy".to_string(),
        };
    }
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
        // Synthetic CID: manufacturer 0x02, OEM "TM", product "SE08G",
        // serial 0x12345678, manufacture date 2020-06 (year in bits 19:12,
        // month in 11:8).
        let cid = "02544d534530384780123456780146aa";
        let card = parse_cid(cid).expect("valid CID");
        assert_eq!(card.manufacturer_id, 0x02);
        assert_eq!(card.oem_id, "TM");
        assert_eq!(card.product, "SE08G");
        assert_eq!(card.serial, 0x1234_5678);
        assert_eq!(card.manufacture_year, Some(2020));
        assert_eq!(card.manufacture_month, Some(6));
        assert!(card.age_years.is_none());
        assert!(parse_cid("not-a-cid").is_none());
    }

    #[test]
    fn parses_sd_csd_capacity_and_write_protect() {
        // CSD v2.0, READ_BL_LEN 9 (512 bytes), C_SIZE 16383 => 8 GiB.
        let csd = "40000000000900003fff000000000000";
        let parsed = parse_csd(csd).expect("valid CSD");
        assert_eq!(parsed.structure, 1);
        assert_eq!(parsed.read_block_bytes, Some(512));
        assert_eq!(parsed.capacity_bytes, Some(8 * 1024 * 1024 * 1024));
        assert!(!parsed.permanent_write_protect);
        assert!(!parsed.temporary_write_protect);
        assert!(parse_csd("00").is_none());
    }

    #[test]
    fn parses_sd_status_speed_class_and_allocation_unit() {
        // speed class 4 (Class 10), AU code 9 (8 MiB), UHS grade 2 (U3),
        // video class 3 (V30), discard supported.
        let mut bytes = [0u8; 64];
        bytes[8] = 0x04;
        bytes[10] = 0x90;
        bytes[14] = 0x20;
        bytes[15] = 0x03;
        bytes[24] = 0x02;
        let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let status = parse_ssr(&hex).expect("valid SSR");
        assert_eq!(status.speed_class.as_deref(), Some("Class 10"));
        assert_eq!(status.uhs_speed_grade.as_deref(), Some("U3 (30 MB/s)"));
        assert_eq!(status.video_speed_class.as_deref(), Some("V30 (30 MB/s)"));
        assert_eq!(status.allocation_unit_bytes, Some(8 * 1024 * 1024));
        assert_eq!(status.discard_supported, Some(true));
        assert!(parse_ssr("0000").is_none());
    }

    #[test]
    fn parses_emmc_lifetime_bands_and_pre_eol() {
        assert_eq!(parse_life_time("0x01 0x09"), (Some(1), Some(9)));
        assert_eq!(parse_life_time("0x00 0x00"), (None, None));
        assert_eq!(life_percent(1), Some(5));
        assert_eq!(life_percent(9), Some(85));
        assert_eq!(life_percent(0x0B), Some(100));
        assert_eq!(life_percent(0), None);
        assert_eq!(
            pre_eol_label(2).as_deref(),
            Some("warning (80% of reserved blocks used)")
        );
        assert_eq!(parse_mmc_date("06/2020"), (Some(2020), Some(6)));
        assert_eq!(parse_mmc_date("nonsense"), (None, None));
    }

    #[test]
    fn emmc_urgent_eol_raises_unknown_grade() {
        let mut health = HealthAssessment {
            grade: HealthGrade::Unknown,
            score: None,
            summary: "No SMART telemetry available".to_string(),
            reasons: vec!["SMART is unsupported".to_string()],
            usage_age_days: None,
            calendar_age_note: String::new(),
            media_kind: "eMMC".to_string(),
        };
        let mmc = MmcInfo {
            life_time_a: Some(9),
            life_time_b: Some(2),
            life_used_percent: Some(85),
            pre_eol_info: Some(3),
            ..Default::default()
        };
        apply_mmc_wear(&mut health, &mmc);
        assert_eq!(health.grade, HealthGrade::Critical);
        assert!(health.score.unwrap_or(100) < 100);
        assert!(health.reasons.iter().any(|reason| reason.contains("PRE_EOL")));
        assert!(health.summary.contains("replace"));
    }

    #[test]
    fn reads_emmc_sysfs_directory_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for (name, value) in [
            ("type", "MMC"),
            ("name", "MMC04G"),
            ("date", "06/2020"),
            ("manfid", "0x000015"),
            ("oemid", "0x0100"),
            ("serial", "0x12345678"),
            ("fwrev", "0x1"),
            ("life_time", "0x09 0x02"),
            ("pre_eol_info", "0x02"),
        ] {
            std::fs::write(root.join(name), format!("{value}\n")).unwrap();
        }

        let (sd, mmc) = read_mmc_device(root);
        assert!(sd.is_none());
        let mmc = mmc.expect("eMMC info");
        assert_eq!(mmc.name.as_deref(), Some("MMC04G"));
        assert_eq!(mmc.manufacture_date.as_deref(), Some("2020-06"));
        assert_eq!(mmc.serial, Some(0x1234_5678));
        assert_eq!(mmc.life_time_a, Some(9));
        assert_eq!(mmc.life_time_b, Some(2));
        assert_eq!(mmc.life_used_percent, Some(85));
        assert_eq!(mmc.pre_eol_info, Some(2));
        assert_eq!(
            mmc.pre_eol.as_deref(),
            Some("warning (80% of reserved blocks used)")
        );
    }

    #[test]
    fn identifies_usb_bridge_vid_and_pid() {
        let dir = tempfile::tempdir().unwrap();
        // sysfs nests the interface (1-2:1.0) under the USB device (1-2).
        let device = dir.path().join("1-2");
        let interface = device.join("1-2:1.0");
        std::fs::create_dir_all(&interface).unwrap();
        std::fs::write(device.join("idVendor"), "0781\n").unwrap();
        std::fs::write(device.join("idProduct"), "5583\n").unwrap();
        std::fs::write(device.join("manufacturer"), "SanDisk\n").unwrap();
        std::fs::write(device.join("product"), "Ultra Fit\n").unwrap();
        std::fs::write(device.join("speed"), "5000\n").unwrap();

        let bridge = read_usb_bridge(&interface).expect("bridge");
        assert_eq!(bridge.vid, "0781");
        assert_eq!(bridge.pid, "5583");
        assert_eq!(bridge.product.as_deref(), Some("Ultra Fit"));
        assert_eq!(bridge.speed_mbps, Some(5000));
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
        assert!(health.mmc.is_none());
        assert!(health.usb.is_none());
        assert!(health.notes.iter().any(|note| note.contains("Image files")));
    }
}
