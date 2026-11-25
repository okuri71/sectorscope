//! Read-only MBR/GPT partition-table inspection and forensics.
//!
//! The report keeps both the *declared* table and the evidence around it:
//! signatures, CRC validity, the backup GPT header, extended-partition chains,
//! gaps and overlaps. It never edits the table; it only describes what is on
//! the media so a later decision can be deliberate.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

use serde::{Deserialize, Serialize};

use crate::device::TargetInfo;
use crate::util;

/// Cap on GPT entries read from the entries array.
pub const MAX_GPT_ENTRIES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scheme {
    None,
    Mbr,
    Gpt,
}

impl Scheme {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Mbr => "MBR",
            Self::Gpt => "GPT",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ByteRange {
    pub offset: u64,
    pub length: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PartitionEntry {
    pub index: usize,
    pub slot: String,
    pub bootable: bool,
    /// MBR type byte (`0x0c`) or the GPT type GUID.
    pub type_id: String,
    pub type_label: String,
    pub start_lba: u64,
    pub sectors: u64,
    pub offset: u64,
    pub length: u64,
    pub name: Option<String>,
    pub flags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MbrInfo {
    pub disk_signature: u32,
    pub protective: bool,
    pub extended_type: Option<u8>,
    pub logical_partitions: u64,
    pub signature_ok: bool,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GptInfo {
    pub used_backup: bool,
    pub header_lba: u64,
    pub backup_lba: u64,
    pub first_usable_lba: u64,
    pub last_usable_lba: u64,
    pub disk_guid: String,
    pub entries_lba: u64,
    pub entries_count: u32,
    pub entry_size: u32,
    pub header_crc: u32,
    pub computed_header_crc: u32,
    pub header_crc_ok: bool,
    pub entries_crc: u32,
    pub computed_entries_crc: u32,
    pub entries_crc_ok: bool,
    pub primary_valid: bool,
    pub backup_valid: bool,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PartitionReport {
    pub schema: u32,
    pub tool_version: String,
    pub generated_at: String,
    pub target: TargetInfo,
    pub sector_size: u64,
    pub scheme: Scheme,
    pub mbr: Option<MbrInfo>,
    pub gpt: Option<GptInfo>,
    pub entries: Vec<PartitionEntry>,
    pub gaps: Vec<ByteRange>,
    pub warnings: Vec<String>,
    pub notes: Vec<String>,
}

// ---------------------------------------------------------------------------
// Small binary helpers
// ---------------------------------------------------------------------------

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn u64_at(bytes: &[u8], offset: usize) -> Option<u64> {
    let slice = bytes.get(offset..offset + 8)?;
    Some(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn read_at(file: &mut File, offset: u64, length: usize) -> io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = vec![0u8; length];
    let mut filled = 0usize;
    while filled < length {
        match file.read(&mut bytes[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(interrupted) if interrupted.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    bytes.truncate(filled);
    Ok(bytes)
}

/// Standard IEEE CRC32 (same polynomial as the FAT manifest).
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn guid_string(bytes: &[u8]) -> String {
    if bytes.len() < 16 {
        return String::new();
    }
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        u16::from_le_bytes([bytes[4], bytes[5]]),
        u16::from_le_bytes([bytes[6], bytes[7]]),
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

const GPT_EFI_SYSTEM: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";
const GPT_BIOS_BOOT: &str = "21686148-6449-6e6f-744e-656564454649";
const GPT_MS_RESERVED: &str = "e3c9e316-0b5c-4db8-817d-f92df00215ae";
const GPT_MS_BASIC: &str = "ebd0a0a2-b9e5-4433-87c0-68b6b72699c7";
const GPT_LINUX_FS: &str = "0fc63daf-8483-4772-8e79-3d69d8477de4";
const GPT_LINUX_SWAP: &str = "0657fd6d-a4ab-43c4-84e5-0933c84b4f4f";
const GPT_LINUX_LVM: &str = "e6d6d379-f507-44c2-a23c-238f2a3df928";
const GPT_LINUX_RAID: &str = "a19d880f-05fc-4d3b-a006-743f0f84911e";
const GPT_LINUX_ROOT_ARM: &str = "b921b045-1df0-41c3-af44-4c6f280d3fae";
const GPT_APPLE_HFS: &str = "48465300-0000-11aa-aa11-00306543ecac";
const GPT_APPLE_APFS: &str = "7c3457ef-0000-11aa-aa11-00306543ecac";
const GPT_APPLE_RAID: &str = "52414944-0000-11aa-aa11-00306543ecac";
const GPT_CHROMEOS_KERNEL: &str = "fe3a2a5d-4f32-41a7-b725-accc3285a309";
const GPT_CHROMEOS_ROOT: &str = "3cb8e202-3b7e-47dd-8a3c-7ff2a13cfcec";

fn gpt_type_label(guid: &str) -> &'static str {
    match guid {
        GPT_EFI_SYSTEM => "EFI System",
        GPT_BIOS_BOOT => "BIOS boot",
        GPT_MS_RESERVED => "Microsoft reserved",
        GPT_MS_BASIC => "Microsoft basic data",
        GPT_LINUX_FS => "Linux filesystem",
        GPT_LINUX_SWAP => "Linux swap",
        GPT_LINUX_LVM => "Linux LVM",
        GPT_LINUX_RAID => "Linux RAID",
        GPT_LINUX_ROOT_ARM => "Linux root (ARM)",
        GPT_APPLE_HFS => "Apple HFS+",
        GPT_APPLE_APFS => "Apple APFS",
        GPT_APPLE_RAID => "Apple RAID",
        GPT_CHROMEOS_KERNEL => "ChromeOS kernel",
        GPT_CHROMEOS_ROOT => "ChromeOS root",
        _ => "unknown",
    }
}

fn mbr_type_label(type_id: u8) -> &'static str {
    match type_id {
        0x01 => "FAT12",
        0x04 => "FAT16 <32M",
        0x05 => "extended (CHS)",
        0x06 => "FAT16",
        0x07 => "NTFS / exFAT / HPFS",
        0x0B => "FAT32 (CHS)",
        0x0C => "FAT32 (LBA)",
        0x0E => "FAT16 (LBA)",
        0x0F => "extended (LBA)",
        0x11 => "hidden FAT12",
        0x12 => "OEM recovery",
        0x14 => "hidden FAT16 <32M",
        0x16 => "hidden FAT16",
        0x17 => "hidden NTFS",
        0x1B => "hidden FAT32",
        0x1C => "hidden FAT32 (LBA)",
        0x1E => "hidden FAT16 (LBA)",
        0x27 => "Windows recovery",
        0x39 => "Plan 9",
        0x3C => "PartitionMagic",
        0x42 => "Windows dynamic",
        0x4D => "QNX4",
        0x66 => "Novell",
        0x82 => "Linux swap",
        0x83 => "Linux",
        0x84 => "hidden Linux",
        0x85 => "Linux extended",
        0x86 => "NTFS volume set",
        0x8E => "Linux LVM",
        0xA5 => "FreeBSD",
        0xA6 => "OpenBSD",
        0xA8 => "macOS UFS",
        0xA9 => "NetBSD",
        0xAB => "macOS boot",
        0xAF => "macOS HFS+",
        0xBE => "Solaris boot",
        0xBF => "Solaris",
        0xEE => "GPT protective",
        0xEF => "EFI System",
        0xFD => "Linux RAID",
        _ => "unknown",
    }
}

fn is_extended(type_id: u8) -> bool {
    matches!(type_id, 0x05 | 0x0F | 0x85)
}

fn is_hidden(type_id: u8) -> bool {
    matches!(
        type_id,
        0x11 | 0x14 | 0x16 | 0x17 | 0x1B | 0x1C | 0x1E | 0x84
    )
}

fn utf16_name(bytes: &[u8]) -> Option<String> {
    let mut units = Vec::new();
    for pair in bytes.chunks_exact(2) {
        let unit = u16::from_le_bytes([pair[0], pair[1]]);
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    if units.is_empty() {
        None
    } else {
        Some(String::from_utf16_lossy(&units).trim().to_string())
    }
}

// ---------------------------------------------------------------------------
// MBR
// ---------------------------------------------------------------------------

fn mbr_entries(sector: &[u8], sector_size: u64, notes: &mut Vec<String>) -> Vec<PartitionEntry> {
    let mut entries = Vec::new();
    for index in 0..4 {
        let base = 446 + index * 16;
        let Some(status) = sector.get(base) else {
            break;
        };
        let Some(type_id) = sector.get(base + 4).copied() else {
            break;
        };
        if type_id == 0 {
            continue;
        }
        let Some(start_lba) = u32_at(sector, base + 8).map(u64::from) else {
            continue;
        };
        let Some(sectors) = u32_at(sector, base + 12).map(u64::from) else {
            continue;
        };
        if sectors == 0 {
            notes.push(format!("MBR slot {} declares zero sectors", index + 1));
        }
        let mut flags = vec!["primary".to_string()];
        if is_hidden(type_id) {
            flags.push("hidden".to_string());
        }
        if is_extended(type_id) {
            flags.push("extended".to_string());
        }
        if type_id == 0xEE {
            flags.push("protective".to_string());
        }
        entries.push(PartitionEntry {
            index: entries.len(),
            slot: format!("primary {}", index + 1),
            bootable: *status == 0x80,
            type_id: format!("0x{type_id:02x}"),
            type_label: mbr_type_label(type_id).to_string(),
            start_lba,
            sectors,
            offset: start_lba * sector_size,
            length: sectors * sector_size,
            name: None,
            flags,
        });
    }
    entries
}

fn extended_chain(
    file: &mut File,
    base_lba: u64,
    sector_size: u64,
    entries: &mut Vec<PartitionEntry>,
    warnings: &mut Vec<String>,
    notes: &mut Vec<String>,
) -> u64 {
    let mut current = base_lba;
    let mut logical = 0u64;
    for _ in 0..64 {
        let offset = current.saturating_mul(sector_size);
        let sector = match read_at(file, offset, 512) {
            Ok(sector) if sector.len() == 512 => sector,
            Ok(_) => {
                notes.push(format!("EBR at LBA {current} is short; chain stops"));
                break;
            }
            Err(error) => {
                warnings.push(format!("cannot read EBR at LBA {current}: {error}"));
                break;
            }
        };
        if sector.get(510) != Some(&0x55) || sector.get(511) != Some(&0xAA) {
            warnings.push(format!("EBR at LBA {current} is missing the 0x55AA signature"));
        }
        let head = &sector[446..462];
        let type_id = head[4];
        let start = u32_at(head, 8).map(u64::from).unwrap_or(0);
        let sectors = u32_at(head, 12).map(u64::from).unwrap_or(0);
        if type_id != 0 && sectors > 0 {
            logical += 1;
            let absolute = current.saturating_add(start);
            let mut flags = vec!["logical".to_string()];
            if is_hidden(type_id) {
                flags.push("hidden".to_string());
            }
            entries.push(PartitionEntry {
                index: entries.len(),
                slot: format!("logical {logical}"),
                bootable: head[0] == 0x80,
                type_id: format!("0x{type_id:02x}"),
                type_label: mbr_type_label(type_id).to_string(),
                start_lba: absolute,
                sectors,
                offset: absolute.saturating_mul(sector_size),
                length: sectors.saturating_mul(sector_size),
                name: None,
                flags,
            });
        }
        let next = &sector[462..478];
        let next_type = next[4];
        let next_start = u32_at(next, 8).map(u64::from).unwrap_or(0);
        if is_extended(next_type) && next_start != 0 {
            let next_lba = base_lba.saturating_add(next_start);
            if next_lba == current {
                warnings.push("extended-partition chain loops on itself".to_string());
                break;
            }
            current = next_lba;
        } else {
            break;
        }
    }
    logical
}

// ---------------------------------------------------------------------------
// GPT
// ---------------------------------------------------------------------------

struct GptHeader {
    header_lba: u64,
    backup_lba: u64,
    first_usable: u64,
    last_usable: u64,
    disk_guid: String,
    entries_lba: u64,
    entries_count: u32,
    entry_size: u32,
    header_crc: u32,
    computed_crc: u32,
    crc_ok: bool,
}

fn gpt_header(sector: &[u8], lba: u64, sector_size: u64, notes: &mut Vec<String>) -> Option<GptHeader> {
    if sector.len() < 92 || &sector[..8] != b"EFI PART" {
        return None;
    }
    let header_size = u32_at(sector, 12)?;
    if header_size < 92 || u64::from(header_size) > sector_size {
        notes.push(format!(
            "GPT header at LBA {lba} has an impossible size ({header_size})"
        ));
        return None;
    }
    let header_crc = u32_at(sector, 16)?;
    let mut copy = sector[..header_size as usize].to_vec();
    copy[16..20].fill(0);
    let computed_crc = crc32(&copy);
    let crc_ok = computed_crc == header_crc;
    if !crc_ok {
        notes.push(format!(
            "GPT header at LBA {lba} CRC is {:08x}, computed {:08x}",
            header_crc, computed_crc
        ));
    }
    Some(GptHeader {
        header_lba: lba,
        backup_lba: u64_at(sector, 32)?,
        first_usable: u64_at(sector, 40)?,
        last_usable: u64_at(sector, 48)?,
        disk_guid: guid_string(&sector[56..72]),
        entries_lba: u64_at(sector, 72)?,
        entries_count: u32_at(sector, 80)?,
        entry_size: u32_at(sector, 84)?,
        header_crc,
        computed_crc,
        crc_ok,
    })
}

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

pub fn inspect(target: &TargetInfo) -> io::Result<PartitionReport> {
    let sector_size = if target.logical_sector_size >= 512 {
        target.logical_sector_size
    } else {
        512
    };
    let mut notes = Vec::new();
    let mut warnings = Vec::new();
    let mut file = File::open(&target.path)?;

    let first = read_at(&mut file, 0, sector_size as usize)?;
    if first.len() < 512 {
        warnings.push("the first sector is shorter than 512 bytes".to_string());
    }
    let signature_ok = first.get(510) == Some(&0x55) && first.get(511) == Some(&0xAA);
    if !signature_ok && first.len() >= 512 {
        warnings.push("sector 0 is missing the 0x55AA boot signature".to_string());
    }

    let mbr_list = if first.len() >= 512 {
        mbr_entries(&first, sector_size, &mut notes)
    } else {
        Vec::new()
    };
    let protective = mbr_list.iter().any(|entry| entry.type_id == "0xee");
    let extended = mbr_list.iter().find_map(|entry| {
        let value = u8::from_str_radix(entry.type_id.trim_start_matches("0x"), 16).ok()?;
        is_extended(value).then_some((value, entry.start_lba))
    });

    let mut entries = mbr_list.clone();
    let mut logical_count = 0u64;
    if let Some((_, base_lba)) = extended {
        if !protective {
            logical_count = extended_chain(
                &mut file,
                base_lba,
                sector_size,
                &mut entries,
                &mut warnings,
                &mut notes,
            );
        }
    }

    let mbr = Some(MbrInfo {
        disk_signature: u32_at(&first, 440).unwrap_or(0),
        protective,
        extended_type: extended.map(|(value, _)| value),
        logical_partitions: logical_count,
        signature_ok,
        notes: Vec::new(),
    });

    // GPT: primary at LBA 1, backup at the last LBA.
    let last_lba = target.size_bytes / sector_size;
    let primary_sector = read_at(&mut file, sector_size, sector_size as usize).unwrap_or_default();
    let mut gpt_notes = Vec::new();
    let primary = gpt_header(&primary_sector, 1, sector_size, &mut gpt_notes);
    let backup_lba = primary
        .as_ref()
        .map(|header| header.backup_lba)
        .filter(|lba| *lba > 1 && *lba < last_lba + 1)
        .unwrap_or_else(|| last_lba.saturating_sub(1));
    let backup_sector =
        read_at(&mut file, backup_lba.saturating_mul(sector_size), sector_size as usize)
            .unwrap_or_default();
    let backup = gpt_header(&backup_sector, backup_lba, sector_size, &mut gpt_notes);

    let mut gpt = None;
    if primary.is_some() || backup.is_some() {
        let primary_ok = primary.as_ref().map(|header| header.crc_ok).unwrap_or(false);
        let backup_ok = backup.as_ref().map(|header| header.crc_ok).unwrap_or(false);
        let (header, used_backup) = if primary_ok {
            (primary.as_ref().unwrap(), false)
        } else if backup_ok {
            if primary.is_some() {
                warnings.push(
                    "primary GPT header is invalid; the backup header was used".to_string(),
                );
            } else {
                warnings.push("no primary GPT header; the backup header was used".to_string());
            }
            (backup.as_ref().unwrap(), true)
        } else if let Some(header) = primary.as_ref() {
            warnings.push(
                "primary GPT header CRC is invalid and no valid backup was found".to_string(),
            );
            (header, false)
        } else {
            (backup.as_ref().unwrap(), true)
        };

        let array_offset = header.entries_lba.saturating_mul(sector_size);
        let count = (header.entries_count as usize).min(MAX_GPT_ENTRIES);
        let bytes_needed = count.saturating_mul(header.entry_size as usize);
        let array = read_at(&mut file, array_offset, bytes_needed).unwrap_or_default();
        let computed_entries_crc = crc32(&array);
        let header_bytes = if used_backup {
            &backup_sector
        } else {
            &primary_sector
        };
        let declared_entries_crc = u32_at(header_bytes, 88).unwrap_or(0);
        let entries_crc_ok = computed_entries_crc == declared_entries_crc;
        if !entries_crc_ok {
            warnings.push(format!(
                "GPT entries CRC is {declared_entries_crc:08x}, computed {computed_entries_crc:08x}"
            ));
        }

        let mut gpt_entries_list = Vec::new();
        if header.entry_size >= 128 && header.entry_size <= 4096 {
            for index in 0..count {
                let base = index * header.entry_size as usize;
                let Some(item) = array.get(base..base + header.entry_size as usize) else {
                    break;
                };
                if item[..16].iter().all(|byte| *byte == 0) {
                    continue;
                }
                let type_guid = guid_string(&item[..16]);
                let unique_guid = guid_string(&item[16..32]);
                let first_lba = u64_at(item, 32).unwrap_or(0);
                let last_part_lba = u64_at(item, 40).unwrap_or(0);
                let sectors = last_part_lba
                    .saturating_sub(first_lba)
                    .saturating_add(1);
                let mut flags = vec!["gpt".to_string()];
                if used_backup {
                    flags.push("from backup table".to_string());
                }
                if unique_guid.is_empty() {
                    flags.push("missing unique GUID".to_string());
                }
                if last_part_lba < first_lba {
                    flags.push("invalid LBA range".to_string());
                }
                gpt_entries_list.push(PartitionEntry {
                    index: gpt_entries_list.len(),
                    slot: format!("GPT {}", index + 1),
                    bootable: false,
                    type_id: type_guid.clone(),
                    type_label: gpt_type_label(&type_guid).to_string(),
                    start_lba: first_lba,
                    sectors,
                    offset: first_lba.saturating_mul(sector_size),
                    length: sectors.saturating_mul(sector_size),
                    name: utf16_name(&item[56..header.entry_size.min(128) as usize]),
                    flags,
                });
            }
        } else {
            warnings.push(format!(
                "GPT entry size {} is outside the expected 128..=4096",
                header.entry_size
            ));
        }

        if header.entries_count as usize > count {
            notes.push(format!(
                "GPT lists {} entries; only the first {count} were read",
                header.entries_count
            ));
        }

        if !gpt_entries_list.is_empty() {
            entries = gpt_entries_list;
        }
        gpt = Some(GptInfo {
            used_backup,
            header_lba: header.header_lba,
            backup_lba: header.backup_lba,
            first_usable_lba: header.first_usable,
            last_usable_lba: header.last_usable,
            disk_guid: header.disk_guid.clone(),
            entries_lba: header.entries_lba,
            entries_count: header.entries_count,
            entry_size: header.entry_size,
            header_crc: header.header_crc,
            computed_header_crc: header.computed_crc,
            header_crc_ok: header.crc_ok,
            entries_crc: declared_entries_crc,
            computed_entries_crc,
            entries_crc_ok,
            primary_valid: primary_ok,
            backup_valid: backup_ok,
            notes: gpt_notes,
        });
    }

    let scheme = if gpt.is_some() {
        Scheme::Gpt
    } else if !entries.is_empty() {
        Scheme::Mbr
    } else {
        Scheme::None
    };

    // Sort by start so gaps and overlaps read naturally.
    entries.sort_by_key(|entry| (entry.offset, entry.length));
    for (index, entry) in entries.iter_mut().enumerate() {
        entry.index = index;
    }

    if target.size_bytes > 0 {
        for entry in &entries {
            if entry.offset.saturating_add(entry.length) > target.size_bytes {
                warnings.push(format!(
                    "{} extends past the end of the target",
                    entry.slot
                ));
            }
        }
    }

    let mut gaps = Vec::new();
    let mut cursor = 0u64;
    for entry in &entries {
        if entry.offset > cursor {
            gaps.push(ByteRange {
                offset: cursor,
                length: entry.offset - cursor,
            });
        }
        if entry.offset < cursor {
            warnings.push(format!(
                "{} overlaps the previous partition at byte 0x{:x}",
                entry.slot, entry.offset
            ));
        }
        cursor = cursor.max(entry.offset.saturating_add(entry.length));
    }
    if target.size_bytes > cursor {
        gaps.push(ByteRange {
            offset: cursor,
            length: target.size_bytes - cursor,
        });
    }
    gaps.retain(|gap| gap.length >= 1024 * 1024);
    gaps.truncate(64);

    let mut all_notes = notes;
    all_notes.push(format!(
        "Inspected with a {sector_size}-byte logical sector size."
    ));
    all_notes.push("This is a read-only description; nothing was written.".to_string());

    Ok(PartitionReport {
        schema: crate::REPORT_SCHEMA,
        tool_version: crate::VERSION.to_string(),
        generated_at: util::now_rfc3339(),
        target: target.clone(),
        sector_size,
        scheme,
        mbr,
        gpt,
        entries,
        gaps,
        warnings,
        notes: all_notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device;
    use std::io::Write;

    const SECTOR: usize = 512;

    fn write_mbr_entry(image: &mut [u8], base: usize, status: u8, kind: u8, start: u32, sectors: u32) {
        image[base] = status;
        image[base + 4] = kind;
        image[base + 8..base + 12].copy_from_slice(&start.to_le_bytes());
        image[base + 12..base + 16].copy_from_slice(&sectors.to_le_bytes());
    }

    fn parse_guid(value: &str) -> [u8; 16] {
        let hex: String = value.chars().filter(|ch| *ch != '-').collect();
        let mut raw = [0u8; 16];
        for index in 0..16 {
            raw[index] = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).unwrap();
        }
        [
            raw[3], raw[2], raw[1], raw[0],
            raw[5], raw[4],
            raw[7], raw[6],
            raw[8], raw[9], raw[10], raw[11], raw[12], raw[13], raw[14], raw[15],
        ]
    }

    fn target_for(bytes: &[u8]) -> (tempfile::NamedTempFile, TargetInfo) {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(bytes).unwrap();
        file.flush().unwrap();
        let target = device::inspect_target(file.path()).unwrap();
        (file, target)
    }

    fn build_mbr() -> Vec<u8> {
        let mut image = vec![0u8; 16 * 1024 * 1024];
        image[440..444].copy_from_slice(&0xDEAD_BEEFu32.to_le_bytes());
        write_mbr_entry(&mut image, 446, 0x80, 0x0C, 2048, 2048);
        write_mbr_entry(&mut image, 462, 0x00, 0x83, 4096, 2048);
        write_mbr_entry(&mut image, 478, 0x00, 0x0F, 8192, 4096);
        image[510] = 0x55;
        image[511] = 0xAA;

        // First EBR: one logical partition and a pointer to the next EBR.
        let first_ebr = 8192 * SECTOR;
        write_mbr_entry(&mut image, first_ebr + 446, 0x00, 0x83, 63, 100);
        write_mbr_entry(&mut image, first_ebr + 462, 0x00, 0x0F, 512, 200);
        image[first_ebr + 510] = 0x55;
        image[first_ebr + 511] = 0xAA;

        let second_ebr = (8192 + 512) * SECTOR;
        write_mbr_entry(&mut image, second_ebr + 446, 0x00, 0x07, 63, 200);
        image[second_ebr + 510] = 0x55;
        image[second_ebr + 511] = 0xAA;
        image
    }

    fn build_gpt(with_backup: bool) -> Vec<u8> {
        let total_sectors = 16 * 1024usize;
        let mut image = vec![0u8; total_sectors * SECTOR];
        // Protective MBR.
        write_mbr_entry(&mut image, 446, 0x00, 0xEE, 1, (total_sectors - 1) as u32);
        image[510] = 0x55;
        image[511] = 0xAA;

        let entries_count = 128u32;
        let entry_size = 128u32;
        let entries_bytes = (entries_count * entry_size) as usize;
        let mut entries = vec![0u8; entries_bytes];
        // First entry: EFI System, LBA 2048..4095, name "EFI".
        entries[0..16].copy_from_slice(&parse_guid("c12a7328-f81f-11d2-ba4b-00a0c93ec93b"));
        entries[16..32].copy_from_slice(&parse_guid("11111111-2222-3333-4444-555555555555"));
        entries[32..40].copy_from_slice(&2048u64.to_le_bytes());
        entries[40..48].copy_from_slice(&4095u64.to_le_bytes());
        for (index, unit) in "EFI".encode_utf16().enumerate() {
            let at = 56 + index * 2;
            entries[at..at + 2].copy_from_slice(&unit.to_le_bytes());
        }
        // Second entry: Linux filesystem, LBA 4096..8191, name "data".
        entries[128..144].copy_from_slice(&parse_guid("0fc63daf-8483-4772-8e79-3d69d8477de4"));
        entries[144..160].copy_from_slice(&parse_guid("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"));
        entries[160..168].copy_from_slice(&4096u64.to_le_bytes());
        entries[168..176].copy_from_slice(&8191u64.to_le_bytes());
        for (index, unit) in "data".encode_utf16().enumerate() {
            let at = 128 + 56 + index * 2;
            entries[at..at + 2].copy_from_slice(&unit.to_le_bytes());
        }
        let entries_crc = crc32(&entries);
        image[2 * SECTOR..2 * SECTOR + entries_bytes].copy_from_slice(&entries);

        let last_lba = (total_sectors - 1) as u64;
        let backup_entries_lba = last_lba - 32;
        let mut header = vec![0u8; SECTOR];
        header[..8].copy_from_slice(b"EFI PART");
        header[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        header[12..16].copy_from_slice(&92u32.to_le_bytes());
        header[24..32].copy_from_slice(&1u64.to_le_bytes());
        header[32..40].copy_from_slice(&last_lba.to_le_bytes());
        header[40..48].copy_from_slice(&34u64.to_le_bytes());
        header[48..56].copy_from_slice(&(last_lba - 34).to_le_bytes());
        header[56..72].copy_from_slice(&parse_guid("99999999-8888-7777-6666-555555555555"));
        header[72..80].copy_from_slice(&2u64.to_le_bytes());
        header[80..84].copy_from_slice(&entries_count.to_le_bytes());
        header[84..88].copy_from_slice(&entry_size.to_le_bytes());
        header[88..92].copy_from_slice(&entries_crc.to_le_bytes());
        let crc = crc32(&header[..92]);
        header[16..20].copy_from_slice(&crc.to_le_bytes());
        image[SECTOR..2 * SECTOR].copy_from_slice(&header);

        if with_backup {
            // Backup entries and header.
            let backup_entries_at = (backup_entries_lba as usize) * SECTOR;
            image[backup_entries_at..backup_entries_at + entries_bytes]
                .copy_from_slice(&entries);
            let mut backup = vec![0u8; SECTOR];
            backup[..8].copy_from_slice(b"EFI PART");
            backup[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
            backup[12..16].copy_from_slice(&92u32.to_le_bytes());
            backup[24..32].copy_from_slice(&last_lba.to_le_bytes());
            backup[32..40].copy_from_slice(&1u64.to_le_bytes());
            backup[40..48].copy_from_slice(&34u64.to_le_bytes());
            backup[48..56].copy_from_slice(&(last_lba - 34).to_le_bytes());
            backup[56..72].copy_from_slice(&parse_guid("99999999-8888-7777-6666-555555555555"));
            backup[72..80].copy_from_slice(&backup_entries_lba.to_le_bytes());
            backup[80..84].copy_from_slice(&entries_count.to_le_bytes());
            backup[84..88].copy_from_slice(&entry_size.to_le_bytes());
            backup[88..92].copy_from_slice(&entries_crc.to_le_bytes());
            let backup_crc = crc32(&backup[..92]);
            backup[16..20].copy_from_slice(&backup_crc.to_le_bytes());
            let at = (last_lba as usize) * SECTOR;
            image[at..at + SECTOR].copy_from_slice(&backup);
        }

        image
    }

    #[test]
    fn reads_mbr_primaries_and_extended_logicals() {
        let image = build_mbr();
        let (_file, target) = target_for(&image);
        let report = inspect(&target).unwrap();
        assert_eq!(report.scheme, Scheme::Mbr);
        assert_eq!(report.mbr.as_ref().unwrap().disk_signature, 0xDEAD_BEEF);
        assert_eq!(report.mbr.as_ref().unwrap().logical_partitions, 2);
        assert_eq!(report.entries.len(), 5);
        let bootable = report
            .entries
            .iter()
            .find(|entry| entry.slot == "primary 1")
            .unwrap();
        assert!(bootable.bootable);
        assert_eq!(bootable.type_label, "FAT32 (LBA)");
        assert_eq!(bootable.offset, 2048 * SECTOR as u64);
        let logical = report
            .entries
            .iter()
            .find(|entry| entry.slot == "logical 1")
            .unwrap();
        assert_eq!(logical.offset, (8192 + 63) * SECTOR as u64);
        assert_eq!(logical.length, 100 * SECTOR as u64);
        let second = report
            .entries
            .iter()
            .find(|entry| entry.slot == "logical 2")
            .unwrap();
        assert_eq!(second.type_label, "NTFS / exFAT / HPFS");
        assert_eq!(second.offset, (8192 + 512 + 63) * SECTOR as u64);
    }

    #[test]
    fn reads_gpt_entries_and_names() {
        let image = build_gpt(true);
        let (_file, target) = target_for(&image);
        let report = inspect(&target).unwrap();
        assert_eq!(report.scheme, Scheme::Gpt);
        let gpt = report.gpt.as_ref().unwrap();
        assert!(gpt.primary_valid);
        assert!(gpt.header_crc_ok);
        assert!(gpt.entries_crc_ok);
        assert!(!gpt.used_backup);
        assert_eq!(report.entries.len(), 2);
        assert_eq!(report.entries[0].type_label, "EFI System");
        assert_eq!(report.entries[0].name.as_deref(), Some("EFI"));
        assert_eq!(report.entries[1].type_label, "Linux filesystem");
        assert_eq!(report.entries[1].name.as_deref(), Some("data"));
    }

    #[test]
    fn falls_back_to_the_backup_gpt_header() {
        let mut image = build_gpt(true);
        // Corrupt the primary header CRC field.
        image[SECTOR + 16] ^= 0xFF;
        let (_file, target) = target_for(&image);
        let report = inspect(&target).unwrap();
        let gpt = report.gpt.as_ref().unwrap();
        assert!(!gpt.primary_valid);
        assert!(gpt.backup_valid);
        assert!(gpt.used_backup);
        assert_eq!(report.entries.len(), 2);
        assert!(report
            .warnings
            .iter()
            .any(|warning| warning.contains("backup header was used")));
    }

    #[test]
    fn flags_overlapping_partitions_and_gaps() {
        let mut image = build_gpt(false);
        // Rewrite the second entry to overlap the first.
        let second = 2 * SECTOR + 128;
        image[second + 32..second + 40].copy_from_slice(&3000u64.to_le_bytes());
        image[second + 40..second + 48].copy_from_slice(&6000u64.to_le_bytes());
        let array = &image[2 * SECTOR..2 * SECTOR + 128 * 128];
        let entries_crc = crc32(array);
        image[SECTOR + 88..SECTOR + 92].copy_from_slice(&entries_crc.to_le_bytes());
        let crc = crc32(&image[SECTOR..SECTOR + 92]);
        image[SECTOR + 16..SECTOR + 20].copy_from_slice(&crc.to_le_bytes());

        let (_file, target) = target_for(&image);
        let report = inspect(&target).unwrap();
        assert!(report
            .warnings
            .iter()
            .any(|warning| warning.contains("overlaps")));
        assert!(!report.gaps.is_empty());
    }
}
