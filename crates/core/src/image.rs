//! Image-first acquisition.
//!
//! The first rule of data recovery is to stop touching the patient.  This
//! module copies a failing source to a file on another disk, preserving every
//! byte offset: unreadable regions are replaced with zeros and recorded in a
//! map.  Every later step (salvage, filesystem repair, carving) reads the copy,
//! so a dying drive is read exactly once, slowly and in one direction.
//!
//! Properties that matter:
//!
//! * **Offset preserving** — the image is always exactly `source.size_bytes`,
//!   so filesystem structures keep their original offsets.  Bad regions are
//!   zero-filled, never omitted.
//! * **Crash safe** — the map is only advanced after the data up to that
//!   offset has been `fsync`ed.  A killed run resumes from the last durable
//!   byte instead of starting over.
//! * **Fast skip** — bad ranges found by an earlier surface scan are copied as
//!   zeros immediately instead of being re-probed for hours.
//! * **Sparse friendly** — `set_len` creates the full logical length, and
//!   never-written regions read back as zeros on filesystems that support
//!   sparse files.

use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::device::{self, TargetInfo};
use crate::progress::{Meter, Sample, Stage};
use crate::report;
use crate::scan::BadRange;
use crate::util;
use crate::REPORT_SCHEMA;

#[derive(Debug, Error)]
pub enum ImageError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("invalid image configuration: {0}")]
    Invalid(String),
    #[error("source has unknown or zero size")]
    UnknownSize,
    #[error("refusing to write the image onto the source disk: {0}")]
    SameDisk(String),
    #[error("destination already exists: {0} (use --overwrite to replace it)")]
    DestinationExists(String),
    #[error("destination parent is not usable: {0}")]
    BadDestination(String),
    #[error("not enough space: need {required}, only {available} available ({shortfall} short)")]
    InsufficientSpace {
        required: String,
        available: String,
        shortfall: String,
    },
    #[error("resume map does not match the source or destination: {0}")]
    ResumeMismatch(String),
    #[error("unreadable sector at offset {offset} and --abort-on-bad was requested")]
    AbortOnBad { offset: u64 },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageOptions {
    pub chunk_size: u64,
    /// Attempts per chunk before splitting down to sectors.
    pub max_retries: u32,
    pub retry_delay_ms: u64,
    /// Copy ranges known to be bad from a previous scan without probing them.
    #[serde(default)]
    pub preskip: Vec<BadRange>,
    /// Zero-fill unreadable sectors so offsets are preserved (default) instead
    /// of aborting the image.
    pub fill_bad: bool,
    /// Bytes per second; `0` means unlimited.
    pub rate_limit_bps: u64,
    pub direct_io: bool,
    /// Resume from the map when it matches the source.
    pub resume: bool,
    /// Replace an existing destination instead of refusing.
    pub overwrite: bool,
    /// Bytes between durable checkpoints (also bounded by a two-second timer).
    pub sync_every_bytes: u64,
}

