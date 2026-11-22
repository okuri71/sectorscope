use std::alloc::{alloc, dealloc, Layout};
use std::fs::File;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::device::{self, TargetInfo};
use crate::smart::{self, HealthAssessment, SmartInfo};
use crate::util;
use crate::REPORT_SCHEMA;

#[derive(Debug, Error)]
pub enum ScanError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("invalid scan configuration: {0}")]
    Invalid(String),
    #[error("target has unknown or zero size")]
    UnknownSize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TileState {
    Unchecked,
    Ok,
    Slow,
    Error,
    Skipped,
}

impl Default for TileState {
    fn default() -> Self {
        Self::Unchecked
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanOptions {
    pub chunk_size: u64,
    pub tiles: usize,
    pub slow_threshold_ms: u64,
    pub max_retries: u32,
    pub stop_on_error: bool,
    pub direct_io: bool,
    pub include_smart: bool,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            chunk_size: 4 * 1024 * 1024,
            tiles: 4096,
            slow_threshold_ms: 750,
            max_retries: 1,
            stop_on_error: false,
            direct_io: true,
            include_smart: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BadRange {
    pub offset: u64,
    pub length: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanReport {
    pub schema: u32,
    pub tool_version: String,
    pub started_at: String,
    pub finished_at: String,
    pub target: TargetInfo,
    pub options: ScanOptions,
    pub total_bytes: u64,
    pub bytes_read: u64,
    pub bytes_read_this_run: u64,
    pub duration_ms: u64,
    pub throughput_bps: f64,
    pub bad_ranges: Vec<BadRange>,
    pub bad_bytes: u64,
    pub error_events: u64,
    pub bad_ranges_truncated: bool,
    pub slow_ranges: Vec<BadRange>,
    pub slow_ranges_truncated: bool,
    pub tiles: Vec<TileState>,
    pub tile_size: u64,
    pub completed: bool,
    pub cancelled: bool,
    pub direct_io_used: bool,
    pub smart: Option<SmartInfo>,
    pub health: Option<HealthAssessment>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanSnapshot {
    pub bytes_done: u64,
    pub total_bytes: u64,
    pub percent: f32,
    pub tiles: Vec<TileState>,
    pub tile_size: u64,
    pub current_tile: usize,
    pub bad_bytes: u64,
    pub bad_ranges: usize,
    pub error_events: u64,
    pub slow_ranges: usize,
    pub speed_bps: f64,
    pub eta_seconds: Option<f64>,
    pub elapsed_seconds: f64,
    pub direct_io: bool,
    pub finished: bool,
    pub cancelled: bool,
}

#[derive(Default)]
struct Counters {
    error_events: u64,
    bad_bytes: u64,
    bad_ranges_truncated: bool,
    slow_ranges_truncated: bool,
}

/// Sequential, read-only surface scan.  Reads use O_DIRECT where possible so
/// the page cache cannot hide a failing sector.  Errors are isolated by
/// recursively splitting the read down to one logical sector.
pub fn scan<F>(
    target: &TargetInfo,
    options: &ScanOptions,
    resume: Option<&ScanReport>,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<ScanReport, ScanError>
where
    F: FnMut(&ScanSnapshot),
{
    if target.size_bytes == 0 {
        return Err(ScanError::UnknownSize);
    }
    if options.tiles == 0 || options.tiles > 1_000_000 {
        return Err(ScanError::Invalid(
            "tiles must be between 1 and 1,000,000".to_string(),
        ));
    }
    if options.chunk_size < 4096 {
        return Err(ScanError::Invalid(
            "chunk size must be at least 4096 bytes".to_string(),
        ));
    }

    let total = target.size_bytes;
    let tile_size = total.div_ceil(options.tiles as u64).max(1);
    let tile_count = total.div_ceil(tile_size) as usize;
    let mut tiles = vec![TileState::Unchecked; tile_count];
    let mut notes = vec!["Read-only surface scan: no writes are issued to the source.".to_string()];

    if device::mounted_read_write(target) {
        notes.push(
            "The source is mounted read-write. Reads are safe, but filesystem metadata may be \
             changing during the scan; unmount for the most consistent recovery image."
                .to_string(),
        );
    }
    if target.is_image() {
        notes.push("Image file mode: kernel block-device alignment rules do not apply.".to_string());
    }

    if let Some(report) = resume {
        if report.total_bytes == total
            && report.tiles.len() == tile_count
            && report.tile_size == tile_size
        {
            tiles.clone_from(&report.tiles);
            notes.push("Resumed from an existing report; completed tiles were skipped.".to_string());
        } else {
            notes.push(
                "Resume report did not match target geometry; starting a new scan.".to_string(),
            );
        }
    }

    let mut bytes_done = done_bytes(&tiles, total, tile_size);
    let mut bytes_read_this_run = 0u64;
    let mut bad_ranges = Vec::new();
    let mut slow_ranges = Vec::new();
    let mut counters = Counters::default();
    let started = Instant::now();
    let started_at = util::now_rfc3339();

    let sector = target.logical_sector_size.max(512);
    let align = sector.max(4096);
    let chunk_size = ((options.chunk_size / align) * align).max(align);
    let want_direct = options.direct_io && target.is_block_device();

    let (mut file, mut direct) = target.open_with_mode(want_direct)?;
    if want_direct && !direct {
        notes.push(
            "O_DIRECT was rejected; using buffered I/O. The OS cache can hide marginal sectors."
                .to_string(),
        );
    }
    let mut buffer = AlignedBuffer::new(chunk_size as usize, align as usize)?;

    // Verify that O_DIRECT really works before scanning; some USB bridges accept
    // the open but fail the first read with EINVAL.
    if direct {
        let probe_len = align.min(total) as usize;
        let probe = &mut buffer.as_mut_slice()[..probe_len];
        if read_at(&file, probe, 0).is_err() {
            let (fallback, _) = target.open_with_mode(false)?;
            file = fallback;
            direct = false;
            notes.push(
                "O_DIRECT probe failed; falling back to buffered I/O for this scan.".to_string(),
            );
        }
    }

    let mut offset = 0u64;
    let mut cancelled = false;
    let mut last_emit = Instant::now() - Duration::from_secs(1);
    let mut last_emit_bytes = 0u64;

    while offset < total {
        if cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }

        let len = (total - offset).min(chunk_size);
        if len == 0 {
            break;
        }

        if range_already_done(&tiles, offset, len, tile_size) {
            offset += len;
            continue;
        }

        // A final partial logical sector cannot be read with O_DIRECT.
        if direct && len % sector != 0 {
            let (fallback, _) = target.open_with_mode(false)?;
            file = fallback;
            direct = false;
            notes.push(
                "Final partial sector is read through buffered I/O; O_DIRECT requires whole sectors."
                    .to_string(),
            );
        }

        let before_errors = counters.error_events;
        let chunk_started = Instant::now();
        let slice = &mut buffer.as_mut_slice()[..len as usize];
        let read = read_region(
            &file,
            offset,
            slice,
            sector,
            options.max_retries,
            &mut tiles,
            tile_size,
            &mut bad_ranges,
            &mut counters,
        );

        let elapsed = chunk_started.elapsed();
        if let Err(error) = read {
            notes.push(format!(
                "Read failed at offset {}: {error}",
                util::human_bytes(offset)
            ));
            if options.stop_on_error {
                cancelled = true;
                break;
            }
        }

        if options.slow_threshold_ms > 0
            && elapsed.as_millis() as u64 >= options.slow_threshold_ms
            && counters.error_events == before_errors
        {
            mark_tiles(&mut tiles, tile_size, offset, len, TileState::Slow);
            push_range(
                &mut slow_ranges,
                offset,
                len,
                &mut counters.slow_ranges_truncated,
            );
        }

        bytes_done = (bytes_done + len).min(total);
        bytes_read_this_run += len;
        offset += len;

        if options.stop_on_error && counters.error_events > before_errors {
            notes.push("Stopped at the first unreadable region (--stop-on-error).".to_string());
            cancelled = true;
            break;
        }

        if last_emit.elapsed() >= Duration::from_millis(50) || offset >= total {
            let snapshot = make_snapshot(
                bytes_done,
                total,
                &tiles,
                tile_size,
                offset,
                &counters,
                &bad_ranges,
                &slow_ranges,
                bytes_read_this_run,
                started,
                direct,
                false,
                cancelled,
            );
            on_progress(&snapshot);
            last_emit = Instant::now();
            last_emit_bytes = bytes_read_this_run;
        }
    }

    let _ = last_emit_bytes;
    let duration = started.elapsed();
    let completed = offset >= total && !cancelled;
    let throughput = if duration.as_secs_f64() > 0.0 {
        bytes_read_this_run as f64 / duration.as_secs_f64()
    } else {
        0.0
    };

    let (smart_info, health) = if options.include_smart {
        let info = smart::read_smart(target);
        let assessment = smart::assess(&info, target.rotational);
        (Some(info), Some(assessment))
    } else {
        (None, None)
    };

    let final_snapshot = make_snapshot(
        bytes_done,
        total,
        &tiles,
        tile_size,
        offset,
        &counters,
        &bad_ranges,
        &slow_ranges,
        bytes_read_this_run,
        started,
        direct,
        true,
        cancelled,
    );
    on_progress(&final_snapshot);

    Ok(ScanReport {
        schema: REPORT_SCHEMA,
        tool_version: crate::VERSION.to_string(),
        started_at,
        finished_at: util::now_rfc3339(),
        target: target.clone(),
        options: options.clone(),
        total_bytes: total,
        bytes_read: bytes_done,
        bytes_read_this_run,
        duration_ms: duration.as_millis() as u64,
        throughput_bps: throughput,
        bad_ranges,
        bad_bytes: counters.bad_bytes,
        error_events: counters.error_events,
        bad_ranges_truncated: counters.bad_ranges_truncated,
        slow_ranges,
        slow_ranges_truncated: counters.slow_ranges_truncated,
        tiles,
        tile_size,
        completed,
        cancelled,
        direct_io_used: direct,
        smart: smart_info,
        health,
        notes,
    })
}

#[allow(clippy::too_many_arguments)]
fn make_snapshot(
    bytes_done: u64,
    total: u64,
    tiles: &[TileState],
    tile_size: u64,
    offset: u64,
    counters: &Counters,
    bad_ranges: &[BadRange],
    slow_ranges: &[BadRange],
    bytes_this_run: u64,
    started: Instant,
    direct: bool,
    finished: bool,
    cancelled: bool,
) -> ScanSnapshot {
    let elapsed = started.elapsed().as_secs_f64();
    let speed = if elapsed > 0.0 {
        bytes_this_run as f64 / elapsed
    } else {
        0.0
    };
    let remaining = total.saturating_sub(bytes_done);
    let eta = if speed > 0.0 {
        Some(remaining as f64 / speed)
    } else {
        None
    };
    let current_tile = ((offset.min(total.saturating_sub(1))) / tile_size) as usize;
    ScanSnapshot {
        bytes_done,
        total_bytes: total,
        percent: if total > 0 {
            (bytes_done as f32 / total as f32) * 100.0
        } else {
            0.0
        },
        tiles: tiles.to_vec(),
        tile_size,
        current_tile: current_tile.min(tiles.len().saturating_sub(1)),
        bad_bytes: counters.bad_bytes,
        bad_ranges: bad_ranges.len(),
        error_events: counters.error_events,
        slow_ranges: slow_ranges.len(),
        speed_bps: speed,
        eta_seconds: eta,
        elapsed_seconds: elapsed,
        direct_io: direct,
        finished,
        cancelled,
    }
}

fn done_bytes(tiles: &[TileState], total: u64, tile_size: u64) -> u64 {
    let mut done = 0u64;
    for (index, state) in tiles.iter().enumerate() {
        if matches!(state, TileState::Ok | TileState::Slow | TileState::Skipped) {
            done += tile_len(index, total, tile_size);
        }
    }
    done.min(total)
}

fn tile_len(index: usize, total: u64, tile_size: u64) -> u64 {
    let start = index as u64 * tile_size;
    if start >= total {
        0
    } else {
        (total - start).min(tile_size)
    }
}

fn range_already_done(tiles: &[TileState], offset: u64, len: u64, tile_size: u64) -> bool {
    if tiles.is_empty() {
        return false;
    }
    let first = (offset / tile_size) as usize;
    let last = ((offset + len.saturating_sub(1)) / tile_size) as usize;
    tiles
        .iter()
        .take((last + 1).min(tiles.len()))
        .skip(first)
        .all(|state| matches!(state, TileState::Ok | TileState::Slow | TileState::Skipped))
}

fn mark_tiles(
    tiles: &mut [TileState],
    tile_size: u64,
    offset: u64,
    len: u64,
    state: TileState,
) {
    if len == 0 || tiles.is_empty() {
        return;
    }
    let first = (offset / tile_size) as usize;
    let last = ((offset + len - 1) / tile_size) as usize;
    let end = (last + 1).min(tiles.len());
    for tile in tiles.iter_mut().take(end).skip(first) {
        match state {
            TileState::Ok => {
                if *tile == TileState::Unchecked {
                    *tile = TileState::Ok;
                }
            }
            TileState::Slow => {
                if *tile == TileState::Ok || *tile == TileState::Unchecked {
                    *tile = TileState::Slow;
                }
            }
            TileState::Error => *tile = TileState::Error,
            TileState::Skipped => {
                if *tile == TileState::Unchecked {
                    *tile = TileState::Skipped;
                }
            }
            TileState::Unchecked => {}
        }
    }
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

#[allow(clippy::too_many_arguments)]
fn read_region(
    file: &File,
    offset: u64,
    buf: &mut [u8],
    sector: u64,
    retries: u32,
    tiles: &mut [TileState],
    tile_size: u64,
    bad_ranges: &mut Vec<BadRange>,
    counters: &mut Counters,
) -> io::Result<u64> {
    if buf.is_empty() {
        return Ok(0);
    }

    let mut last_error = None;
    for attempt in 0..=retries {
        match read_exact_at(file, buf, offset) {
            Ok(read) => {
                mark_tiles(tiles, tile_size, offset, read as u64, TileState::Ok);
                return Ok(read as u64);
            }
            Err(error) => {
                last_error = Some(error);
                if attempt < retries {
                    std::thread::sleep(Duration::from_millis(80));
                }
            }
        }
    }

    let error = last_error.unwrap_or_else(|| io::Error::other("unknown read error"));
    if buf.len() as u64 > sector {
        let mut split = ((buf.len() as u64 / 2) / sector) * sector;
        if split == 0 || split >= buf.len() as u64 {
            split = sector.min(buf.len() as u64);
        }
        let split = split as usize;
        let (left, right) = buf.split_at_mut(split);
        let left_read = read_region(
            file,
            offset,
            left,
            sector,
            0,
            tiles,
            tile_size,
            bad_ranges,
            counters,
        )?;
        let right_read = read_region(
            file,
            offset + split as u64,
            right,
            sector,
            0,
            tiles,
            tile_size,
            bad_ranges,
            counters,
        )?;
        return Ok(left_read + right_read);
    }

    let length = sector.min(buf.len() as u64);
    push_range(bad_ranges, offset, length, &mut counters.bad_ranges_truncated);
    counters.bad_bytes = counters.bad_bytes.saturating_add(length);
    counters.error_events = counters.error_events.saturating_add(1);
    mark_tiles(tiles, tile_size, offset, length, TileState::Error);
    let _ = error;
    Ok(0)
}

fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> io::Result<usize> {
    let total = buf.len();
    let mut done = 0usize;
    while !buf.is_empty() {
        let read = read_at(file, buf, offset)?;
        if read == 0 {
            break;
        }
        done += read;
        offset += read as u64;
        buf = &mut buf[read..];
    }
    Ok(if done == 0 && total != 0 { 0 } else { done })
}

#[cfg(unix)]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buf, offset)
}

#[cfg(not(unix))]
fn read_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::io::{Read, Seek, SeekFrom};
    let mut clone = file.try_clone()?;
    clone.seek(SeekFrom::Start(offset))?;
    clone.read(buf)
}

pub(crate) struct AlignedBuffer {
    ptr: *mut u8,
    len: usize,
    layout: Layout,
}

impl AlignedBuffer {
    pub(crate) fn new(len: usize, align: usize) -> io::Result<Self> {
        if len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "zero-length aligned buffer",
            ));
        }
        let layout = Layout::from_size_align(len, align)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        // SAFETY: layout has non-zero size; allocation is freed in Drop.
        let ptr = unsafe { alloc(layout) };
        if ptr.is_null() {
            return Err(io::Error::other("aligned buffer allocation failed"));
        }
        Ok(Self { ptr, len, layout })
    }

    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: ptr is valid for len bytes and uniquely owned by self.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
    }
}

