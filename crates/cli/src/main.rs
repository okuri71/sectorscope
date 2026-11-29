use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use sectorscope_core::carve::{self, FileKind, RecoveryOptions};
use sectorscope_core::device::{self, TargetInfo};
use sectorscope_core::evidence::{self, EvidenceKind, EvidenceSource};
use sectorscope_core::fat::{self, EntryState, FatKind, SalvageOptions};
use sectorscope_core::flash::{self, FlashHealth};
use sectorscope_core::fs::{self, RepairAuthority};
use sectorscope_core::hex::{self, FindReport, FindRequest, HexDump, HexRequest, HexRow};
use sectorscope_core::history;
use sectorscope_core::image::{self, ImageOptions};
use sectorscope_core::impact::{self, ImpactOptions, MediaSpan};
use sectorscope_core::partition;
use sectorscope_core::progress::{self, Stage};
use sectorscope_core::relink;
use sectorscope_core::report;
use sectorscope_core::safety;
use sectorscope_core::salvage;
use sectorscope_core::scan::{self, ScanOptions, ScanReport, ScanSnapshot};
use sectorscope_core::smart::{self, HealthAssessment, HealthGrade, SmartInfo};
use sectorscope_core::triage::{self, CheckFacts, ScanFacts};
use sectorscope_core::util;