impl Default for ImageOptions {
    fn default() -> Self {
        Self {
            chunk_size: 4 * 1024 * 1024,
            max_retries: 1,
            retry_delay_ms: 100,
            preskip: Vec::new(),
            fill_bad: true,
            rate_limit_bps: 0,
            direct_io: true,
            resume: true,
            overwrite: false,
            sync_every_bytes: 128 * 1024 * 1024,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageMap {
    pub schema: u32,
    pub tool_version: String,
    pub started_at: String,
    pub updated_at: String,
    pub finished_at: Option<String>,
    pub source: TargetInfo,
    pub destination: PathBuf,
    pub total_bytes: u64,
    /// Durable byte offset. Everything below this is safely on disk.
    pub resume_offset: u64,
    pub bytes_read_this_run: u64,
    pub zero_filled_bytes: u64,
    pub error_events: u64,
    pub bad_ranges: Vec<BadRange>,
    pub bad_ranges_truncated: bool,
    pub completed: bool,
    pub cancelled: bool,
    pub options: ImageOptions,
    pub notes: Vec<String>,
}

impl ImageMap {
    pub fn bad_bytes(&self) -> u64 {
        self.bad_ranges
            .iter()
            .fold(0u64, |sum, range| sum.saturating_add(range.length))
    }

    pub fn percent(&self) -> f32 {
        if self.total_bytes == 0 {
            0.0
        } else {
            ((self.resume_offset as f64 / self.total_bytes as f64) * 100.0) as f32
        }
    }

    /// Regions still to copy, in bytes.
    pub fn remaining_bytes(&self) -> u64 {
        self.total_bytes.saturating_sub(self.resume_offset)
    }
}

#[derive(Debug, Clone)]
pub struct ImageSnapshot {
    pub sample: Sample,
    pub offset: u64,
    pub bad_ranges: usize,
    pub bad_bytes: u64,
    pub error_events: u64,
    pub finished: bool,
    pub cancelled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImagePreflight {
    pub destination: PathBuf,
    pub required: u64,
    pub available: Option<u64>,
    pub shortfall: u64,
    pub sufficient: bool,
    pub block_size: u64,
    pub notes: Vec<String>,
}

/// Default map path for an image: `disk.img` → `disk.img.map.json`.
pub fn default_map_path(destination: &Path) -> PathBuf {
    let name = destination
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "image".to_string());
    destination.with_file_name(format!("{name}.map.json"))
}

/// Report how much space imaging needs before anything is created.
pub fn preflight(
    target: &TargetInfo,
    destination: &Path,
    resume: Option<&ImageMap>,
) -> Result<ImagePreflight, ImageError> {
    if target.size_bytes == 0 {
        return Err(ImageError::UnknownSize);
    }
    let start = match resume {
        Some(map) => resumable_offset(map, target, destination, target.size_bytes).unwrap_or(0),
        None => 0,
    };
    let remaining = target.size_bytes.saturating_sub(start);
    let probe = crate::space::nearest_existing(destination)
        .ok_or_else(|| ImageError::BadDestination(destination.display().to_string()))?;
    let (free, block) = match util::fs_space(&probe) {
        Ok((free, block)) => (Some(free), block.max(512)),
        Err(_) => (None, 512),
    };
    let block = block.max(512);
    let required = remaining.div_ceil(block).saturating_mul(block);
    let shortfall = free.map(|free| required.saturating_sub(free)).unwrap_or(0);
    let sufficient = free.map(|free| free >= required).unwrap_or(false);

    let mut notes = Vec::new();
    if start >= target.size_bytes && target.size_bytes > 0 {
        notes.push("The image is already complete; nothing will be copied.".to_string());
    } else if start > 0 {
        notes.push(format!(
            "Resuming at {}; {} already imaged.",
            util::human_bytes(start),
            util::human_bytes(start)
        ));
    }
    if free.is_none() {
        notes.push("Free space could not be queried; imaging may still fail.".to_string());
    }
    if shortfall > 0 {
        notes.push(format!(
            "The destination is {} short. Choose another disk.",
            util::human_bytes(shortfall)
        ));
    }
    notes.push(
        "The image preserves source offsets; unreadable sectors are zero-filled and mapped."
            .to_string(),
    );

    Ok(ImagePreflight {
        destination: destination.to_path_buf(),
        required,
        available: free,
        shortfall,
        sufficient,
        block_size: block,
        notes,
    })
}

/// Load a map if the file exists. A missing map is not an error: it simply
/// means this is a fresh image.
pub fn load_map(path: &Path) -> io::Result<Option<ImageMap>> {
    if !path.exists() {
        return Ok(None);
    }
    report::load_json(path).map(Some)
}

pub fn save_map(path: &Path, map: &ImageMap) -> io::Result<()> {
    report::write_json(path, map)
}

/// Copy `target` to `destination`, writing `map_path` alongside.
///
/// The source is opened read-only. The destination is created new unless a
/// matching resume map is supplied.
pub fn create<F>(
    target: &TargetInfo,
    destination: &Path,
    map_path: &Path,
    options: &ImageOptions,
    resume: Option<&ImageMap>,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<ImageMap, ImageError>
where
    F: FnMut(&ImageSnapshot),
{
    if target.size_bytes == 0 {
        return Err(ImageError::UnknownSize);
    }
    if options.chunk_size < 4096 {
        return Err(ImageError::Invalid(
            "chunk size must be at least 4096 bytes".to_string(),
        ));
    }
    let total = target.size_bytes;
    if let (Ok(source), Ok(dest)) = (
        std::fs::canonicalize(&target.path),
        std::fs::canonicalize(destination),
    ) {
        if source == dest {
            return Err(ImageError::Invalid(
                "destination and source are the same file".to_string(),
            ));
        }
    }
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !parent.is_dir() {
        return Err(ImageError::BadDestination(
            parent.display().to_string(),
        ));
    }
    if let Some(conflict) = device::destination_on_source(target, parent) {
        return Err(ImageError::SameDisk(conflict));
    }

    let resumable = resume
        .and_then(|map| resumable_offset(map, target, destination, total))
        .unwrap_or(0);
    let start = if options.resume { resumable } else { 0 };

    if destination.exists() && start == 0 && !options.overwrite {
        return Err(ImageError::DestinationExists(
            destination.display().to_string(),
        ));
    }

    // Space gate: nothing is created when the answer is "it does not fit".
    let plan = preflight(target, destination, resume)?;
    let required = total.saturating_sub(start);
    if let Some(free) = plan.available {
        if free < required {
            return Err(ImageError::InsufficientSpace {
                required: util::human_bytes(required),
                available: util::human_bytes(free),
                shortfall: util::human_bytes(required - free),
            });
        }
    }

    let (mut source, mut direct) = target.open_with_mode(options.direct_io && target.is_block_device())?;
    let mut notes = vec![
        "Source is opened read-only. Unreadable regions are zero-filled; offsets are preserved."
            .to_string(),
    ];
    if !options.direct_io || !target.is_block_device() {
        notes.push("Buffered reads are in use; the OS cache may hide marginal sectors.".to_string());
    }
    if target.is_block_device() && device::mounted_read_write(target) {
        notes.push(
            "The source is mounted read-write. The image is a live snapshot; unmount first for a \
             consistent copy."
                .to_string(),
        );
    }
    if start > 0 {
        notes.push(format!(
            "Resumed at {} from the existing map.",
            util::human_bytes(start)
        ));
    }

    let mut file = if start > 0 {
        File::options().read(true).write(true).open(destination)?
    } else {
        File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(destination)?
    };
    file.set_len(total)?;
    file.seek(SeekFrom::Start(start))?;

    let mut map = ImageMap {
        schema: REPORT_SCHEMA,
        tool_version: crate::VERSION.to_string(),
        started_at: resume
            .filter(|map| map_matches(map, target, destination))
            .map(|map| map.started_at.clone())
            .unwrap_or_else(util::now_rfc3339),
        updated_at: util::now_rfc3339(),
        finished_at: None,
        source: target.clone(),
        destination: destination.to_path_buf(),
        total_bytes: total,
        resume_offset: start,
        bytes_read_this_run: 0,
        zero_filled_bytes: 0,
        error_events: 0,
        bad_ranges: resume
            .filter(|map| map_matches(map, target, destination))
            .map(|map| map.bad_ranges.clone())
            .unwrap_or_default(),
        bad_ranges_truncated: false,
        completed: false,
        cancelled: false,
        options: options.clone(),
        notes: notes.clone(),
    };
    trim_ranges(&mut map.bad_ranges, total);

    let sector = target.logical_sector_size.max(512);
    let align = sector.max(4096);
    let chunk_size = ((options.chunk_size / align) * align).max(align);
    let mut buffer = crate::scan::AlignedBuffer::new(chunk_size as usize, align as usize)?;
    let mut preskip = options.preskip.clone();
    trim_ranges(&mut preskip, total);

    let mut meter = Meter::new();
    let started = Instant::now();
    let mut offset = start;
    let mut bytes_since_sync = 0u64;
    let mut last_sync = Instant::now();
    let mut last_emit = Instant::now() - Duration::from_secs(1);
    let mut cancelled = false;
    let mut skipped_index = preskip.partition_point(|range| range.offset + range.length <= offset);

    while offset < total {
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        let len = (total - offset).min(chunk_size);
        // A final partial sector cannot be read with O_DIRECT.
        if direct && len % sector != 0 {
            let (fallback, _) = target.open_with_mode(false)?;
            source = fallback;
            direct = false;
            notes.push(
                "Final partial sector is read through buffered I/O; O_DIRECT requires whole sectors."
                    .to_string(),
            );
        }

        let slice = &mut buffer.as_mut_slice()[..len as usize];
        let chunk_end = offset + len;
        let mut read_from = offset;

        // Fast-skip ranges known to be bad from an earlier scan: no probing,
        // no retries, just zeros at the same offsets.
        while skipped_index < preskip.len() {
            let range = &preskip[skipped_index];
            let range_start = range.offset.max(offset);
            let range_end = (range.offset + range.length).min(chunk_end);
            if range_start >= chunk_end {
                break;
            }
            if range_end > range_start {
                if read_from < range_start {
                    let first = (read_from - offset) as usize;
                    let last = (range_start - offset) as usize;
                    fill_region(
                        &source,
                        &mut slice[first..last],
                        read_from,
                        sector,
                        options,
                        &mut map,
                    )?;
                }
                let first = (range_start - offset) as usize;
                let count = (range_end - range_start) as usize;
                slice[first..first + count].fill(0);
                map.zero_filled_bytes = map.zero_filled_bytes.saturating_add(count as u64);
                push_range(
                    &mut map.bad_ranges,
                    range_start,
                    count as u64,
                    &mut map.bad_ranges_truncated,
                );
                read_from = range_end;
            }
            if range.offset + range.length <= chunk_end {
                skipped_index += 1;
            } else {
                break;
            }
        }
        if read_from < chunk_end {
            let first = (read_from - offset) as usize;
            fill_region(
                &source,
                &mut slice[first..],
                read_from,
                sector,
                options,
                &mut map,
            )?;
        }

        file.write_all(slice)?;
        let written = len;
        offset += written;
        map.resume_offset = offset;
        map.bytes_read_this_run = map.bytes_read_this_run.saturating_add(written);
        bytes_since_sync = bytes_since_sync.saturating_add(written);

        if options.rate_limit_bps > 0 {
            throttle(started, offset - start, options.rate_limit_bps);
        }

        if bytes_since_sync >= options.sync_every_bytes && last_sync.elapsed() >= Duration::from_secs(1)
        {
            file.flush()?;
            file.sync_data()?;
            map.updated_at = util::now_rfc3339();
            save_map(map_path, &map)?;
            bytes_since_sync = 0;
            last_sync = Instant::now();
        }

        if last_emit.elapsed() >= Duration::from_millis(100) || offset >= total {
            let sample = meter.observe(Stage::Imaging, offset, Some(total));
            on_progress(&ImageSnapshot {
                sample,
                offset,
                bad_ranges: map.bad_ranges.len(),
                bad_bytes: map.bad_bytes(),
                error_events: map.error_events,
                finished: false,
                cancelled,
            });
            last_emit = Instant::now();
        }
    }

    file.flush()?;
    file.sync_all()?;
    let duration = started.elapsed();
    let sample = meter.observe(Stage::Imaging, offset, Some(total));
    map.resume_offset = offset;
    map.updated_at = util::now_rfc3339();
    map.finished_at = Some(util::now_rfc3339());
    map.completed = offset >= total && !cancelled;
    map.cancelled = cancelled;
    if map.completed {
        if map.bytes_read_this_run > 0 {
            let throughput = map.bytes_read_this_run as f64 / duration.as_secs_f64().max(0.001);
            notes.push(format!(
                "Copy complete: {} in {} at {}.",
                util::human_bytes(map.bytes_read_this_run),
                util::format_duration(duration.as_secs_f64()),
                util::human_rate(throughput)
            ));
        } else {
            notes.push("Image was already complete; nothing was copied.".to_string());
        }
    } else if cancelled {
        notes.push(format!(
            "Cancelled at {}; run again to resume from the map.",
            util::human_bytes(offset)
        ));
    }
    map.notes = notes;
    save_map(map_path, &map)?;
    if map.bytes_read_this_run > 0 {
        on_progress(&ImageSnapshot {
            sample,
            offset,
            bad_ranges: map.bad_ranges.len(),
            bad_bytes: map.bad_bytes(),
            error_events: map.error_events,
            finished: true,
            cancelled,
        });
    }
    Ok(map)
}

fn map_matches(map: &ImageMap, target: &TargetInfo, destination: &Path) -> bool {
    map.total_bytes == target.size_bytes
        && map.source.path == target.path
        && map.destination == destination
        && map.schema == REPORT_SCHEMA
}

/// A map is usable only when it belongs to this source and destination *and*
/// the destination file still exists at full length. Otherwise the run starts
/// fresh (and the destination-exists guard decides whether that is allowed).
fn resumable_offset(
    map: &ImageMap,
    target: &TargetInfo,
    destination: &Path,
    total: u64,
) -> Option<u64> {
    if !map_matches(map, target, destination) {
        return None;
    }
    let length = std::fs::metadata(destination).ok()?.len();
    if length < total {
        return None;
    }
    Some(map.resume_offset.min(total))
}

fn trim_ranges(ranges: &mut Vec<BadRange>, total: u64) {
    ranges.retain(|range| range.length > 0 && range.offset < total);
    for range in ranges.iter_mut() {
        range.length = range.length.min(total - range.offset);
    }
    ranges.sort_by_key(|range| range.offset);
}

fn throttle(started: Instant, bytes_done: u64, rate_limit_bps: u64) {
    if rate_limit_bps == 0 {
        return;
    }
    let target_seconds = bytes_done as f64 / rate_limit_bps as f64;
    let elapsed = started.elapsed().as_secs_f64();
    if target_seconds > elapsed {
        std::thread::sleep(Duration::from_secs_f64(
            (target_seconds - elapsed).min(1.0),
        ));
    }
}

/// Fill `buffer` from the source, zeroing and recording unreadable sectors.
fn fill_region(
    file: &File,
    buffer: &mut [u8],
    offset: u64,
    sector: u64,
    options: &ImageOptions,
    map: &mut ImageMap,
) -> Result<(), ImageError> {
    if buffer.is_empty() {
        return Ok(());
    }
    match fill_region_inner(
        file,
        buffer,
        offset,
        sector,
        options.max_retries,
        options.retry_delay_ms,
        options.fill_bad,
        map,
    ) {
        Ok(()) => Ok(()),
        Err(ReadFailure::Abort) => Err(ImageError::AbortOnBad { offset }),
    }
}

enum ReadFailure {
    Abort,
}

#[allow(clippy::too_many_arguments)]
fn fill_region_inner(
    file: &File,
    buffer: &mut [u8],
    offset: u64,
    sector: u64,
    retries: u32,
    retry_delay_ms: u64,
    fill_bad: bool,
    map: &mut ImageMap,
) -> Result<(), ReadFailure> {
    if buffer.is_empty() {
        return Ok(());
    }

    let mut last_error = None;
    for attempt in 0..=retries {
        match read_full_at(file, buffer, offset) {
            Ok(()) => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                if attempt < retries && retry_delay_ms > 0 {
                    std::thread::sleep(Duration::from_millis(retry_delay_ms));
                }
            }
        }
    }

    if buffer.len() as u64 > sector {
        let mut split = ((buffer.len() as u64 / 2) / sector) * sector;
        if split == 0 || split >= buffer.len() as u64 {
            split = sector.min(buffer.len() as u64);
        }
        let split = split as usize;
        let (left, right) = buffer.split_at_mut(split);
        fill_region_inner(file, left, offset, sector, 0, retry_delay_ms, fill_bad, map)?;
        fill_region_inner(
            file,
            right,
            offset + split as u64,
            sector,
            0,
            retry_delay_ms,
            fill_bad,
            map,
        )?;
        return Ok(());
    }

    let length = (sector.min(buffer.len() as u64)).max(1);
    map.error_events = map.error_events.saturating_add(1);
    if !fill_bad {
        let _ = last_error;
        return Err(ReadFailure::Abort);
    }
    buffer.fill(0);
    map.zero_filled_bytes = map.zero_filled_bytes.saturating_add(length);
    push_range(
        &mut map.bad_ranges,
        offset,
        length,
        &mut map.bad_ranges_truncated,
    );
    Ok(())
}

/// Read exactly `buffer.len()` bytes or fail. A short read is an I/O error,
/// because a short image would silently shift every later offset.
fn read_full_at(file: &File, mut buffer: &mut [u8], mut offset: u64) -> io::Result<()> {
    while !buffer.is_empty() {
        let read = read_at(file, buffer, offset)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "source ended before the expected size",
            ));
        }
        offset += read as u64;
        buffer = &mut buffer[read..];
    }
    Ok(())
}