impl Drop for AlignedBuffer {
    fn drop(&mut self) {
        // SAFETY: allocated with the same layout in new().
        unsafe { dealloc(self.ptr, self.layout) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn aligned_buffer_is_aligned() {
        let mut buffer = AlignedBuffer::new(4096, 4096).unwrap();
        assert_eq!(buffer.as_mut_slice().as_ptr() as usize % 4096, 0);
        buffer.as_mut_slice()[0] = 1;
    }

    #[test]
    fn scan_image_completes() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&vec![0u8; 1024 * 1024]).unwrap();
        file.flush().unwrap();

        let target = crate::device::inspect_target(file.path()).unwrap();
        let options = ScanOptions {
            chunk_size: 64 * 1024,
            tiles: 64,
            slow_threshold_ms: 1000,
            max_retries: 0,
            stop_on_error: false,
            direct_io: false,
            include_smart: false,
        };
        let cancel = AtomicBool::new(false);
        let report = scan(&target, &options, None, &cancel, |_| {}).unwrap();
        assert!(report.completed);
        assert_eq!(report.bytes_read, 1024 * 1024);
        assert_eq!(report.error_events, 0);
        assert!(report.tiles.iter().all(|state| *state == TileState::Ok));
    }

    #[test]
    fn resumed_scan_counts_completed_tiles() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&vec![0u8; 256 * 1024]).unwrap();
        file.flush().unwrap();

        let target = crate::device::inspect_target(file.path()).unwrap();
        let options = ScanOptions {
            chunk_size: 32 * 1024,
            tiles: 32,
            slow_threshold_ms: 1000,
            max_retries: 0,
            stop_on_error: false,
            direct_io: false,
            include_smart: false,
        };
        let cancel = AtomicBool::new(false);
        let first = scan(&target, &options, None, &cancel, |_| {}).unwrap();
        let second = scan(&target, &options, Some(&first), &cancel, |_| {}).unwrap();
        assert!(second.completed);
        assert_eq!(second.bytes_read, 256 * 1024);
        assert!(second.notes.iter().any(|note| note.contains("Resumed")));
    }
}