static JSON_PROGRESS: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Parser)]
#[command(
    name = "sectorscope-cli",
    version,
    about = "Read-only disk inspection, surface scan, filesystem check and file carving",
    long_about = "SectorScope CLI. Raw media is opened read-only. Filesystem repair is gated \
                  behind an exact confirmation string. Run raw-device commands with sudo."
)]
struct Cli {
    /// Emit one JSON object per progress update (NDJSON) on stderr
    #[arg(long, global = true)]
    json_progress: bool,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// List disks, partitions and image-capable targets
    Devices {
        #[arg(long)]
        json: bool,
    },
    /// Show SMART health/age for every physical disk or removable device
    Health {
        /// Check only this target instead of every physical drive
        target: Option<String>,
        /// Do not append results to the trend history
        #[arg(long)]
        no_history: bool,
        #[arg(long)]
        json: bool,
    },
    /// Report USB/SD flash identity, age and wear telemetry
    Flash {
        /// Check only this target instead of every physical drive
        target: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Show all available information for one target
    Info {
        target: String,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        no_smart: bool,
        #[arg(long)]
        no_metadata: bool,
    },
    /// Read-only hex/ASCII dump of a region
    Hex {
        target: String,
        /// Start offset: decimal, hexadecimal (0x200) or with a size suffix
        #[arg(long, short = 'o', default_value = "0")]
        offset: String,
        /// Bytes to read; capped at 1 MiB
        #[arg(long, short = 'n', default_value = "512")]
        length: String,
        /// Bytes per line (1-64)
        #[arg(long, short = 'w', default_value_t = 16)]
        width: usize,
        /// Search for this literal ASCII text instead of dumping a window
        #[arg(long)]
        find: Option<String>,
        /// Extract printable ASCII runs instead of a literal search
        #[arg(long, conflicts_with = "find")]
        strings: bool,
        /// Search starts at this offset (default 0)
        #[arg(long)]
        find_start: Option<String>,
        /// Maximum bytes to search, e.g. 64MiB; capped at 4GiB
        #[arg(long)]
        find_bytes: Option<String>,
        /// Minimum printable run length for --strings
        #[arg(long, default_value_t = 4)]
        min_run: usize,
        /// Case-insensitive literal search
        #[arg(long, short = 'i')]
        ignore_case: bool,
        /// Stop after this many hits (0 = up to 10,000)
        #[arg(long, default_value_t = 200)]
        find_limit: usize,
        #[arg(long)]
        json: bool,
    },
    /// Plan and export a FAT12/16/32, exFAT, ext2/3/4 or NTFS filesystem from an image or device
    Salvage {
        target: String,
        /// Destination directory for the exported tree
        #[arg(long)]
        dest: PathBuf,
        /// Actually write the files after a successful space preflight
        #[arg(long)]
        export: bool,
        /// Do not include deleted directory entries
        #[arg(long)]
        no_deleted: bool,
        /// Export orphaned allocations as raw lost+found files
        #[arg(long)]
        lost_chains: bool,
        /// Preview unlinked ext2/3/4 inodes and deleted NTFS MFT records
        #[arg(long, visible_alias = "orphan-records")]
        orphan_inodes: bool,
        /// Export zero-byte placeholders for fully overwritten entries
        #[arg(long)]
        include_overwritten: bool,
        /// Skip the post-write read-back verification
        #[arg(long)]
        no_verify: bool,
        /// Ignore an existing manifest and rewrite everything
        #[arg(long)]
        no_resume: bool,
        /// Save the plan/structure JSON to this path
        #[arg(long)]
        plan: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Inspect MBR/GPT partition tables, including extended chains and backups
    Partitions {
        target: String,
        /// Save the full JSON report to this path
        #[arg(long)]
        report: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Map bad/slow media ranges onto named files from a salvage plan
    Impact {
        target: String,
        /// Scan report to take bad and slow ranges from
        #[arg(long)]
        scan: Option<PathBuf>,
        /// Image map to take bad ranges from
        #[arg(long)]
        image_map: Option<PathBuf>,
        /// Reuse a saved salvage plan instead of reading the filesystem
        #[arg(long)]
        salvage_plan: Option<PathBuf>,
        /// Ignore slow ranges (only unreadable ranges count)
        #[arg(long)]
        no_slow: bool,
        /// Include files with no bad or slow bytes
        #[arg(long)]
        intact: bool,
        /// Save the full JSON report to this path
        #[arg(long)]
        report: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Re-check an exported FAT tree against its recorded manifest
    Verify {
        /// Manifest written by `salvage --export`
        manifest: PathBuf,
        /// Save the full JSON report to this path
        #[arg(long)]
        report: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Re-link deleted FAT entries in place from a verified export (dry run by default)
    Relink {
        target: String,
        /// Manifest written by `salvage --export`
        #[arg(long)]
        manifest: PathBuf,
        /// Write the changes; without this only the plan is printed
        #[arg(long)]
        apply: bool,
        /// Confirm that an independent copy of everything important exists
        #[arg(long)]
        i_have_a_backup: bool,
        /// Exact confirmation string: `REPAIR <device>`
        #[arg(long)]
        confirm: Option<String>,
        /// Undo journal path (default: next to the manifest)
        #[arg(long)]
        journal: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Restore the before-images recorded by a re-link journal
    Undo {
        target: String,
        /// Journal written by `relink --apply`
        #[arg(long)]
        journal: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Collect reports into a checksummed evidence bundle
    Evidence {
        target: String,
        /// Destination folder for the bundle
        #[arg(long)]
        dest: PathBuf,
        /// Surface-scan report(s)
        #[arg(long)]
        scan: Vec<PathBuf>,
        /// Image map file(s)
        #[arg(long)]
        image_map: Vec<PathBuf>,
        /// Partition report(s)
        #[arg(long)]
        partitions: Vec<PathBuf>,
        /// Salvage plan(s)
        #[arg(long)]
        salvage_plan: Vec<PathBuf>,
        /// Salvage manifest(s)
        #[arg(long)]
        salvage_manifest: Vec<PathBuf>,
        /// Impact report(s)
        #[arg(long)]
        impact: Vec<PathBuf>,
        /// Triage report(s)
        #[arg(long)]
        triage: Vec<PathBuf>,
        /// Export-verification report(s)
        #[arg(long)]
        verify: Vec<PathBuf>,
        /// SMART snapshot(s)
        #[arg(long)]
        smart: Vec<PathBuf>,
        /// Any other artifact to include
        #[arg(long)]
        extra: Vec<PathBuf>,
        /// Save a copy of the bundle index to this path
        #[arg(long)]
        report: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Copy a failing source to an offset-preserving image, with a crash-safe map
    Image {        target: String,
        /// Destination image file (on a different disk)
        #[arg(long, short = 'o')]
        output: PathBuf,
        /// Map file (default: <output>.map.json)
        #[arg(long)]
        map: Option<PathBuf>,
        #[arg(long, default_value = "4MiB")]
        chunk: String,
        #[arg(long, default_value_t = 1)]
        retries: u32,
        #[arg(long, default_value_t = 100)]
        retry_delay_ms: u64,
        /// Copy bad ranges from an existing scan report without re-probing them
        #[arg(long)]
        from_scan: Option<PathBuf>,
        /// Replace an existing destination image
        #[arg(long)]
        overwrite: bool,
        /// Start over instead of resuming from the map
        #[arg(long)]
        no_resume: bool,
        /// Abort at the first unreadable sector instead of zero-filling it
        #[arg(long)]
        abort_on_bad: bool,
        /// Rate limit, e.g. 40MiB; 0 means unlimited
        #[arg(long, default_value = "0")]
        rate: String,
        #[arg(long)]
        no_direct: bool,
        /// Print the space preflight and exit without writing
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },
    /// Read-only sequential surface scan with bad-sector isolation
    Scan {        target: String,
        #[arg(long, default_value = "4MiB")]
        chunk: String,
        #[arg(long, default_value_t = 4096)]
        tiles: usize,
        #[arg(long, default_value_t = 750)]
        slow_ms: u64,
        #[arg(long)]
        report: Option<PathBuf>,
        #[arg(long)]
        resume: Option<PathBuf>,
        #[arg(long)]
        no_direct: bool,
        #[arg(long)]
        stop_on_error: bool,
        #[arg(long)]
        no_smart: bool,
        #[arg(long)]
        json: bool,
    },
    /// Inspect and optionally run a filesystem check/repair
    Check {
        target: String,
        /// Actually execute the read-only check tool
        #[arg(long)]
        run: bool,
        /// Execute the repair plan instead of the read-only plan
        #[arg(long)]
        repair: bool,
        /// Must be exactly "REPAIR <device>" for a repair
        #[arg(long)]
        confirm: Option<String>,
        #[arg(long)]
        i_have_a_backup: bool,
        #[arg(long)]
        json: bool,
    },
    /// Survey recoverable files by type and optionally carve them
    Recover {
        target: String,
        #[arg(long)]
        dest: PathBuf,
        #[arg(long, default_value = "jpeg,png,pdf,zip,gif")]
        types: String,
        /// Write the files after a successful survey (otherwise survey only)
        #[arg(long)]
        extract: bool,
        #[arg(long, default_value_t = 512)]
        min_size: u64,
        #[arg(long)]
        max_size: Option<u64>,
        /// Include candidates whose end marker was not found
        #[arg(long)]
        salvage_truncated: bool,
        #[arg(long)]
        json: bool,
    },
    /// Run an end-to-end scan and carve test on a temporary image
    Selftest,
    /// Classify damage as hardware, transport or filesystem
    Triage {
        target: String,
        /// Use a previously written scan report instead of scanning now
        #[arg(long)]
        scan_report: Option<PathBuf>,
        /// Run a full surface scan first (slow but decisive)
        #[arg(long)]
        scan: bool,
        /// Also run the read-only filesystem check
        #[arg(long)]
        check: bool,
        #[arg(long)]
        no_smart: bool,
        /// Do not append this result to the target's trend history
        #[arg(long)]
        no_history: bool,
        #[arg(long)]
        json: bool,
    },
    /// Show recorded SMART trend and growth warnings for a target
    History {
        target: String,
        #[arg(long)]
        json: bool,
    },
}

fn main() {
    let cli = Cli::parse();
    JSON_PROGRESS.store(cli.json_progress, Ordering::Relaxed);
    let cancel = Arc::new(AtomicBool::new(false));
    let handler_cancel = cancel.clone();
    let _ = ctrlc::set_handler(move || {
        if handler_cancel.swap(true, Ordering::SeqCst) {
            eprintln!("second interrupt: forcing exit");
            std::process::exit(130);
        } else {
            eprintln!("\ninterrupt requested; finishing the current I/O chunk...");
        }
    });

    let code = match run(cli, cancel.as_ref()) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {error:#}");
            2
        }
    };
    std::process::exit(code);
}

fn run(cli: Cli, cancel: &AtomicBool) -> Result<i32> {
    match cli.command {
        Commands::Devices { json } => cmd_devices(json),
        Commands::Health {
            target,
            no_history,
            json,
        } => cmd_health(target.as_deref(), !no_history, json),
        Commands::Flash { target, json } => cmd_flash(target.as_deref(), json),
        Commands::Info {
            target,
            json,
            no_smart,
            no_metadata,
        } => cmd_info(&target, json, !no_smart, !no_metadata),
        Commands::Hex {
            target,
            offset,
            length,
            width,
            find,
            strings,
            find_start,
            find_bytes,
            min_run,
            ignore_case,
            find_limit,
            json,
        } => cmd_hex(
            &target,
            &offset,
            &length,
            width,
            find.as_deref(),
            strings,
            find_start.as_deref(),
            find_bytes.as_deref(),
            min_run,
            ignore_case,
            find_limit,
            json,
            cancel,
        ),
        Commands::Salvage {
            target,
            dest,
            export,
            no_deleted,
            lost_chains,
            orphan_inodes,
            include_overwritten,
            no_verify,
            no_resume,
            plan,
            json,
        } => cmd_salvage(
            &target,
            &dest,
            export,
            !no_deleted,
            lost_chains,
            orphan_inodes,
            include_overwritten,
            !no_verify,
            !no_resume,
            plan,
            json,
            cancel,
        ),
        Commands::Partitions {
            target,
            report,
            json,
        } => cmd_partitions(&target, report, json),
        Commands::Impact {
            target,
            scan,
            image_map,
            salvage_plan,
            no_slow,
            intact,
            report,
            json,
        } => cmd_impact(
            &target,
            scan.as_deref(),
            image_map.as_deref(),
            salvage_plan.as_deref(),
            !no_slow,
            intact,
            report,
            json,
            cancel,
        ),
        Commands::Verify {
            manifest,
            report,
            json,
        } => cmd_verify(&manifest, report, json),
        Commands::Relink {
            target,
            manifest,
            apply,
            i_have_a_backup,
            confirm,
            journal,
            json,
        } => cmd_relink(
            &target,
            &manifest,
            apply,
            i_have_a_backup,
            confirm,
            journal,
            json,
        ),
        Commands::Undo {
            target,
            journal,
            json,
        } => cmd_undo(&target, &journal, json),
        Commands::Evidence {
            target,
            dest,
            scan,
            image_map,
            partitions,
            salvage_plan,
            salvage_manifest,
            impact,
            triage,
            verify,
            smart,
            extra,
            report,
            json,
        } => cmd_evidence(
            &target,
            &dest,
            &scan,
            &image_map,
            &partitions,
            &salvage_plan,
            &salvage_manifest,
            &impact,
            &triage,
            &verify,
            &smart,
            &extra,
            report,
            json,
        ),
        Commands::Image {
            target,
            output,
            map,
            chunk,
            retries,
            retry_delay_ms,
            from_scan,
            overwrite,
            no_resume,
            abort_on_bad,
            rate,
            no_direct,
            dry_run,
            json,
        } => cmd_image(
            &target,
            &output,
            map,
            &chunk,
            retries,
            retry_delay_ms,
            from_scan,
            overwrite,
            !no_resume,
            !abort_on_bad,
            &rate,
            !no_direct,
            dry_run,
            json,
            cancel,
        ),
        Commands::Scan {
            target,
            chunk,
            tiles,
            slow_ms,
            report,
            resume,
            no_direct,
            stop_on_error,
            no_smart,
            json,
        } => cmd_scan(            &target,
            &chunk,
            tiles,
            slow_ms,
            report,
            resume,
            !no_direct,
            stop_on_error,
            !no_smart,
            json,
            cancel,
        ),
        Commands::Check {
            target,
            run,
            repair,
            confirm,
            i_have_a_backup,
            json,
        } => cmd_check(&target, run, repair, confirm, i_have_a_backup, json),
        Commands::Recover {
            target,
            dest,
            types,
            extract,
            min_size,
            max_size,
            salvage_truncated,
            json,
        } => cmd_recover(
            &target,
            &dest,
            &types,
            extract,
            min_size,
            max_size,
            salvage_truncated,
            json,
            cancel,
        ),
        Commands::Selftest => cmd_selftest(cancel),
        Commands::Triage {
            target,
            scan_report,
            scan,
            check,
            no_smart,
            no_history,
            json,
        } => cmd_triage(
            &target,
            scan_report,
            scan,
            check,
            !no_smart,
            !no_history,
            json,
            cancel,
        ),
        Commands::History { target, json } => cmd_history(&target, json),
    }
}

fn cmd_devices(json: bool) -> Result<i32> {
    let targets = device::list_targets().context("enumerating block devices")?;
    if json {
        println!("{}", serde_json::to_string_pretty(&targets)?);
        return Ok(0);
    }
    if targets.is_empty() {
        println!("No block devices found.");
        return Ok(1);
    }
    println!(
        "{:<12} {:<10} {:>10}  {:<10} {:<20} {}",
        "NAME", "TYPE", "SIZE", "FS", "MOUNT", "MODEL"
    );
    for target in &targets {
        println!(
            "{:<12} {:<10} {:>10}  {:<10} {:<20} {}",
            target.name,
            target.kind.label(),
            util::human_bytes(target.size_bytes),
            target.filesystem.as_deref().unwrap_or("-"),
            target
                .mountpoints
                .first()
                .map(String::as_str)
                .unwrap_or("-"),
            target.model.as_deref().unwrap_or("-")
        );
    }
    Ok(0)
}

fn cmd_health(target_path: Option<&str>, record_history: bool, json: bool) -> Result<i32> {
    let targets = match target_path {
        Some(path) => vec![inspect(path)?],
        None => device::physical_targets().context("enumerating physical drives")?,
    };
    if targets.is_empty() {
        if json {
            println!("[]");
        } else {
            println!("No physical drives found.");
        }
        return Ok(1);
    }

    let mut entries = Vec::new();
    for target in &targets {
        let smart_info = smart::read_smart(target);
        let health = smart::assess(&smart_info, target.rotational);
        if record_history && smart_info.available {
            if let Err(error) = history::record(target, &smart_info, &health) {
                eprintln!("note: could not record history for {}: {error}", target.name);
            }
        }
        entries.push((target, smart_info, health));
    }

    if json {
        let value: Vec<_> = entries
            .iter()
            .map(|(target, smart_info, health)| {
                serde_json::json!({
                    "target": target,
                    "smart": smart_info,
                    "health": health,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        if !util::is_root() {
            println!(
                "Note: SMART usually needs root on Linux. Re-run with sudo for real telemetry.\n"
            );
        }
        println!(
            "{:<8} {:<22} {:<9} {:>5} {:>9} {:>6}  {}",
            "NAME", "MEDIA", "GRADE", "SCORE", "USAGE", "TEMP", "SUMMARY"
        );
        for (target, smart_info, health) in &entries {
            let usage = smart_info
                .power_on_hours
                .map(|hours| format!("{:.1}y", hours as f64 / 8760.0))
                .unwrap_or_else(|| "-".to_string());
            let temp = smart_info
                .temperature_c
                .map(|value| format!("{value:.0}C"))
                .unwrap_or_else(|| "-".to_string());
            let score = health
                .score
                .map(|value| value.to_string())
                .unwrap_or_else(|| "-".to_string());
            let media = target.media_type().to_string();
            println!(
                "{:<8} {:<22} {:<9} {:>5} {:>9} {:>6}  {}",
                target.name,
                truncate(&media, 22),
                health.grade.label(),
                score,
                usage,
                temp,
                health.summary
            );
        }

        let mut details = false;
        for (target, smart_info, health) in &entries {
            if !smart_info.available {
                details = true;
                println!(
                    "\n{}: SMART unavailable - {}",
                    target.name,
                    smart_info.error.as_deref().unwrap_or("unknown reason")
                );
            } else if health.grade >= HealthGrade::Warning {
                details = true;
                println!("\n{}:", target.name);
                for reason in &health.reasons {
                    println!("  - {reason}");
                }
            }
        }
        if details {
            println!();
        }
        println!("Usage age is power-on time reported by SMART; calendar age is not exposed.");
    }

    let any_attention = entries
        .iter()
        .any(|(_, _, health)| health.grade >= HealthGrade::Warning);
    Ok(if any_attention { 1 } else { 0 })
}

fn cmd_flash(target_path: Option<&str>, json: bool) -> Result<i32> {
    let targets = match target_path {
        Some(path) => vec![inspect(path)?],
        None => device::physical_targets().context("enumerating physical drives")?,
    };
    if targets.is_empty() {
        if json {
            println!("[]");
        } else {
            println!("No physical drives found.");
        }
        return Ok(1);
    }
    let reports: Vec<FlashHealth> = targets.iter().map(flash::inspect).collect();

    if json {
        println!("{}", serde_json::to_string_pretty(&reports)?);
    } else {
        if reports.iter().any(|report| report.is_flash) && !util::is_root() {
            println!("Note: SMART needs root when the bridge supports it; identity data does not.\n");
        }
        println!(
            "{:<8} {:<9} {:<9} {:<10} {:>7}  {}",
            "NAME", "TRANSPORT", "GRADE", "CARD", "AGE", "SUMMARY"
        );
        for report in &reports {
            let card = report
                .sd
                .as_ref()
                .map(|card| card.product.clone())
                .or_else(|| report.mmc.as_ref().and_then(|mmc| mmc.name.clone()))
                .unwrap_or_else(|| "-".to_string());
            let age = report
                .sd
                .as_ref()
                .and_then(|card| card.age_years)
                .or_else(|| report.mmc.as_ref().and_then(|mmc| mmc.age_years))
                .map(|years| format!("{years:.1}y"))
                .unwrap_or_else(|| "-".to_string());
            println!(
                "{:<8} {:<9} {:<9} {:<10} {:>7}  {}",
                report.target.name,
                report.transport,
                report.health.grade.label(),
                truncate(&card, 10),
                age,
                report.health.summary
            );
        }

        for report in &reports {
            if !report.is_flash {
                continue;
            }
            println!("\n{} ({}, {}):", report.target.name, report.block_device, report.transport);
            println!(
                "  Capacity:     {}",
                util::human_bytes(report.capacity_bytes)
            );
            if let Some(card) = &report.sd {
                println!(
                    "  SD card:      {} {} (serial {:08x}, manufacturer 0x{:02x})",
                    card.oem_id, card.product, card.serial, card.manufacturer_id
                );
                if let Some(date) = &card.manufacture_date {
                    println!("  Manufactured: {date}");
                }
                if let Some(capacity) = card.capacity_bytes {
                    println!("  CSD capacity: {}", util::human_bytes(capacity));
                }
                if card.write_protected == Some(true) {
                    println!("  Write lock:   reported by the card's CSD");
                }
                if let Some(status) = &card.status {
                    if let Some(class) = &status.speed_class {
                        println!("  Speed class:  {class}");
                    }
                    if let Some(grade) = &status.uhs_speed_grade {
                        println!("  UHS grade:    {grade}");
                    }
                    if let Some(video) = &status.video_speed_class {
                        println!("  Video class:  {video}");
                    }
                    if let Some(unit) = status.allocation_unit_bytes {
                        println!("  Alloc unit:   {}", util::human_bytes(unit));
                    }
                }
            }
            if let Some(mmc) = &report.mmc {
                if let Some(name) = &mmc.name {
                    println!("  eMMC:         {name}");
                }
                if let Some(date) = &mmc.manufacture_date {
                    println!("  Manufactured: {date}");
                }
                if let Some(percent) = mmc.life_used_percent {
                    println!("  Life used:    about {percent}%");
                }
                if let Some(eol) = &mmc.pre_eol {
                    println!("  Pre-EOL:      {eol}");
                }
            }
            if let Some(bridge) = &report.usb {
                let speed = bridge
                    .speed_mbps
                    .map(|speed| format!(" at up to {speed} Mb/s"))
                    .unwrap_or_default();
                println!(
                    "  USB bridge:   {}:{} {} ({}{speed})",
                    bridge.vid,
                    bridge.pid,
                    bridge.product.as_deref().unwrap_or("unknown device"),
                    bridge.manufacturer.as_deref().unwrap_or("unknown vendor"),
                );
            }
            if let Some(model) = &report.target.model {
                println!("  Model:        {model}");
            }
            if let Some(serial) = &report.target.serial {
                println!("  Serial:       {serial}");
            }
            if report.smart.available {
                if let Some(used) = report.smart.nvme_percentage_used {
                    println!("  Wear used:    {used}%");
                }
                if let Some(errors) = report.smart.nvme_media_errors {
                    println!("  Media errors: {errors}");
                }
                if let Some(written) = report.smart.total_bytes_written {
                    println!("  Written:      {}", util::human_bytes(written));
                }
            } else {
                println!(
                    "  Wear:         unavailable ({})",
                    report.smart.error.as_deref().unwrap_or("no SMART through this bridge")
                );
            }
            println!("  Age note:     {}", report.health.calendar_age_note);
            for reason in &report.health.reasons {
                println!("  - {reason}");
            }
            for note in &report.notes {
                println!("  · {note}");
            }
        }
    }

    let attention = reports
        .iter()
        .any(|report| report.health.grade >= HealthGrade::Warning);
    Ok(if attention { 1 } else { 0 })
}

fn truncate(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        value.to_string()
    } else {
        let mut result: String = value.chars().take(max_chars.saturating_sub(1)).collect();
        result.push('…');
        result
    }
}

#[allow(clippy::too_many_arguments)]
fn cmd_triage(
    target_path: &str,
    scan_report: Option<PathBuf>,
    do_scan: bool,
    do_check: bool,
    read_smart: bool,
    record_history: bool,
    json: bool,
    cancel: &AtomicBool,
) -> Result<i32> {
    let target = inspect(target_path)?;
    let smart_info = if read_smart {
        Some(smart::read_smart(&target))
    } else {
        None
    };
    let health = smart_info
        .as_ref()
        .map(|info| smart::assess(info, target.rotational));

    let mut scan_facts = None;
    if let Some(path) = scan_report {
        let report = report::load_json::<ScanReport>(&path)
            .with_context(|| format!("loading scan report {}", path.display()))?;
        scan_facts = Some(ScanFacts::from(&report));
    } else if do_scan {
        safety::require_source_access(&target).map_err(|error| anyhow::anyhow!("{error}"))?;
        if !json {
            eprintln!("Running a full read-only surface scan first; this can take a while.");
        }
        let options = ScanOptions {
            chunk_size: 4 * 1024 * 1024,
            tiles: 4096,
            slow_threshold_ms: 750,
            max_retries: 1,
            stop_on_error: false,
            direct_io: true,
            include_smart: false,
        };
        let mut progress = Progress::new(json);
        let report = scan::scan(&target, &options, None, cancel, |snapshot| {
            progress.scan(snapshot);
        })
        .map_err(|error| anyhow::anyhow!("scan failed: {error}"))?;
        progress.finish();
        let path = report::default_report_path("scan", &target.name);
        if let Err(error) = report::write_json(&path, &report) {
            eprintln!("note: could not write scan report: {error}");
        }
        scan_facts = Some(ScanFacts::from(&report));
    }

    let mut check_facts = None;
    if do_check {
        let fs_info = fs::inspect_fs(&target, true);
        match fs_info.check.as_ref() {
            Some(plan) => match fs::run_check(&target, plan, false, None) {
                Ok(outcome) => check_facts = Some(CheckFacts::from(&outcome)),
                Err(error) => eprintln!("note: read-only check could not run: {error}"),
            },
            None => eprintln!("note: no read-only check is available for this filesystem"),
        }
    }

    let mounted_read_write = device::mounted_read_write(&target);
    let result = triage::classify(
        smart_info.as_ref(),
        health.as_ref(),
        scan_facts.clone(),
        check_facts.clone(),
        mounted_read_write,
    );

    let mut trend = None;
    if record_history {
        if let (Some(smart_info), Some(health)) = (&smart_info, &health) {
            if smart_info.available {
                match history::record(&target, smart_info, health) {
                    Ok(value) => trend = Some(value),
                    Err(error) => eprintln!("note: could not record history: {error}"),
                }
            }
        }
    }

    if json {
        let value = serde_json::json!({
            "target": target,
            "smart": smart_info,
            "health": health,
            "scan": scan_facts,
            "check": check_facts,
            "triage": result,
            "trend": trend,
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        println!(
            "Verdict: {}   (confidence: {})",
            result.verdict.label(),
            result.confidence.label()
        );
        println!("{}", result.summary);
        println!("\nScores: hardware {}, software {}, transport {}", result.hardware_score, result.software_score, result.transport_score);
        if !result.evidence.is_empty() {
            println!("\nEvidence:");
            for evidence in &result.evidence {
                let side = match evidence.side {
                    triage::Side::Hardware => "hardware",
                    triage::Side::Software => "software",
                    triage::Side::Transport => "transport",
                    triage::Side::Context => "context",
                };
                if evidence.points > 0 {
                    println!("  [{side} +{}] {}", evidence.points, evidence.detail);
                } else {
                    println!("  [{side}] {}", evidence.detail);
                }
            }
        }
        if !result.notes.is_empty() {
            println!("\nNotes:");
            for note in &result.notes {
                println!("  - {note}");
            }
        }
        if let Some(trend) = &trend {
            print_trend(trend);
        }
        println!("\nRecorded at {}", result.recorded_at);
        let mut hints = Vec::new();
        if scan_facts.is_none() {
            hints.push("--scan for raw-read evidence");
        }
        if !do_check {
            hints.push("--check for filesystem evidence");
        }
        if !hints.is_empty() {
            println!("Re-run with {} to improve confidence.", hints.join(" and "));
        }
    }

    Ok(match result.verdict {
        triage::Verdict::Hardware | triage::Verdict::Software | triage::Verdict::Transport => 1,
        triage::Verdict::Inconclusive => 0,
    })
}

fn cmd_history(target_path: &str, json: bool) -> Result<i32> {
    let target = inspect(target_path)?;
    let samples = history::load(&target.path)
        .with_context(|| format!("loading history for {}", target.path.display()))?;
    let trend = history::trend(&samples);

    if json {
        let value = serde_json::json!({
            "target": target,
            "samples": samples,
            "trend": trend,
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else if samples.is_empty() {
        println!(
            "No history for {}. Run `sectorscope-cli health {}` or `sectorscope-cli triage {}` \
             to start recording.",
            target.path.display(),
            target.path.display(),
            target.path.display()
        );
        return Ok(0);
    } else {
        println!(
            "History for {} ({} sample(s))\n",
            target.path.display(),
            samples.len()
        );
        println!(
            "{:<20} {:<9} {:>5} {:>8} {:>9} {:>9} {:>6} {:>5} {:>7}",
            "WHEN", "GRADE", "SCORE", "PENDING", "REALLOC", "UNCORR", "CRC", "TEMP", "HOURS"
        );
        let start = samples.len().saturating_sub(20);
        for sample in &samples[start..] {
            let value = |value: Option<u64>| {
                value
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "-".to_string())
            };
            println!(
                "{:<20} {:<9} {:>5} {:>8} {:>9} {:>9} {:>6} {:>5} {:>7}",
                sample.recorded_at,
                sample.grade,
                sample
                    .score
                    .map(|score| score.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                value(sample.pending_sectors),
                value(sample.reallocated_sectors),
                value(sample.uncorrectable_sectors),
                value(sample.crc_errors),
                sample
                    .temperature_c
                    .map(|value| format!("{value:.0}"))
                    .unwrap_or_else(|| "-".to_string()),
                value(sample.power_on_hours),
            );
        }
        print_trend(&trend);
    }

    Ok(if trend
        .warnings
        .iter()
        .any(|warning| warning.starts_with("critical"))
    {
        1
    } else {
        0
    })
}

fn print_trend(trend: &history::Trend) {
    if trend.samples < 2 {
        return;
    }
    println!("\nTrend: {} sample(s), {} .. {}", trend.samples, trend.first_at.as_deref().unwrap_or("?"), trend.last_at.as_deref().unwrap_or("?"));
    if trend.deltas.is_empty() {
        println!("  no counter changes recorded");
    } else {
        for delta in &trend.deltas {
            println!(
                "  {}: {} -> {} ({:+})",
                delta.metric, delta.first, delta.last, delta.delta
            );
        }
    }
    if !trend.warnings.is_empty() {
        println!("\nTrend warnings:");
        for warning in &trend.warnings {
            println!("  - {warning}");
        }
    }
}

fn cmd_info(target_path: &str, json: bool, read_smart: bool, metadata: bool) -> Result<i32> {
    let target = inspect(target_path)?;
    let smart_info = if read_smart {
        Some(smart::read_smart(&target))
    } else {
        None
    };
    let health = smart_info
        .as_ref()
        .map(|info| smart::assess(info, target.rotational));
    let fs_info = fs::inspect_fs(&target, metadata);

    if json {
        let value = serde_json::json!({
            "target": target,
            "smart": smart_info,
            "health": health,
            "filesystem": fs_info,
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(0);
    }

    print_target(&target);
    if let Some(info) = &smart_info {
        print_smart(info, health.as_ref());
    }
    print_fs(&fs_info);
    Ok(0)
}

#[allow(clippy::too_many_arguments)]
fn cmd_hex(
    target_path: &str,
    offset_text: &str,
    length_text: &str,
    width: usize,
    find_text: Option<&str>,
    strings: bool,
    find_start_text: Option<&str>,
    find_bytes_text: Option<&str>,
    min_run: usize,
    ignore_case: bool,
    find_limit: usize,
    json: bool,
    cancel: &AtomicBool,
) -> Result<i32> {
    let target = inspect(target_path)?;

    if let Some(needle) = find_text {
        return cmd_hex_find(
            &target,
            needle,
            false,
            find_start_text.unwrap_or(offset_text),
            find_bytes_text,
            min_run,
            ignore_case,
            find_limit,
            json,
            cancel,
        );
    }
    if strings {
        return cmd_hex_find(
            &target,
            "",
            true,
            find_start_text.unwrap_or(offset_text),
            find_bytes_text,
            min_run,
            ignore_case,
            find_limit,
            json,
            cancel,
        );
    }

    let offset = util::parse_size(offset_text).map_err(|error| anyhow::anyhow!(error))?;
    let length = util::parse_size(length_text).map_err(|error| anyhow::anyhow!(error))?;
    if length == 0 {
        bail!("length must be greater than zero");
    }

    let request = HexRequest {
        offset,
        length,
        width,
    };
    let dump = hex::read(&target, &request)
        .with_context(|| format!("reading {}", target.path.display()))?;

    if json {
        println!("{}", serde_json::to_string_pretty(&dump)?);
    } else {
        print_hex_dump(&dump);
    }

    Ok(if dump.error.is_some() { 1 } else { 0 })
}

#[allow(clippy::too_many_arguments)]
fn cmd_hex_find(
    target: &TargetInfo,
    needle: &str,
    force_strings: bool,
    start_text: &str,
    bytes_text: Option<&str>,
    min_run: usize,
    ignore_case: bool,
    limit: usize,
    json: bool,
    cancel: &AtomicBool,
) -> Result<i32> {
    let start = util::parse_size(start_text).map_err(|error| anyhow::anyhow!(error))?;
    let max_bytes = match bytes_text {
        Some(text) => util::parse_size(text).map_err(|error| anyhow::anyhow!(error))?,
        None => hex::DEFAULT_FIND_BYTES,
    };
    let request = FindRequest {
        start,
        max_bytes,
        needle: if force_strings {
            String::new()
        } else {
            needle.to_string()
        },
        min_run,
        ignore_case,
        limit,
    };

    let mut progress = Progress::new(json);
    let report = hex::find(target, &request, cancel, |snapshot| {
        progress.hex_find(snapshot);
    })
    .with_context(|| format!("searching {}", target.path.display()))?;
    progress.finish();

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_find_report(&report);
    }

    Ok(if report.cancelled {
        130
    } else if report.hits.is_empty() {
        4
    } else {
        0
    })
}

fn print_find_report(report: &FindReport) {
    let mode = if report.needle.is_empty() {
        "printable runs".to_string()
    } else {
        format!("{:?}", report.needle)
    };
    println!(
        "Searched {} of {} for {mode}",
        util::human_bytes(report.bytes_scanned),
        util::human_bytes(report.span)
    );
    if report.hits.is_empty() {
        println!("No matches.");
    } else {
        println!("{} match(es):", report.hits.len());
        for hit in &report.hits {
            let text: String = hit
                .text
                .chars()
                .map(|ch| if ch.is_ascii_graphic() || ch == ' ' { ch } else { '.' })
                .take(96)
                .collect();
            println!(
                "  0x{:012x}  {:>6}  {}",
                hit.offset,
                util::human_bytes(hit.length),
                text
            );
        }
    }
    if report.stopped_by_limit {
        println!("note: stopped at the hit limit; narrow the search or raise --find-limit");
    }
    if !report.complete && !report.stopped_by_limit && !report.cancelled {
        println!("note: search span ended before the end of the target");
    }
    for note in &report.notes {
        println!("note: {note}");
    }
    if report.cancelled {
        println!("search cancelled");
    }
}

fn print_hex_dump(dump: &HexDump) {
    let digits = hex_offset_digits(dump.offset + dump.bytes_read);
    for row in &dump.rows {
        println!("{}", format_hex_row(row, dump.width, digits));
    }
    for note in &dump.notes {
        eprintln!("note: {note}");
    }
    if let Some(error) = &dump.error {
        eprintln!(
            "read error after {} byte(s): {error}",
            dump.bytes_read
        );
    } else if dump.truncated {
        eprintln!(
            "note: short window: {} of {} byte(s) available",
            dump.bytes_read, dump.requested
        );
    }
}

fn format_hex_row(row: &HexRow, width: usize, offset_digits: usize) -> String {
    let mut text = format!("{:0offset_digits$x}  ", row.offset);
    for index in 0..width {
        if width >= 8 && index == width / 2 {
            text.push(' ');
        }
        match row.bytes.get(index) {
            Some(byte) => text.push_str(&format!("{byte:02x} ")),
            None => text.push_str("   "),
        }
    }
    text.push(' ');
    text.push_str(&row.ascii);
    text
}

fn hex_offset_digits(max_offset: u64) -> usize {
    let mut needed = 1;
    let mut value = max_offset;
    while value >= 16 {
        value >>= 4;
        needed += 1;
    }
    needed.max(8)
}

fn cmd_partitions(target_path: &str, report_path: Option<PathBuf>, json: bool) -> Result<i32> {
    let target = inspect(target_path)?;
    let report = partition::inspect(&target)
        .with_context(|| format!("reading the partition table of {}", target.path.display()))?;
    if let Some(path) = report_path {
        report::write_json(&path, &report)
            .with_context(|| format!("writing {}", path.display()))?;
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_partition_report(&report);
    }
    Ok(0)
}

fn print_partition_report(report: &partition::PartitionReport) {
    println!(
        "Partition table: {} ({} logical sector)",
        report.scheme.label(),
        util::human_bytes(report.sector_size)
    );
    println!("  Source:      {}", report.target.path.display());
    if let Some(mbr) = &report.mbr {
        println!(
            "  MBR:         signature {}, protective {}, {} logical partition(s)",
            if mbr.signature_ok { "ok" } else { "missing" },
            if mbr.protective { "yes" } else { "no" },
            mbr.logical_partitions
        );
    }
    if let Some(gpt) = &report.gpt {
        println!(
            "  GPT:         primary {}, backup {}, entries {}/{} ({} B each)",
            if gpt.primary_valid { "ok" } else { "invalid" },
            if gpt.backup_valid { "ok" } else { "invalid" },
            gpt.entries_count.min(partition::MAX_GPT_ENTRIES as u32),
            gpt.entries_count,
            gpt.entry_size
        );
        println!(
            "  Header CRC:  {}  entries CRC: {}",
            if gpt.header_crc_ok { "ok" } else { "MISMATCH" },
            if gpt.entries_crc_ok { "ok" } else { "MISMATCH" }
        );
        println!("  Disk GUID:   {}", gpt.disk_guid);
        if gpt.used_backup {
            println!("  note: the backup GPT header was used");
        }
    }
    println!();
    if report.entries.is_empty() {
        println!("No partitions declared.");
    } else {
        println!(
            "{:<11} {:<22} {:>12} {:>10} {:>10}  {}",
            "SLOT", "TYPE", "START", "SECTORS", "SIZE", "NAME/FLAGS"
        );
        for entry in &report.entries {
            let mut extra = entry.name.clone().unwrap_or_default();
            if !entry.flags.is_empty() {
                if !extra.is_empty() {
                    extra.push(' ');
                }
                extra.push('[');
                extra.push_str(&entry.flags.join(","));
                extra.push(']');
            }
            println!(
                "{:<11} {:<22} {:>12} {:>10} {:>10}  {}",
                entry.slot,
                entry.type_label,
                entry.start_lba,
                entry.sectors,
                util::human_bytes(entry.length),
                extra
            );
        }
    }
    if !report.gaps.is_empty() {
        println!();
        println!("Gaps (>= 1 MiB, first {}):", report.gaps.len());
        for gap in &report.gaps {
            println!(
                "  0x{:012x}  {}",
                gap.offset,
                util::human_bytes(gap.length)
            );
        }
    }
    for warning in &report.warnings {
        println!("warning: {warning}");
    }
    for note in &report.notes {
        println!("note: {note}");
    }
}

#[allow(clippy::too_many_arguments)]
fn cmd_impact(
    target_path: &str,
    scan_path: Option<&Path>,
    image_map_path: Option<&Path>,
    salvage_plan_path: Option<&Path>,
    include_slow: bool,
    include_intact: bool,
    report_path: Option<PathBuf>,
    json: bool,
    cancel: &AtomicBool,
) -> Result<i32> {
    if scan_path.is_none() && image_map_path.is_none() {
        bail!("supply --scan FILE and/or --image-map FILE so there are ranges to map");
    }
    let target = inspect(target_path)?;
    safety::require_source_access(&target).map_err(|error| anyhow::anyhow!("{error}"))?;

    let mut spans: Vec<MediaSpan> = Vec::new();
    let mut sources = Vec::new();
    if let Some(path) = scan_path {
        let scan: ScanReport = report::load_json(path)
            .with_context(|| format!("reading scan report {}", path.display()))?;
        if scan.target.path != target.path {
            eprintln!(
                "warning: scan report is for {}, but the target is {}",
                scan.target.path.display(),
                target.path.display()
            );
        }
        spans.extend(impact::spans_from_scan(&scan, include_slow));
        sources.push(format!("scan {}", path.display()));
    }
    if let Some(path) = image_map_path {
        let map: image::ImageMap = report::load_json(path)
            .with_context(|| format!("reading image map {}", path.display()))?;
        if map.source.path != target.path {
            eprintln!(
                "warning: image map is for {}, but the target is {}",
                map.source.path.display(),
                target.path.display()
            );
        }
        spans.extend(impact::spans_from_image_map(&map));
        sources.push(format!("image map {}", path.display()));
    }
    spans.sort_by_key(|span| span.offset);

    let plan = if let Some(path) = salvage_plan_path {
        report::load_json::<fat::SalvagePlan>(path)
            .with_context(|| format!("reading salvage plan {}", path.display()))?
    } else {
        let options = SalvageOptions {
            destination: PathBuf::from("."),
            ..Default::default()
        };
        let mut progress = Progress::new(json);
        let plan = salvage::plan(&target, &options, cancel, |snapshot| progress.salvage(snapshot));
        progress.finish();
        match plan {
            Ok(plan) => plan,
            Err(error) => match error.unsupported() {
                Some(message) => bail!(
                    "{message}. Pass --salvage-plan FILE for a saved plan, or image the source and \
                     use a filesystem-specific tool."
                ),
                None => {
                    return Err(anyhow::anyhow!(
                        "building the salvage plan failed: {error}"
                    ))
                }
            },
        }
    };
    if plan.target.path != target.path {
        eprintln!(
            "warning: salvage plan is for {}, but the target is {}",
            plan.target.path.display(),
            target.path.display()
        );
    }

    let options = ImpactOptions {
        include_slow,
        include_intact,
    };
    let report = impact::from_plan(&plan, &spans, &options);
    if let Some(path) = report_path {
        report::write_json(&path, &report)
            .with_context(|| format!("writing {}", path.display()))?;
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_impact_report(&report, &sources);
    }
    Ok(if report.bad_files > 0 { 1 } else { 0 })
}

fn cmd_verify(manifest: &Path, report_path: Option<PathBuf>, json: bool) -> Result<i32> {
    let verification = fat::verify_export(manifest)
        .with_context(|| format!("verifying export {}", manifest.display()))?;
    if let Some(path) = report_path {
        report::write_json(&path, &verification)
            .with_context(|| format!("writing {}", path.display()))?;
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&verification)?);
    } else {
        println!("Export verification");
        println!("  Manifest:    {}", verification.manifest_path.display());
        println!("  Source:      {}", verification.source_target.path.display());
        println!(
            "  Checked:     {} file(s), {}",
            verification.checked,
            util::human_bytes(verification.total_bytes)
        );
        println!(
            "  Result:      {} ok, {} mismatch, {} missing, {} failed, {} skipped",
            verification.ok,
            verification.mismatched,
            verification.missing,
            verification.failed,
            verification.skipped
        );
        println!();
        if verification.files.is_empty() {
            println!("The manifest lists no files.");
        } else {
            for file in &verification.files {
                if file.status == fat::VerifyStatus::Ok {
                    continue;
                }
                println!(
                    "{:<10} {:<9} {}",
                    file.status.label(),
                    util::human_bytes(file.expected_size),
                    file.path
                );
                if let Some(detail) = &file.detail {
                    println!("           {detail}");
                }
            }
            if verification.healthy() {
                println!("Every exported file matches its manifest.");
            }
        }
        for note in &verification.notes {
            println!("note: {note}");
        }
    }
    Ok(if verification.healthy() { 0 } else { 1 })
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_arguments)]
fn cmd_relink(
    target_path: &str,
    manifest: &Path,
    apply: bool,
    backup_ack: bool,
    confirm: Option<String>,
    journal: Option<PathBuf>,
    json: bool,
) -> Result<i32> {
    let target = inspect(target_path)?;
    let prepared = relink::prepare(&target, manifest, journal.as_deref())
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let plan = &prepared.plan;

    if json && !apply {
        println!("{}", serde_json::to_string_pretty(plan)?);
        return Ok(if plan.entries.is_empty() { 1 } else { 0 });
    }

    if !json {
        println!(
            "Re-link plan{}",
            if apply { "" } else { " (dry run)" }
        );
        println!("  Source:      {}", target.path.display());
        println!("  Manifest:    {}", manifest.display());
        println!(
            "  Filesystem:  {}, {} clusters of {} bytes",
            plan.filesystem.kind.label(),
            plan.filesystem.cluster_count,
            plan.filesystem.cluster_size
        );
        println!("  Candidates:  {}", plan.entries.len());
        if !plan.entries.is_empty() {
            println!("\n{:<12} {:>10}  {:>8}  {:>10}  {}", "NEW NAME", "SIZE", "CLUSTERS", "SLOT", "STATE");
            for entry in &plan.entries {
                let clusters: u64 = entry.runs.iter().map(|run| run.count as u64).sum();
                println!(
                    "{:<12} {:>10}  {:>8}  {:>10}  {}",
                    entry.new_name,
                    util::human_bytes(entry.size),
                    clusters,
                    entry.directory_offset,
                    entry.state.label()
                );
            }
        }
        println!(
            "\n  Writes:      {} ({})",
            plan.writes.len(),
            util::human_bytes(plan.writes.iter().map(|write| write.length).sum())
        );
        println!("  Journal:     {}", plan.journal_path.display());
        for blocker in &plan.blockers {
            println!("blocker: {blocker}");
        }
        for warning in &plan.warnings {
            println!("warning: {warning}");
        }
        for note in &plan.notes {
            println!("note: {note}");
        }
    }

    if !apply {
        if !json {
            println!("\nDry run: no bytes were written.");
            println!("Apply only with --apply --i-have-a-backup --confirm \"REPAIR <device>\".");
        }
        return Ok(if plan.entries.is_empty() { 1 } else { 0 });
    }

    let report = relink::apply(
        &target,
        &prepared,
        &relink::ApplyOptions {
            backup_ack,
            confirmation: confirm.unwrap_or_default(),
        },
    )
    .map_err(|error| anyhow::anyhow!("{error}"))?;

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("\nRe-link applied");
        println!("  Files re-linked: {}", report.files_relinked);
        println!(
            "  Writes:         {} ({} verified), {}",
            report.writes,
            report.verified_writes,
            util::human_bytes(report.bytes_written)
        );
        println!("  Journal:        {}", report.journal_path.display());
        for note in &report.notes {
            println!("note: {note}");
        }
        println!(
            "\nUndo with: sectorscope-cli undo {} --journal {}",
            target.path.display(),
            report.journal_path.display()
        );
    }
    Ok(0)
}

fn cmd_undo(target_path: &str, journal: &Path, json: bool) -> Result<i32> {
    let target = inspect(target_path)?;
    let report =
        relink::undo(&target, journal).map_err(|error| anyhow::anyhow!("{error}"))?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("Undo complete");
        println!("  Target:    {}", report.target.path.display());
        println!("  Journal:   {}", report.journal_path.display());
        println!("  Sectors:   {}", report.sectors);
        println!("  Restored:  {}", util::human_bytes(report.bytes_written));
        for note in &report.notes {
            println!("note: {note}");
        }
    }
    Ok(0)
}

fn cmd_evidence(
    target_path: &str,
    destination: &Path,
    scan: &[PathBuf],
    image_map: &[PathBuf],
    partitions: &[PathBuf],
    salvage_plan: &[PathBuf],
    salvage_manifest: &[PathBuf],
    impact: &[PathBuf],
    triage: &[PathBuf],
    verify: &[PathBuf],
    smart: &[PathBuf],
    extra: &[PathBuf],
    report_path: Option<PathBuf>,
    json: bool,
) -> Result<i32> {
    let target = inspect(target_path)?;
    let mut sources = Vec::new();
    let groups: &[(EvidenceKind, &[PathBuf])] = &[
        (EvidenceKind::Scan, scan),
        (EvidenceKind::ImageMap, image_map),
        (EvidenceKind::Partition, partitions),
        (EvidenceKind::SalvagePlan, salvage_plan),
        (EvidenceKind::SalvageManifest, salvage_manifest),
        (EvidenceKind::Impact, impact),
        (EvidenceKind::Triage, triage),
        (EvidenceKind::Verify, verify),
        (EvidenceKind::Smart, smart),
        (EvidenceKind::Other, extra),
    ];
    for (kind, paths) in groups {
        for path in *paths {
            sources.push(EvidenceSource::new(*kind, path.as_path()));
        }
    }
    if sources.is_empty() {
        bail!(
            "nothing to collect: pass at least one --scan, --image-map, --partitions, \
             --salvage-plan, --salvage-manifest, --impact, --triage, --verify, --smart or --extra"
        );
    }
    let bundle = evidence::collect(&target, destination, &sources)
        .with_context(|| format!("collecting evidence into {}", destination.display()))?;
    if let Some(path) = report_path {
        report::write_json(&path, &bundle)
            .with_context(|| format!("writing {}", path.display()))?;
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&bundle)?);
    } else {
        println!("Evidence bundle");
        println!("  Destination: {}", bundle.destination.display());
        println!("  Source:      {}", bundle.target.path.display());
        println!(
            "  Artifacts:   {} ({})",
            bundle.entries.len(),
            util::human_bytes(bundle.total_bytes)
        );
        for entry in &bundle.entries {
            println!(
                "  {:<22} {:<10} {:>10}  {:08x}  {}",
                entry.name,
                entry.kind.label(),
                util::human_bytes(entry.bytes),
                entry.crc32,
                entry.label
            );
        }
        println!("  Index:       {}", bundle.index_path().display());
        println!("  README:      {}", bundle.readme_path().display());
        for warning in &bundle.warnings {
            println!("warning: {warning}");
        }
    }
    Ok(if bundle.warnings.is_empty() { 0 } else { 1 })
}

fn print_impact_report(report: &impact::ImpactReport, sources: &[String]) {
    println!("Media impact on files");
    println!("  Source:      {}", report.source.path.display());
    println!("  Filesystem:  {}", report.filesystem);
    println!("  Evidence:    {}", sources.join(", "));
    println!(
        "  Bad ranges:  {} in {} file(s), {} unassigned",
        util::human_bytes(report.bad_bytes),
        report.bad_files,
        util::human_bytes(report.unassigned_bad_bytes)
    );
    if report.options.include_slow {
        println!(
            "  Slow ranges: {} in {} file(s), {} unassigned",
            util::human_bytes(report.slow_bytes),
            report.slow_files,
            util::human_bytes(report.unassigned_slow_bytes)
        );
    }
    println!();
    if report.files.is_empty() {
        println!("No file is touched by a bad range.");
    } else {
        println!(
            "{:<10} {:<7} {:>10} {:>10} {:>10}  {}",
            "STATE", "KIND", "BAD", "SLOW", "SIZE", "PATH"
        );
        for file in report.files.iter().take(200) {
            println!(
                "{:<10} {:<7} {:>10} {:>10} {:>10}  {}",
                file.state.label(),
                file.kind.label(),
                util::human_bytes(file.bad_bytes),
                util::human_bytes(file.slow_bytes),
                util::human_bytes(file.declared_size),
                file.path
            );
        }
        if report.files.len() > 200 {
            println!("  … {} more; use --json for the full list", report.files.len() - 200);
        }
    }
    for note in &report.notes {
        println!("note: {note}");
    }
}

#[allow(clippy::too_many_arguments)]
fn cmd_salvage(
    target_path: &str,
    destination: &Path,
    do_export: bool,
    include_deleted: bool,
    lost_chains: bool,
    orphan_inodes: bool,
    include_overwritten: bool,
    verify: bool,
    resume: bool,
    plan_path: Option<PathBuf>,
    json: bool,
    cancel: &AtomicBool,
) -> Result<i32> {
    let target = inspect(target_path)?;
    safety::require_source_access(&target).map_err(|error| anyhow::anyhow!("{error}"))?;
    let options = SalvageOptions {
        destination: destination.to_path_buf(),
        include_deleted,
        lost_chains,
        include_overwritten,
        verify,
        resume,
        orphan_inodes,
    };

    let mut progress = Progress::new(json);
    let plan = match salvage::plan(&target, &options, cancel, |snapshot| progress.salvage(snapshot)) {
        Ok(plan) => plan,
        Err(error) => {
            progress.finish();
            match error.unsupported() {
                Some(message) => bail!(
                    "{message}. Salvage currently handles FAT12/16/32, exFAT, ext2/3/4 and NTFS; \
                     image the source first, then use a filesystem-specific tool for other formats."
                ),
                None => return Err(anyhow::anyhow!("salvage planning failed: {error}")),
            }
        }
    };
    progress.finish();

    if plan.cancelled {
        if !json {
            eprintln!("planning was cancelled");
        }
        return Ok(130);
    }
    if let Some(path) = plan_path {
        report::write_json(&path, &plan)
            .with_context(|| format!("writing plan {}", path.display()))?;
        if !json {
            println!("Plan saved to {}", path.display());
        }
    }
    if json && !do_export {
        println!("{}", serde_json::to_string_pretty(&plan)?);
        return Ok(if plan.space.sufficient { 0 } else { 3 });
    }

    if !json {
        println!("Salvage plan");
        println!("  Source:      {}", target.path.display());
        println!(
            "  Filesystem:  {}, {} {} of {} bytes",
            plan.fat.kind.label(),
            plan.fat.cluster_count,
            if matches!(plan.fat.kind, FatKind::Ext4 | FatKind::HfsPlus) {
                "blocks"
            } else {
                "clusters"
            },
            plan.fat.cluster_size
        );
        if let Some(label) = &plan.fat.volume_label {
            println!("  Label:       {label}");
        }
        println!(
            "  Entries:     {} file(s) — {} live, {} deleted, {} lost",
            plan.totals.files,
            plan.totals.live_files,
            plan.totals.deleted_files,
            plan.totals.lost_chains
        );
        println!(
            "  State:       {} ready, {} partial, {} overwritten, {} empty",
            plan.totals.ready,
            plan.totals.partial,
            plan.totals.overwritten,
            plan.totals.empty
        );
        println!(
            "  Recoverable: {} of {} declared bytes",
            util::human_bytes(plan.totals.recoverable_bytes),
            util::human_bytes(
                plan.totals.live_bytes + plan.totals.deleted_bytes + plan.totals.lost_bytes
            )
        );
        println!();
        print_space_estimate(&plan.space);
        println!();
        println!(
            "{:<11} {:<7} {:>10}  {}",
            "STATE", "KIND", "SIZE", "PATH"
        );
        for entry in plan.entries.iter().take(60) {
            println!(
                "{:<11} {:<7} {:>10}  {}{}",
                entry.state.label(),
                entry.kind.label(),
                util::human_bytes(entry.size),
                entry.path,
                if entry.state == EntryState::Partial {
                    format!("  ({} recoverable)", util::human_bytes(entry.recoverable_size))
                } else {
                    String::new()
                }
            );
        }
        if plan.entries.len() > 60 {
            println!(
                "  … {} more; use --json for the complete plan",
                plan.entries.len() - 60
            );
        }
        for warning in plan.warnings.iter().take(10) {
            println!("warning: {warning}");
        }
        if plan.warnings.len() > 10 {
            println!("  … {} more warning(s)", plan.warnings.len() - 10);
        }
    }

    if !plan.space.sufficient {
        if !json {
            eprintln!();
            eprintln!(
                "Refusing to export: the destination is {} short. Nothing was written.",
                util::human_bytes(plan.space.shortfall)
            );
        }
        return Ok(3);
    }
    if !do_export {
        if !json {
            println!();
            println!(
                "Plan only. Re-run with --export to write the tree into {}.",
                destination.display()
            );
        }
        return Ok(0);
    }

    std::fs::create_dir_all(destination)
        .with_context(|| format!("creating destination {}", destination.display()))?;
    let mut progress = Progress::new(json);
    let result = fat::export(&target, &plan, cancel, |snapshot| progress.salvage(snapshot));
    progress.finish();

    match result {
        Ok(report) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!();
                println!("Export");
                println!("  Tree:        {}", report.tree_path.display());
                println!("  Manifest:    {}", report.manifest_path.display());
                println!(
                    "  Written:     {} in {} file(s), {} directory(ies)",
                    util::human_bytes(report.bytes_written),
                    report.files.iter().filter(|file| !file.skipped).count(),
                    report.directories_created
                );
                println!(
                    "  Verified:    {} of {}",
                    report.verified,
                    report.files.iter().filter(|file| !file.skipped).count()
                );
                println!("  Failures:    {}", report.failures);
                println!("  Skipped:     {}", report.skipped);
                for note in &report.notes {
                    println!("note: {note}");
                }
                println!();
                println!(
                    "Next: inspect {} and verify a sample before deleting the source.",
                    destination.display()
                );
            }
            Ok(if report.cancelled {
                130
            } else if report.failures > 0 {
                1
            } else {
                0
            })
        }
        Err(fat::FatError::InsufficientSpace {
            required,
            available,
        }) => {
            if !json {
                eprintln!(
                    "Refusing to export: need {required}, only {available} available. Nothing was written."
                );
            }
            Ok(3)
        }
        Err(error) => Err(anyhow::anyhow!("salvage export failed: {error}")),
    }
}

fn print_space_estimate(estimate: &sectorscope_core::space::SpaceEstimate) {
    println!("Space preflight");
    println!(
        "  Needed:      {}  (+ {} safety margin)",
        util::human_bytes(estimate.required),
        util::human_bytes(
            estimate
                .breakdown
                .iter()
                .find(|line| line.label.starts_with("safety margin"))
                .map(|line| line.bytes)
                .unwrap_or(0)
        )
    );
    match estimate.available {
        Some(available) => println!("  Available:   {}", util::human_bytes(available)),
        None => println!("  Available:   unknown (free-space query failed)"),
    }
    if estimate.shortfall > 0 {
        println!("  Shortfall:   {}", util::human_bytes(estimate.shortfall));
    }
    for line in &estimate.breakdown {
        match &line.detail {
            Some(detail) => println!(
                "    {:<22} {:>10}  ({detail})",
                line.label,
                util::human_bytes(line.bytes)
            ),
            None => println!("    {:<22} {:>10}", line.label, util::human_bytes(line.bytes)),
        }
    }
    for blocker in &estimate.blockers {
        println!("  blocker: {blocker}");
    }
    for note in &estimate.notes {
        println!("  note: {note}");
    }
}

#[allow(clippy::too_many_arguments)]
fn cmd_image(
    target_path: &str,
    output: &Path,
    map_path: Option<PathBuf>,
    chunk: &str,
    retries: u32,
    retry_delay_ms: u64,
    from_scan: Option<PathBuf>,
    overwrite: bool,
    resume: bool,
    fill_bad: bool,
    rate: &str,
    direct: bool,
    dry_run: bool,
    json: bool,
    cancel: &AtomicBool,
) -> Result<i32> {
    let target = inspect(target_path)?;
    safety::require_source_access(&target).map_err(|error| anyhow::anyhow!("{error}"))?;
    let chunk_size = parse_size(chunk)?;
    let rate_limit_bps = parse_size(rate)?;
    let map_path = map_path.unwrap_or_else(|| image::default_map_path(output));
    let existing_map = image::load_map(&map_path)
        .with_context(|| format!("loading image map {}", map_path.display()))?;

    let mut preskip = Vec::new();
    if let Some(scan_path) = from_scan {
        let scan: ScanReport = report::load_json(&scan_path)
            .with_context(|| format!("loading scan report {}", scan_path.display()))?;
        preskip = scan.bad_ranges.clone();
    }

    let options = ImageOptions {
        chunk_size,
        max_retries: retries,
        retry_delay_ms,
        preskip: preskip.clone(),
        fill_bad,
        rate_limit_bps,
        direct_io: direct,
        resume,
        overwrite,
        sync_every_bytes: 128 * 1024 * 1024,
    };

    let plan = image::preflight(&target, output, existing_map.as_ref())?;
    if json && dry_run {
        println!("{}", serde_json::to_string_pretty(&plan)?);
        return Ok(if plan.sufficient { 0 } else { 3 });
    }
    if !json {
        println!("Image preflight");
        println!("  Source:       {}", target.path.display());
        println!("  Destination:  {}", output.display());
        println!("  Map:          {}", map_path.display());
        println!("  Needed now:   {}", util::human_bytes(plan.required));
        match plan.available {
            Some(available) => println!("  Available:    {}", util::human_bytes(available)),
            None => println!("  Available:    unknown"),
        }
        if plan.shortfall > 0 {
            println!("  Shortfall:    {}", util::human_bytes(plan.shortfall));
        }
        if !preskip.is_empty() {
            println!(
                "  Fast skip:    {} known bad range(s) from the scan report",
                preskip.len()
            );
        }
        for note in &plan.notes {
            println!("  note: {note}");
        }
    }
    if !plan.sufficient {
        if !json {
            eprintln!(
                "refusing to start: the destination needs {} more space. Nothing was written.",
                util::human_bytes(plan.shortfall.max(plan.required.saturating_sub(plan.available.unwrap_or(0))))
            );
        }
        return Ok(3);
    }
    if dry_run {
        if !json {
            println!("Preflight passed; no bytes were written (--dry-run).");
        }
        return Ok(0);
    }

    let mut progress = Progress::new(json);
    let result = image::create(
        &target,
        output,
        &map_path,
        &options,
        existing_map.as_ref(),
        cancel,
        |snapshot| progress.image(snapshot),
    );
    progress.finish();

    match result {
        Ok(map) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&map)?);
            } else {
                println!("Image:        {}", map.destination.display());
                println!("Map:          {}", map_path.display());
                println!(
                    "Copied:       {} this run, {} of {} ({}%)",
                    util::human_bytes(map.bytes_read_this_run),
                    util::human_bytes(map.resume_offset),
                    util::human_bytes(map.total_bytes),
                    map.percent()
                );
                println!(
                    "Bad sectors:  {} range(s), {} zero-filled",
                    map.bad_ranges.len(),
                    util::human_bytes(map.bad_bytes())
                );
                println!("Read errors:  {}", map.error_events);
                if map.bad_ranges_truncated {
                    println!("note: the bad-range list was truncated at 100,000 entries");
                }
                println!(
                    "Status:       {}",
                    if map.completed {
                        "complete"
                    } else if map.cancelled {
                        "cancelled (run again to resume)"
                    } else {
                        "incomplete"
                    }
                );
                for note in &map.notes {
                    println!("note: {note}");
                }
                println!();
                println!(
                    "Next: work from {}, not the original source. \
                     Repair or salvage from the image, then verify the result.",
                    output.display()
                );
            }
            Ok(if map.completed {
                0
            } else if map.cancelled {
                130
            } else {
                1
            })
        }
        Err(image::ImageError::InsufficientSpace {
            required,
            available,
            shortfall,
        }) => {
            if !json {
                eprintln!("refusing to start: need {required}, only {available} available ({shortfall} short)");
            }
            Ok(3)
        }
        Err(error) => Err(anyhow::anyhow!("imaging failed: {error}")),
    }
}

fn cmd_scan(
    target_path: &str,
    chunk: &str,
    tiles: usize,
    slow_ms: u64,
    report_path: Option<PathBuf>,
    resume_path: Option<PathBuf>,
    direct: bool,
    stop_on_error: bool,
    include_smart: bool,
    json: bool,
    cancel: &AtomicBool,
) -> Result<i32> {
    let target = inspect(target_path)?;
    safety::require_source_access(&target).map_err(|error| anyhow::anyhow!("{error}"))?;
    let chunk_size = parse_size(chunk)?;
    let options = ScanOptions {
        chunk_size,
        tiles,
        slow_threshold_ms: slow_ms,
        max_retries: 1,
        stop_on_error,
        direct_io: direct,
        include_smart,
    };
    let resume = match resume_path {
        Some(path) => Some(report::load_json::<ScanReport>(&path).with_context(|| {
            format!("loading resume report {}", path.display())
        })?),
        None => None,
    };
    let report_path = report_path.unwrap_or_else(|| {
        report::default_report_path("scan", &target.name)
    });

    let mut progress = Progress::new(json);
    let result = scan::scan(&target, &options, resume.as_ref(), cancel, |snapshot| {
        progress.scan(snapshot);
    });
    progress.finish();

    let scan_report = match result {
        Ok(report) => report,
        Err(error) => {
            return Err(anyhow::anyhow!("scan failed: {error}"));
        }
    };
    report::write_json(&report_path, &scan_report)
        .with_context(|| format!("writing report {}", report_path.display()))?;

    if let (Some(smart_info), Some(health)) = (&scan_report.smart, &scan_report.health) {
        if smart_info.available {
            if let Err(error) = history::record(&target, smart_info, health) {
                eprintln!("note: could not record history: {error}");
            }
        }
    }

    if json {
        println!("{}", serde_json::to_string_pretty(&scan_report)?);
    } else {
        print_scan_summary(&scan_report, &report_path);
    }

    if scan_report.cancelled {
        Ok(130)
    } else if scan_report.error_events > 0 || scan_report.bad_bytes > 0 {
        Ok(1)
    } else {
        Ok(0)
    }
}

fn cmd_check(
    target_path: &str,
    run: bool,
    repair: bool,
    confirm: Option<String>,
    i_have_a_backup: bool,
    json: bool,
) -> Result<i32> {
    let target = inspect(target_path)?;
    let fs_info = fs::inspect_fs(&target, true);

    if !json {
        print_fs(&fs_info);
    }

    if !run {
        if json {
            println!("{}", serde_json::to_string_pretty(&fs_info)?);
        } else {
            for line in check_dry_run_lines(&fs_info, repair, &target.path) {
                println!("{line}");
            }
        }
        return Ok(0);
    }

    let plan = if repair {
        fs_info.repair.as_ref()
    } else {
        fs_info.check.as_ref()
    }
    .ok_or_else(|| {
        anyhow::anyhow!(
            "no {} plan for filesystem {}",
            if repair { "repair" } else { "read-only check" },
            fs_info.fstype.as_deref().unwrap_or("unknown")
        )
    })?;

    let authority = if repair {
        Some(RepairAuthority {
            confirmation: confirm.unwrap_or_default(),
            acknowledge_backup: i_have_a_backup,
        })
    } else {
        None
    };

    let outcome = fs::run_check(&target, plan, repair, authority.as_ref())
        .map_err(|error| anyhow::anyhow!("{error}"))?;

    if json {
        let value = serde_json::json!({
            "filesystem": fs_info,
            "outcome": outcome,
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        println!("\nCommand: {}", outcome.command);
        println!(
            "Result: {} ({}) in {} ms",
            if outcome.success {
                "OK"
            } else {
                "FAILED / NEEDS ATTENTION"
            },
            outcome.interpretation,
            outcome.duration_ms
        );
        if !outcome.stdout.trim().is_empty() {
            println!("\n--- stdout ---\n{}", outcome.stdout.trim_end());
        }
        if !outcome.stderr.trim().is_empty() {
            println!("\n--- stderr ---\n{}", outcome.stderr.trim_end());
        }
    }

    Ok(if outcome.success { 0 } else { 1 })
}

#[allow(clippy::too_many_arguments)]
fn cmd_recover(
    target_path: &str,
    destination: &Path,
    types: &str,
    do_extract: bool,
    min_size: u64,
    max_size: Option<u64>,
    salvage_truncated: bool,
    json: bool,
    cancel: &AtomicBool,
) -> Result<i32> {
    let target = inspect(target_path)?;
    safety::require_source_access(&target).map_err(|error| anyhow::anyhow!("{error}"))?;
    std::fs::create_dir_all(destination)
        .with_context(|| format!("creating destination {}", destination.display()))?;
    let kinds = FileKind::parse_list(types).map_err(|error| anyhow::anyhow!("{error}"))?;
    let mut options = RecoveryOptions::new(kinds, destination.to_path_buf());
    options.min_size = min_size;
    options.max_size_override = max_size;
    options.salvage_truncated = salvage_truncated;

    let mut progress = Progress::new(json);
    let survey = carve::survey(&target, &options, cancel, |snapshot| {
        progress.recovery(snapshot);
    })?;
    progress.finish();

    if !json {
        print_survey(&survey.report);
    }

    if !do_extract {
        if json {
            println!("{}", serde_json::to_string_pretty(&survey.report)?);
        } else {
            println!("\nSurvey only. Add --extract to write the recoverable files.");
        }
        return Ok(0);
    }

    let mut progress = Progress::new(json);
    let recovery_report = carve::extract(&target, &survey.candidates, &options, cancel, |snapshot| {
        progress.recovery(snapshot);
    })?;
    progress.finish();

    if json {
        let value = serde_json::json!({
            "survey": survey.report,
            "recovery": recovery_report,
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        println!(
            "\nRecovered {} file(s), {} written. {} failure(s).",
            recovery_report.files.len(),
            util::human_bytes(recovery_report.bytes_written),
            recovery_report.failures.len()
        );
        for file in recovery_report.files.iter().take(20) {
            println!(
                "  {}  {:>10}  {}",
                file.path.display(),
                util::human_bytes(file.size),
                if file.complete { "" } else { "(truncated)" }
            );
        }
        if recovery_report.files.len() > 20 {
            println!("  ... and {} more", recovery_report.files.len() - 20);
        }
        for failure in recovery_report.failures.iter().take(10) {
            println!(
                "  FAILED {} at {}: {}",
                failure.candidate.kind.slug(),
                util::human_bytes(failure.candidate.offset),
                failure.error
            );
        }
        println!("Manifest: {}", recovery_report.manifest_path.display());
    }

    Ok(if recovery_report.failures.is_empty() {
        0
    } else {
        1
    })
}

fn cmd_selftest(cancel: &AtomicBool) -> Result<i32> {
    let dir = std::env::temp_dir().join(format!("sectorscope-selftest-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let source_path = dir.join("selftest.img");
    let mut source = std::fs::File::create(&source_path)?;
    use std::io::Write as _;
    source.write_all(&vec![0u8; 4096])?;
    let mut png = Vec::new();
    png.extend_from_slice(b"\x89PNG\r\n\x1A\n");
    png.extend_from_slice(&[0, 0, 0, 13]);
    png.extend_from_slice(b"IHDR");
    png.extend_from_slice(&[0; 13]);
    png.extend_from_slice(&vec![0u8; 600]);
    png.extend_from_slice(b"\x00\x00\x00\x00IEND\xAE\x42\x60\x82");
    source.write_all(&png)?;
    source.write_all(&vec![0u8; 4096])?;
    source.flush()?;
    drop(source);

    let target = device::inspect_target(&source_path)?;
    println!("Selftest image: {} ({})", source_path.display(), util::human_bytes(target.size_bytes));

    let scan_options = ScanOptions {
        chunk_size: 64 * 1024,
        tiles: 64,
        slow_threshold_ms: 1000,
        max_retries: 0,
        stop_on_error: false,
        direct_io: false,
        include_smart: false,
    };
    let scan_report = scan::scan(&target, &scan_options, None, cancel, |_| {})?;
    if !scan_report.completed || scan_report.error_events != 0 {
        bail!("scan selftest failed");
    }
    println!(
        "Scan OK: {} read, {} errors",
        util::human_bytes(scan_report.bytes_read),
        scan_report.error_events
    );

    let dest = dir.join("recovered");
    std::fs::create_dir_all(&dest)?;
    let options = RecoveryOptions::new(vec![FileKind::Png], dest.clone());
    let survey = carve::survey(&target, &options, cancel, |_| {})?;
    if survey.report.complete_candidates != 1 {
        bail!(
            "carve selftest expected 1 PNG candidate, found {}",
            survey.report.complete_candidates
        );
    }
    println!(
        "Survey OK: {} complete candidate(s), estimated payload {}",
        survey.report.complete_candidates,
        util::human_bytes(survey.report.complete_bytes)
    );

    let recovery = carve::extract(&target, &survey.candidates, &options, cancel, |_| {})?;
    if recovery.files.len() != 1 || !recovery.files[0].path.exists() {
        bail!("extract selftest failed");
    }
    println!(
        "Extract OK: {} ({}), manifest {}",
        recovery.files[0].path.display(),
        util::human_bytes(recovery.files[0].size),
        recovery.manifest_path.display()
    );
    println!("Selftest passed.");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(0)
}

fn inspect(path: &str) -> Result<TargetInfo> {
    device::inspect_target(Path::new(path)).with_context(|| format!("inspecting {path}"))
}

fn print_target(target: &TargetInfo) {
    println!("Target");
    println!("  Path:            {}", target.path.display());
    println!("  Type:            {}", target.kind.label());
    println!(
        "  Size:            {} ({} bytes)",
        util::human_bytes(target.size_bytes),
        target.size_bytes
    );
    println!("  Model:           {}", target.model.as_deref().unwrap_or("-"));
    println!("  Vendor:          {}", target.vendor.as_deref().unwrap_or("-"));
    println!("  Serial:          {}", target.serial.as_deref().unwrap_or("-"));
    println!("  Firmware:        {}", target.firmware.as_deref().unwrap_or("-"));
    println!("  Transport:       {}", target.transport.as_deref().unwrap_or("-"));
    println!(
        "  Media:           {} / removable={}",
        target.media_type(),
        target.removable
    );
    println!(
        "  Sector size:     logical={} physical={}",
        target.logical_sector_size,
        target
            .physical_sector_size
            .map(|size| size.to_string())
            .unwrap_or_else(|| "unknown".to_string())
    );
    println!("  Read-only flag:  {}", target.read_only);
    println!(
        "  Filesystem:      {}",
        target.filesystem.as_deref().unwrap_or("-")
    );
    println!("  Label:           {}", target.label.as_deref().unwrap_or("-"));
    println!("  UUID:            {}", target.uuid.as_deref().unwrap_or("-"));
    println!(
        "  Mountpoints:     {}",
        if target.mountpoints.is_empty() {
            "-".to_string()
        } else {
            target.mountpoints.join(", ")
        }
    );
    println!("  Parent disk:     {}", target.parent.as_deref().unwrap_or("-"));
    println!(
        "  Partition table: {}",
        target.partition_table.as_deref().unwrap_or("-")
    );
}

fn print_smart(info: &SmartInfo, health: Option<&HealthAssessment>) {
    println!("\nSMART / health");
    if !info.available {
        println!(
            "  Unavailable: {}",
            info.error.as_deref().unwrap_or("unknown reason")
        );
        return;
    }
    if let Some(health) = health {
        println!(
            "  Grade:           {} (score {})",
            paint_grade(health.grade),
            health
                .score
                .map(|score| score.to_string())
                .unwrap_or_else(|| "-".to_string())
        );
        println!("  Summary:         {}", health.summary);
    }
    println!(
        "  Overall status:  {}",
        match info.smart_passed {
            Some(true) => "PASSED",
            Some(false) => "FAILED",
            None => "unknown",
        }
    );
    if let Some(hours) = info.power_on_hours {
        println!(
            "  Power-on time:   {} h ({:.1} days / {:.2} years of use)",
            hours,
            hours as f64 / 24.0,
            hours as f64 / 8760.0
        );
    }
    if let Some(cycles) = info.power_cycles {
        println!("  Power cycles:    {cycles}");
    }
    if let Some(temp) = info.temperature_c {
        println!("  Temperature:     {temp:.0} C");
    }
    for (label, value) in [
        ("Reallocated", info.reallocated_sectors),
        ("Pending", info.pending_sectors),
        ("Uncorrectable", info.uncorrectable_sectors),
        ("CRC errors", info.crc_errors),
    ] {
        if let Some(value) = value {
            println!("  {label:<16} {value}");
        }
    }
    if let Some(used) = info.nvme_percentage_used {
        println!("  NVMe wear used:  {used}%");
    }
    if let Some(written) = info.total_bytes_written {
        println!("  Total written:   {}", util::human_bytes(written));
    }
    if let Some(health) = health {
        println!("  Age note:        {}", health.calendar_age_note);
        if !health.reasons.is_empty() {
            println!("  Findings:");
            for reason in &health.reasons {
                println!("    - {reason}");
            }
        }
    }
    for note in &info.notes {
        println!("  Note:            {note}");
    }
}

/// Lines printed by `check` without `--run`. Pure so the platform plan
/// previews can be asserted without a device or a subprocess.
fn check_dry_run_lines(info: &fs::FsInfo, repair: bool, target: &Path) -> Vec<String> {
    let plan = if repair {
        info.repair.as_ref()
    } else {
        info.check.as_ref()
    };
    let mut lines = Vec::new();
    match plan {
        Some(plan) => {
            lines.push(format!("Planned command: {}", plan.command_preview));
            if plan.needs_root {
                lines.push("Needs root/administrator privileges.".to_string());
            }
        }
        None => lines.push(
            "No automated check/repair plan exists for this filesystem.".to_string(),
        ),
    }
    lines.push("Dry-run only. Add --run to execute.".to_string());
    if repair {
        lines.push(format!(
            "For repair: --run --repair --i-have-a-backup --confirm 'REPAIR {}'",
            target.display()
        ));
    }
    lines
}

fn print_fs(info: &fs::FsInfo) {
    println!("\nFilesystem");
    println!(
        "  Type:            {}",
        info.fstype.as_deref().unwrap_or("not detected")
    );
    println!("  Label:           {}", info.label.as_deref().unwrap_or("-"));
    println!("  UUID:            {}", info.uuid.as_deref().unwrap_or("-"));
    println!(
        "  Mounted:         {}{}",
        info.mounted,
        if info.mounted_read_write {
            " (read-write)"
        } else {
            ""
        }
    );
    if !info.mountpoints.is_empty() {
        println!("  Mountpoints:     {}", info.mountpoints.join(", "));
    }
    if let Some(created) = &info.metadata.created {
        println!("  Created:         {created}");
    }
    if let Some(checked) = &info.metadata.last_checked {
        println!("  Last checked:    {checked}");
    }
    if let Some(mounted) = &info.metadata.last_mounted {
        println!("  Last mounted:    {mounted}");
    }
    if let Some(count) = info.metadata.mount_count {
        println!("  Mount count:     {count}");
    }
    if let Some(state) = &info.metadata.state {
        println!("  State:           {state}");
    }
    for (key, value) in &info.metadata.details {
        println!("  {key:<16} {value}");
    }
    if let Some(plan) = &info.check {
        println!("\n  Read-only check: {}", plan.command_preview);
        if !plan.available {
            println!(
                "    Tool missing:  install {}",
                plan.install_hint.as_deref().unwrap_or("the required fsck tool")
            );
        }
        if let Some(warning) = &plan.warning {
            println!("    Note:          {warning}");
        }
    } else {
        println!("\n  Read-only check: no safe automated check available for this filesystem");
    }
    if let Some(plan) = &info.repair {
        println!("  Repair:          {}", plan.command_preview);
        if let Some(warning) = &plan.warning {
            println!("    Warning:       {warning}");
        }
    }
    if !info.notes.is_empty() {
        println!("\n  Notes:");
        for note in &info.notes {
            println!("    - {note}");
        }
    }
}

fn print_scan_summary(report: &ScanReport, report_path: &Path) {
    println!("\nScan");
    println!(
        "  Progress:        {:.2}% ({}/{})",
        if report.total_bytes > 0 {
            report.bytes_read as f64 / report.total_bytes as f64 * 100.0
        } else {
            0.0
        },
        util::human_bytes(report.bytes_read),
        util::human_bytes(report.total_bytes)
    );
    println!(
        "  Duration:        {:.1}s ({})",
        report.duration_ms as f64 / 1000.0,
        util::human_rate(report.throughput_bps)
    );
    println!(
        "  Unreadable:      {} range(s), {} ({} error event(s))",
        report.bad_ranges.len(),
        util::human_bytes(report.bad_bytes),
        report.error_events
    );
    println!("  Slow regions:    {}", report.slow_ranges.len());
    println!("  Completed:       {}", report.completed);
    println!("  Direct I/O:      {}", report.direct_io_used);
    if let Some(health) = &report.health {
        println!(
            "  Health:          {} ({})",
            paint_grade(health.grade),
            health.summary
        );
    }
    if !report.notes.is_empty() {
        println!("  Notes:");
        for note in &report.notes {
            println!("    - {note}");
        }
    }
    println!("  Report:          {}", report_path.display());
}

fn print_survey(report: &carve::SurveyReport) {
    println!("\nRecovery survey (read-only)");
    println!(
        "  Target:          {} ({})",
        report.target.path.display(),
        util::human_bytes(report.target.size_bytes)
    );
    println!(
        "  Scanned:         {} in {:.1}s",
        util::human_bytes(report.bytes_scanned),
        report.duration_ms as f64 / 1000.0
    );
    println!(
        "\n  {:<18} {:>10} {:>10} {:>10} {:>12} {:>12}",
        "TYPE", "FOUND", "COMPLETE", "UNCLOSED", "SIZE", "UNCLOSED"
    );
    for stat in &report.per_type {
        println!(
            "  {:<18} {:>10} {:>10} {:>10} {:>12} {:>12}",
            stat.kind.label(),
            stat.candidates,
            stat.complete,
            stat.unclosed,
            util::human_bytes(stat.complete_bytes),
            util::human_bytes(stat.unclosed_bytes)
        );
    }
    println!(
        "\n  Complete payload:              {}",
        util::human_bytes(report.complete_bytes)
    );
    println!(
        "  Required space (complete+5%):  {}",
        util::human_bytes(report.required_bytes)
    );
    println!(
        "  If salvaging truncated files:  {}",
        util::human_bytes(report.required_with_truncated_bytes)
    );
    println!(
        "  Free at destination:           {}",
        report
            .free_bytes
            .map(util::human_bytes)
            .unwrap_or_else(|| "unknown".to_string())
    );
    if let Some(free) = report.free_bytes {
        if free < report.required_bytes {
            println!(
                "  SHORTFALL:                     {}",
                util::human_bytes(report.required_bytes - free)
            );
        }
    }
    if !report.notes.is_empty() {
        println!("\n  Notes:");
        for note in &report.notes {
            println!("    - {note}");
        }
    }
}

fn parse_size(text: &str) -> Result<u64> {
    util::parse_size(text).map_err(|error| anyhow::anyhow!(error))
}

fn paint_grade(grade: HealthGrade) -> String {
    let text = grade.label();
    if !std::io::stderr().is_terminal() {
        return text.to_string();
    }
    let color = match grade {
        HealthGrade::Good => "\x1b[32m",
        HealthGrade::Aging => "\x1b[33m",
        HealthGrade::Warning => "\x1b[35m",
        HealthGrade::Critical => "\x1b[31m",
        HealthGrade::Unknown => "\x1b[90m",
    };
    format!("{color}{text}\x1b[0m")
}

struct Progress {
    tty: bool,
    json: bool,
    json_progress: bool,
    last: Instant,
    last_emit: Instant,
    last_fraction: f32,
    meter: progress::Meter,
    stage: Stage,
}

impl Progress {
    fn new(json: bool) -> Self {
        Self {
            tty: std::io::stderr().is_terminal(),
            json,
            json_progress: JSON_PROGRESS.load(Ordering::Relaxed),
            last: Instant::now() - Duration::from_secs(10),
            last_emit: Instant::now() - Duration::from_secs(10),
            last_fraction: 0.0,
            meter: progress::Meter::new(),
            stage: Stage::Idle,
        }
    }

    fn scan(&mut self, snapshot: &ScanSnapshot) {
        if self.json {
            return;
        }
        if !snapshot.finished
            && self.last.elapsed() < Duration::from_millis(if self.tty { 60 } else { 1500 })
        {
            return;
        }
        self.stage = Stage::Scanning;
        let sample = self.meter.observe(
            Stage::Scanning,
            snapshot.bytes_done,
            Some(snapshot.total_bytes).filter(|total| *total > 0),
        );
        let detail = format!(
            "bad {}  slow {}",
            snapshot.error_events, snapshot.slow_ranges
        );
        self.emit(&sample, snapshot.percent / 100.0, &detail);
        self.last = Instant::now();
    }

    fn recovery(&mut self, snapshot: &carve::RecoverySnapshot) {
        if self.json {
            return;
        }
        if !snapshot.finished
            && self.last.elapsed() < Duration::from_millis(if self.tty { 80 } else { 1500 })
        {
            return;
        }
        let phase = snapshot.phase.to_ascii_lowercase();
        self.stage = if phase.contains("extract") {
            Stage::Exporting
        } else if phase.contains("survey") {
            Stage::Surveying
        } else {
            Stage::Salvaging
        };
        let sample = self.meter.observe(
            self.stage,
            snapshot.bytes_done,
            Some(snapshot.total_bytes).filter(|total| *total > 0),
        );
        let detail = format!(
            "{} candidate(s)  {} file(s)",
            snapshot.candidates_found, snapshot.files_written
        );
        self.emit(&sample, snapshot.percent / 100.0, &detail);
        self.last = Instant::now();
    }

    fn salvage(&mut self, snapshot: &fat::SalvageSnapshot) {
        if self.json {
            return;
        }
        if !snapshot.finished
            && self.last.elapsed() < Duration::from_millis(if self.tty { 80 } else { 1500 })
        {
            return;
        }
        self.stage = if snapshot.phase == "export" {
            Stage::Exporting
        } else {
            Stage::Salvaging
        };
        let detail = match snapshot.phase.as_str() {
            "export" => {
                let path = snapshot.current_path.as_deref().unwrap_or("");
                if path.is_empty() {
                    format!("{} file(s) written", snapshot.files_written)
                } else {
                    format!("writing {}", path.chars().take(48).collect::<String>())
                }
            }
            _ => format!("{} entries found", snapshot.entries_found),
        };
        let sample = snapshot.sample.clone();
        self.emit(&sample, sample.fraction, &detail);
        self.last = Instant::now();
    }

    fn hex_find(&mut self, snapshot: &hex::FindProgress) {
        if self.json {
            return;
        }
        if !snapshot.finished
            && self.last.elapsed() < Duration::from_millis(if self.tty { 80 } else { 1500 })
        {
            return;
        }
        self.stage = Stage::Reading;
        let sample = self.meter.observe(
            Stage::Reading,
            snapshot.bytes_done,
            Some(snapshot.total_bytes).filter(|total| *total > 0),
        );
        let detail = format!("{} match(es)", snapshot.hits);
        let fraction = if snapshot.total_bytes > 0 {
            snapshot.bytes_done as f32 / snapshot.total_bytes as f32
        } else {
            0.0
        };
        self.emit(&sample, fraction, &detail);
        self.last = Instant::now();
    }

    fn image(&mut self, snapshot: &image::ImageSnapshot) {
        if self.json {
            return;
        }
        if !snapshot.finished
            && self.last.elapsed() < Duration::from_millis(if self.tty { 80 } else { 1500 })
        {
            return;
        }
        self.stage = Stage::Imaging;
        let detail = format!(
            "bad {} range(s)  {} error(s)",
            snapshot.bad_ranges, snapshot.error_events
        );
        let sample = snapshot.sample.clone();
        self.emit(&sample, sample.fraction, &detail);
        self.last = Instant::now();
    }

    fn emit(&mut self, sample: &progress::Sample, fraction: f32, detail: &str) {
        let fraction = fraction.clamp(0.0, 1.0);
        // The scan engine emits a final snapshot and the caller a completion
        // snapshot at the same percentage; do not print the bar twice.
        if (fraction - self.last_fraction).abs() < 0.0001
            && self.last_emit.elapsed() < Duration::from_secs(1)
        {
            return;
        }
        self.last_fraction = fraction;
        self.last_emit = Instant::now();
        let percent = fraction * 100.0;

        if self.json_progress {
            let event = serde_json::json!({
                "event": "progress",
                "stage": sample.stage.label().to_ascii_lowercase(),
                "fraction": fraction,
                "percent": percent,
                "bytes_done": sample.bytes_done,
                "bytes_total": sample.bytes_total,
                "rate_bps": sample.rate_bps,
                "eta_seconds": sample.eta_seconds,
                "elapsed_seconds": sample.elapsed_seconds,
                "stalled": sample.stalled,
                "indeterminate": sample.indeterminate,
                "detail": detail,
            });
            eprintln!("{event}");
            let _ = std::io::stderr().flush();
            return;
        }

        if self.tty {
            let width = 28usize;
            let filled = ((fraction * width as f32).round() as usize).min(width);
            let bar = format!(
                "{}{}",
                "█".repeat(filled),
                "░".repeat(width.saturating_sub(filled))
            );
            let total = sample
                .bytes_total
                .map(util::human_bytes)
                .unwrap_or_else(|| "?".to_string());
            let stalled = if sample.stalled { "  STALLED" } else { "" };
            eprint!(
                "\r{:<9} [{bar}] {percent:6.2}%  {}/{total}  {}/s  ETA {}{stalled}  {detail}",
                sample.stage.label(),
                util::human_bytes(sample.bytes_done),
                util::human_bytes(sample.rate_bps.max(0.0) as u64),
                sample.eta_label(),
            );
        } else {
            let stalled = if sample.stalled { "  STALLED" } else { "" };
            eprintln!(
                "{}: {percent:6.2}%  {} / {}  {}/s  ETA {}{stalled}  {detail}",
                sample.stage.label(),
                util::human_bytes(sample.bytes_done),
                sample
                    .bytes_total
                    .map(util::human_bytes)
                    .unwrap_or_else(|| "?".to_string()),
                util::human_bytes(sample.rate_bps.max(0.0) as u64),
                sample.eta_label(),
            );
        }
        let _ = std::io::stderr().flush();
    }

    fn finish(&mut self) {
        if !self.json && self.tty {
            eprintln!();
        }
        self.stage = Stage::Idle;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(preview: &str, read_only: bool) -> fs::CheckPlan {
        fs::CheckPlan {
            tool: Some(PathBuf::from(preview.split_whitespace().next().unwrap())),
            args: Vec::new(),
            read_only,
            available: true,
            needs_root: true,
            command_preview: preview.to_string(),
            install_hint: None,
            warning: None,
            notes: Vec::new(),
        }
    }

    fn info(check: fs::CheckPlan, repair: fs::CheckPlan) -> fs::FsInfo {
        fs::FsInfo {
            fstype: Some("ntfs".to_string()),
            label: None,
            uuid: None,
            mountpoints: vec!["C:\\".to_string()],
            mounted: false,
            mounted_read_write: false,
            check: Some(check),
            repair: Some(repair),
            metadata: fs::FsMetadata::default(),
            notes: Vec::new(),
        }
    }

    #[test]
    fn dry_run_previews_platform_plans_without_running_anything() {
        let windows = info(
            plan("chkdsk.exe C:", true),
            plan("chkdsk.exe C: /f", false),
        );
        let lines = check_dry_run_lines(&windows, false, Path::new("C:"));
        assert_eq!(lines[0], "Planned command: chkdsk.exe C:");
        assert!(lines
            .iter()
            .any(|line| line == "Dry-run only. Add --run to execute."));
        assert!(!lines.iter().any(|line| line.contains("--repair")));

        let macos = info(
            plan("fsck_hfs -n /dev/disk2s1", true),
            plan("fsck_hfs -f -y /dev/disk2s1", false),
        );
        let lines = check_dry_run_lines(&macos, true, Path::new("/dev/rdisk2s1"));
        assert_eq!(lines[0], "Planned command: fsck_hfs -f -y /dev/disk2s1");
        assert!(lines
            .iter()
            .any(|line| line.contains("REPAIR /dev/rdisk2s1")));
    }
}