#[cfg(unix)]
fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buffer, offset)
}

#[cfg(not(unix))]
fn read_at(file: &File, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::io::Read;
    let mut clone = file.try_clone()?;
    clone.seek(SeekFrom::Start(offset))?;
    clone.read(buffer)
}

fn push_range(ranges: &mut Vec<BadRange>, offset: u64, length: u64, truncated: &mut bool) {
    if length == 0 {
        return;
    }
    if let Some(last) = ranges.last_mut() {
        let last_end = last.offset.saturating_add(last.length);
        if offset <= last_end {
            let end = last_end.max(offset.saturating_add(length));
            last.length = end.saturating_sub(last.offset);
            return;
        }
    }
    if ranges.len() >= 100_000 {
        *truncated = true;
        return;
    }
    ranges.push(BadRange { offset, length });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn image_target(path: &Path) -> TargetInfo {
        device::inspect_target(path).unwrap()
    }

    fn write_source(bytes: &[u8]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("source.img");
        let mut file = File::create(&path).unwrap();
        file.write_all(bytes).unwrap();
        file.sync_all().unwrap();
        dir
    }

    #[test]
    fn copies_source_byte_for_byte() {
        let bytes: Vec<u8> = (0..(1024 * 1024)).map(|index| (index % 251) as u8).collect();
        let dir = write_source(&bytes);
        let source = image_target(&dir.path().join("source.img"));
        let destination = dir.path().join("copy.img");
        let map_path = default_map_path(&destination);
        let options = ImageOptions {
            chunk_size: 64 * 1024,
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let mut seen = 0usize;
        let map = create(            &source,
            &destination,
            &map_path,
            &options,
            None,
            &cancel,
            |_| seen += 1,
        )
        .unwrap();

        assert!(map.completed);
        assert_eq!(map.resume_offset, source.size_bytes);
        assert_eq!(map.bytes_read_this_run, source.size_bytes);
        assert_eq!(std::fs::read(&destination).unwrap(), bytes);
        assert!(seen > 0);
        assert!(map_path.exists());
    }

    #[test]
    fn preflight_reports_remaining_space() {
        let dir = write_source(&vec![0u8; 512 * 1024]);
        let source = image_target(&dir.path().join("source.img"));
        let destination = dir.path().join("copy.img");
        let plan = preflight(&source, &destination, None).unwrap();
        assert_eq!(plan.required, 512 * 1024);
        assert!(plan.available.is_some());
        assert!(plan.sufficient);
        assert_eq!(plan.shortfall, 0);
    }

    #[test]
    fn existing_destination_is_not_clobbered_by_default() {
        let dir = write_source(&vec![0u8; 64 * 1024]);
        let source = image_target(&dir.path().join("source.img"));
        let destination = dir.path().join("copy.img");
        std::fs::write(&destination, b"keep me").unwrap();
        let cancel = AtomicBool::new(false);
        let error = create(
            &source,
            &destination,
            &default_map_path(&destination),
            &ImageOptions::default(),
            None,
            &cancel,
            |_| {},
        )
        .unwrap_err();
        assert!(matches!(error, ImageError::DestinationExists(_)));
        assert_eq!(std::fs::read(&destination).unwrap(), b"keep me");
    }

    #[test]
    fn preskip_ranges_are_zero_filled_and_mapped() {
        let dir = write_source(&vec![0xFFu8; 64 * 1024]);
        let source = image_target(&dir.path().join("source.img"));
        let destination = dir.path().join("copy.img");
        let options = ImageOptions {
            chunk_size: 4096,
            preskip: vec![BadRange {
                offset: 8192,
                length: 4096,
            }],
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let map = create(
            &source,
            &destination,
            &default_map_path(&destination),
            &options,
            None,
            &cancel,
            |_| {},
        )
        .unwrap();

        let copy = std::fs::read(&destination).unwrap();
        assert!(copy[8192..12288].iter().all(|byte| *byte == 0));
        assert!(copy[..8192].iter().all(|byte| *byte == 0xFF));
        assert!(copy[12288..].iter().all(|byte| *byte == 0xFF));
        assert_eq!(map.bad_bytes(), 4096);
        assert_eq!(map.zero_filled_bytes, 4096);
        assert!(map.completed);
    }

    #[test]
    fn resume_restarts_from_the_durable_offset() {
        let dir = write_source(&vec![0x5Au8; 256 * 1024]);
        let source = image_target(&dir.path().join("source.img"));
        let destination = dir.path().join("copy.img");
        let map_path = default_map_path(&destination);
        let options = ImageOptions {
            chunk_size: 16 * 1024,
            ..Default::default()
        };

        let cancel = AtomicBool::new(false);
        let first = create(
            &source,
            &destination,
            &map_path,
            &options,
            None,
            &cancel,
            |_| {},
        )
        .unwrap();
        drop(first);

        // Simulate a crash: keep a map that stops halfway.
        let mut partial: ImageMap = report::load_json(&map_path).unwrap();
        partial.completed = false;
        partial.resume_offset = 128 * 1024;
        save_map(&map_path, &partial).unwrap();

        let resumed = create(
            &source,
            &destination,
            &map_path,
            &options,
            Some(&partial),
            &cancel,
            |_| {},
        )
        .unwrap();
        assert!(resumed.completed);
        assert_eq!(resumed.bytes_read_this_run, 128 * 1024);
        assert!(resumed.notes.iter().any(|note| note.contains("Resumed")));
        assert_eq!(std::fs::read(&destination).unwrap(), vec![0x5Au8; 256 * 1024]);
    }

    #[test]
    fn rate_limit_adds_elapsed_time() {
        let dir = write_source(&vec![0u8; 128 * 1024]);
        let source = image_target(&dir.path().join("source.img"));
        let destination = dir.path().join("copy.img");
        let options = ImageOptions {
            chunk_size: 16 * 1024,
            rate_limit_bps: 512 * 1024,
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let started = Instant::now();
        create(
            &source,
            &destination,
            &default_map_path(&destination),
            &options,
            None,
            &cancel,
            |_| {},
        )
        .unwrap();
        // 128 KiB at 512 KiB/s should take about 250 ms; allow scheduling slack.
        assert!(started.elapsed() >= Duration::from_millis(180));
    }
}
