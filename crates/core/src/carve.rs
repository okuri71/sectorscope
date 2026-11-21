use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use memchr::memmem;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::device::TargetInfo;
use crate::report;
use crate::safety;
use crate::util;
use crate::REPORT_SCHEMA;

const SCAN_CHUNK: u64 = 8 * 1024 * 1024;
const READ_CHUNK: u64 = 1024 * 1024;
const MAX_CANDIDATES: usize = 500_000;

#[derive(Debug, Error)]
pub enum CarveError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("invalid recovery options: {0}")]
    Invalid(String),
    #[error("not enough destination space: need {required}, only {free} available")]
    InsufficientSpace { required: String, free: String },
    #[error("safety check failed: {0}")]
    Safety(String),
    #[error("cancelled")]
    Cancelled,
    #[error("no file types selected")]
    NoTypes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    Jpeg,
    Png,
    Pdf,
    Zip,
    Gif,
}

impl FileKind {
    pub const ALL: [Self; 5] = [Self::Jpeg, Self::Png, Self::Pdf, Self::Zip, Self::Gif];

    pub fn label(self) -> &'static str {
        match self {
            Self::Jpeg => "JPEG images",
            Self::Png => "PNG images",
            Self::Pdf => "PDF documents",
            Self::Zip => "ZIP/OOXML archives",
            Self::Gif => "GIF images",
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            Self::Jpeg => "jpeg",
            Self::Png => "png",
            Self::Pdf => "pdf",
            Self::Zip => "zip",
            Self::Gif => "gif",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Png => "png",
            Self::Pdf => "pdf",
            Self::Zip => "zip",
            Self::Gif => "gif",
        }
    }

    pub fn parse_list(text: &str) -> Result<Vec<Self>, CarveError> {
        let mut result = Vec::new();
        for part in text.split(',') {
            let part = part.trim().to_ascii_lowercase();
            if part.is_empty() {
                continue;
            }
            let kind = match part.as_str() {
                "jpg" | "jpeg" => Self::Jpeg,
                "png" => Self::Png,
                "pdf" => Self::Pdf,
                "zip" | "docx" | "xlsx" | "pptx" => Self::Zip,
                "gif" => Self::Gif,
                other => {
                    return Err(CarveError::Invalid(format!(
                        "unknown file type `{other}`; valid types: jpeg, png, pdf, zip, gif"
                    )))
                }
            };
            if !result.contains(&kind) {
                result.push(kind);
            }
        }
        if result.is_empty() {
            Err(CarveError::NoTypes)
        } else {
            Ok(result)
        }
    }

    fn starts(self) -> &'static [&'static [u8]] {
        match self {
            Self::Jpeg => &[b"\xFF\xD8\xFF"],
            Self::Png => &[b"\x89PNG\r\n\x1A\n"],
            Self::Pdf => &[b"%PDF-"],
            Self::Zip => &[b"PK\x03\x04"],
            Self::Gif => &[b"GIF87a", b"GIF89a"],
        }
    }

    fn end_marker(self) -> &'static [u8] {
        match self {
            Self::Jpeg => b"\xFF\xD9",
            Self::Png => b"\x00\x00\x00\x00IEND\xAE\x42\x60\x82",
            Self::Pdf => b"%%EOF",
            Self::Zip => b"PK\x05\x06",
            Self::Gif => b"\x3B",
        }
    }

    fn end_extra(self) -> u64 {
        match self {
            // EOCD is 22 bytes total; the marker covers the first 4.
            Self::Zip => 18,
            _ => 0,
        }
    }

    fn max_size(self) -> u64 {
        match self {
            Self::Jpeg => 256 * 1024 * 1024,
            Self::Png => 512 * 1024 * 1024,
            Self::Pdf => 1024 * 1024 * 1024,
            Self::Zip => 4 * 1024 * 1024 * 1024,
            Self::Gif => 128 * 1024 * 1024,
        }
    }

    fn header_need(self) -> u64 {
        match self {
            Self::Png => 16,
            _ => 16,
        }
    }

    fn validate(self, header: &[u8]) -> bool {
        if header.len() < 4 {
            return false;
        }
        match self {
            Self::Jpeg => {
                header.starts_with(b"\xFF\xD8\xFF")
                    && header
                        .get(3)
                        .map(|marker| *marker >= 0xC0)
                        .unwrap_or(false)
            }
            Self::Png => {
                header.starts_with(b"\x89PNG\r\n\x1A\n")
                    && header.get(12..16) == Some(b"IHDR")
            }
            Self::Pdf => header.starts_with(b"%PDF-"),
            Self::Zip => header.starts_with(b"PK\x03\x04"),
            Self::Gif => header.starts_with(b"GIF87a") || header.starts_with(b"GIF89a"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryOptions {
    pub kinds: Vec<FileKind>,
    pub destination: PathBuf,
    pub min_size: u64,
    pub max_size_override: Option<u64>,
    pub salvage_truncated: bool,
}

impl RecoveryOptions {
    pub fn new(kinds: Vec<FileKind>, destination: PathBuf) -> Self {
        Self {
            kinds,
            destination,
            min_size: 512,
            max_size_override: None,
            salvage_truncated: false,
        }
    }

    fn max_for(&self, kind: FileKind) -> u64 {
        self.max_size_override
            .unwrap_or_else(|| kind.max_size())
            .min(kind.max_size())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TypeStat {
    pub kind: FileKind,
    pub candidates: u64,
    pub complete: u64,
    pub unclosed: u64,
    pub complete_bytes: u64,
    pub unclosed_bytes: u64,
}

impl TypeStat {
    fn new(kind: FileKind) -> Self {
        Self {
            kind,
            candidates: 0,
            complete: 0,
            unclosed: 0,
            complete_bytes: 0,
            unclosed_bytes: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Candidate {
    pub kind: FileKind,
    pub offset: u64,
    pub size: u64,
    pub complete: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SurveyReport {
    pub schema: u32,
    pub tool_version: String,
    pub started_at: String,
    pub finished_at: String,
    pub target: TargetInfo,
    pub destination: PathBuf,
    pub per_type: Vec<TypeStat>,
    pub total_candidates: u64,
    pub complete_candidates: u64,
    pub unclosed_candidates: u64,
    pub complete_bytes: u64,
    pub unclosed_bytes: u64,
    pub required_bytes: u64,
    pub required_with_truncated_bytes: u64,
    pub free_bytes: Option<u64>,
    pub bytes_scanned: u64,
    pub duration_ms: u64,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Survey {
    pub report: SurveyReport,
    pub candidates: Vec<Candidate>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoverySnapshot {
    pub phase: String,
    pub bytes_done: u64,
    pub total_bytes: u64,
    pub percent: f32,
    pub candidates_found: u64,
    pub files_written: u64,
    pub bytes_written: u64,
    pub current_kind: Option<FileKind>,
    pub elapsed_seconds: f64,
    pub speed_bps: f64,
    pub finished: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveredFile {
    pub kind: FileKind,
    pub offset: u64,
    pub size: u64,
    pub path: PathBuf,
    pub complete: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailedFile {
    pub candidate: Candidate,
    pub error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryReport {
    pub schema: u32,
    pub tool_version: String,
    pub started_at: String,
    pub finished_at: String,
    pub target: TargetInfo,
    pub destination: PathBuf,
    pub options: RecoveryOptions,
    pub files: Vec<RecoveredFile>,
    pub failures: Vec<FailedFile>,
    pub bytes_written: u64,
    pub duration_ms: u64,
    pub required_bytes: u64,
    pub free_bytes_before: Option<u64>,
    pub free_bytes_after: Option<u64>,
    pub manifest_path: PathBuf,
    pub notes: Vec<String>,
}

pub fn estimate_required(payload_bytes: u64) -> u64 {
    payload_bytes
        .saturating_add(payload_bytes / 20)
        .saturating_add(1024 * 1024)
}

/// Read-only signature survey.  It reports how many files of each type appear
/// recoverable and how much destination space would be needed.  No payload is
/// written during this phase.
pub fn survey<F>(
    target: &TargetInfo,
    options: &RecoveryOptions,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<Survey, CarveError>
where
    F: FnMut(&RecoverySnapshot),
{
    if options.kinds.is_empty() {
        return Err(CarveError::NoTypes);
    }
    if target.size_bytes == 0 {
        return Err(CarveError::Invalid("target has zero size".to_string()));
    }
    let destination = safety::inspect_destination(target, &options.destination)
        .map_err(|error| CarveError::Safety(error.to_string()))?;

    let started = Instant::now();
    let started_at = util::now_rfc3339();
    let mut notes = vec![
        "Survey is read-only; no files were written.".to_string(),
        "Carving is contiguous: fragmented or overwritten files may be incomplete.".to_string(),
    ];

    let file = target.open_with_mode(false)?.0;
    let max_start = options
        .kinds
        .iter()
        .map(|kind| kind.starts().iter().map(|start| start.len()).max().unwrap_or(0))
        .max()
        .unwrap_or(8) as u64;
    let mut buffer = vec![0u8; (SCAN_CHUNK + max_start) as usize];
    let mut candidates = Vec::new();
    let mut per_type: Vec<TypeStat> = options.kinds.iter().copied().map(TypeStat::new).collect();
    let mut bytes_scanned = 0u64;
    let mut base = 0u64;
    let mut last_emit = Instant::now() - Duration::from_secs(1);
    let mut scan_errors = 0u64;

    while base < target.size_bytes {
        if cancel.load(Ordering::Relaxed) {
            return Err(CarveError::Cancelled);
        }
        let scan_len = (target.size_bytes - base).min(SCAN_CHUNK);
        let read_len = (target.size_bytes - base).min(SCAN_CHUNK + max_start) as usize;
        let read = match read_exact_at(&file, &mut buffer[..read_len], base) {
            Ok(read) => read,
            Err(error) => {
                scan_errors += 1;
                notes.push(format!(
                    "Read error at {}; skipped this window: {error}",
                    util::human_bytes(base)
                ));
                base += scan_len;
                bytes_scanned += scan_len;
                continue;
            }
        };
        let data = &buffer[..read];
        let scan_limit = (scan_len as usize).min(data.len());
        let mut found = Vec::new();

        for kind in &options.kinds {
            for start in kind.starts() {
                for position in memmem::find_iter(data, start) {
                    if position >= scan_limit {
                        break;
                    }
                    let absolute = base + position as u64;
                    let header = &data[position..(position + kind.header_need() as usize).min(data.len())];
                    let mut header_owned = header.to_vec();
                    if header_owned.len() < kind.header_need() as usize {
                        let mut extra = vec![0u8; kind.header_need() as usize];
                        if let Ok(read) = read_exact_at(
                            &file,
                            &mut extra,
                            absolute,
                        ) {
                            header_owned = extra[..read].to_vec();
                        }
                    }
                    if kind.validate(&header_owned) {
                        found.push((absolute, *kind));
                    }
                }
            }
        }

        found.sort_unstable();
        found.dedup();
        for (offset, kind) in found {
            if candidates.len() >= MAX_CANDIDATES {
                notes.push(format!(
                    "Candidate limit ({MAX_CANDIDATES}) reached; survey stopped early."
                ));
                break;
            }
            let limit = options.max_for(kind);
            let end = find_end(&file, target.size_bytes, offset, kind, limit);
            let (size, complete) = match end {
                Ok(Some(end)) => ((end.saturating_sub(offset)), true),
                Ok(None) => (
                    limit
                        .min(target.size_bytes.saturating_sub(offset)),
                    false,
                ),
                Err(error) => {
                    notes.push(format!(
                        "Could not determine the end of a {} candidate at {}: {error}",
                        kind.slug(),
                        util::human_bytes(offset)
                    ));
                    (
                        limit.min(target.size_bytes.saturating_sub(offset)),
                        false,
                    )
                }
            };
            if size < options.min_size {
                continue;
            }
            let candidate = Candidate {
                kind,
                offset,
                size,
                complete,
            };
            if let Some(stat) = per_type.iter_mut().find(|stat| stat.kind == kind) {
                stat.candidates += 1;
                if complete {
                    stat.complete += 1;
                    stat.complete_bytes = stat.complete_bytes.saturating_add(size);
                } else {
                    stat.unclosed += 1;
                    stat.unclosed_bytes = stat.unclosed_bytes.saturating_add(size);
                }
            }
            candidates.push(candidate);
        }

        bytes_scanned += scan_len;
        base += scan_len;

        if last_emit.elapsed() >= Duration::from_millis(80) || base >= target.size_bytes {
            let snapshot = survey_snapshot(
                bytes_scanned,
                target.size_bytes,
                candidates.len() as u64,
                0,
                started,
                false,
            );
            on_progress(&snapshot);
            last_emit = Instant::now();
        }
    }

    if scan_errors > 0 {
        notes.push(format!(
            "{scan_errors} scan window(s) could not be read; results may be incomplete."
        ));
    }

    let complete_bytes: u64 = per_type.iter().map(|stat| stat.complete_bytes).sum();
    let unclosed_bytes: u64 = per_type.iter().map(|stat| stat.unclosed_bytes).sum();
    let complete_candidates: u64 = per_type.iter().map(|stat| stat.complete).sum();
    let unclosed_candidates: u64 = per_type.iter().map(|stat| stat.unclosed).sum();
    let required_bytes = estimate_required(complete_bytes);
    let required_with_truncated_bytes = estimate_required(complete_bytes.saturating_add(unclosed_bytes));
    let duration = started.elapsed();

    let report = SurveyReport {
        schema: REPORT_SCHEMA,
        tool_version: crate::VERSION.to_string(),
        started_at,
        finished_at: util::now_rfc3339(),
        target: target.clone(),
        destination: destination.path.clone(),
        per_type,
        total_candidates: candidates.len() as u64,
        complete_candidates,
        unclosed_candidates,
        complete_bytes,
        unclosed_bytes,
        required_bytes,
        required_with_truncated_bytes,
        free_bytes: destination.free_bytes,
        bytes_scanned,
        duration_ms: duration.as_millis() as u64,
        notes,
    };

    let final_snapshot = survey_snapshot(
        bytes_scanned,
        target.size_bytes,
        candidates.len() as u64,
        0,
        started,
        true,
    );
    on_progress(&final_snapshot);

    Ok(Survey { report, candidates })
}

fn survey_snapshot(
    bytes_done: u64,
    total: u64,
    candidates: u64,
    files_written: u64,
    started: Instant,
    finished: bool,
) -> RecoverySnapshot {
    let elapsed = started.elapsed().as_secs_f64();
    RecoverySnapshot {
        phase: "survey".to_string(),
        bytes_done,
        total_bytes: total,
        percent: if total > 0 {
            (bytes_done as f32 / total as f32) * 100.0
        } else {
            0.0
        },
        candidates_found: candidates,
        files_written,
        bytes_written: 0,
        current_kind: None,
        elapsed_seconds: elapsed,
        speed_bps: if elapsed > 0.0 {
            bytes_done as f64 / elapsed
        } else {
            0.0
        },
        finished,
    }
}

/// Write the candidates selected by a prior survey.  The destination is
/// checked for same-disk conflicts and free space before any file is created.
pub fn extract<F>(
    target: &TargetInfo,
    candidates: &[Candidate],
    options: &RecoveryOptions,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> Result<RecoveryReport, CarveError>
where
    F: FnMut(&RecoverySnapshot),
{
    if candidates.is_empty() {
        return Err(CarveError::Invalid(
            "no candidates to extract; run a survey first".to_string(),
        ));
    }
    let destination = safety::inspect_destination(target, &options.destination)
        .map_err(|error| CarveError::Safety(error.to_string()))?;

    let selected: Vec<&Candidate> = candidates
        .iter()
        .filter(|candidate| options.kinds.contains(&candidate.kind))
        .filter(|candidate| candidate.complete || options.salvage_truncated)
        .collect();
    if selected.is_empty() {
        return Err(CarveError::Invalid(
            "no complete candidates match the selected types (try salvage-truncated)".to_string(),
        ));
    }

    let payload: u64 = selected.iter().map(|candidate| candidate.size).sum();
    let required = estimate_required(payload);
    if let Some(free) = destination.free_bytes {
        if free < required {
            return Err(CarveError::InsufficientSpace {
                required: util::human_bytes(required),
                free: util::human_bytes(free),
            });
        }
    }

    let started = Instant::now();
    let started_at = util::now_rfc3339();
    let source = target.open_with_mode(false)?.0;
    let mut files = Vec::new();
    let mut failures = Vec::new();
    let mut bytes_written = 0u64;
    let mut buffer = vec![0u8; READ_CHUNK as usize];
    let mut last_emit = Instant::now() - Duration::from_secs(1);
    let total = payload.max(1);

    for (index, candidate) in selected.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            return Err(CarveError::Cancelled);
        }
        let path = unique_path(
            &options.destination,
            index + 1,
            candidate.kind,
            candidate.offset,
        );
        let mut output = match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => file,
            Err(error) => {
                failures.push(FailedFile {
                    candidate: (*candidate).clone(),
                    error: format!("{}: {error}", path.display()),
                });
                continue;
            }
        };

        let mut remaining = candidate.size;
        let mut offset = candidate.offset;
        let mut failed = None;
        while remaining > 0 {
            if cancel.load(Ordering::Relaxed) {
                failed = Some("cancelled".to_string());
                break;
            }
            let len = remaining.min(READ_CHUNK) as usize;
            match read_exact_at(&source, &mut buffer[..len], offset) {
                Ok(read) if read > 0 => {
                    if let Err(error) = output.write_all(&buffer[..read]) {
                        failed = Some(format!("write failed: {error}"));
                        break;
                    }
                    remaining -= read as u64;
                    offset += read as u64;
                    bytes_written = bytes_written.saturating_add(read as u64);
                }
                Ok(_) => {
                    failed = Some("unexpected end of source".to_string());
                    break;
                }
                Err(error) => {
                    failed = Some(format!("read failed: {error}"));
                    break;
                }
            }

            if last_emit.elapsed() >= Duration::from_millis(80) {
                let snapshot = RecoverySnapshot {
                    phase: "extract".to_string(),
                    bytes_done: bytes_written,
                    total_bytes: total,
                    percent: (bytes_written as f32 / total as f32) * 100.0,
                    candidates_found: candidates.len() as u64,
                    files_written: files.len() as u64,
                    bytes_written,
                    current_kind: Some(candidate.kind),
                    elapsed_seconds: started.elapsed().as_secs_f64(),
                    speed_bps: {
                        let elapsed = started.elapsed().as_secs_f64();
                        if elapsed > 0.0 {
                            bytes_written as f64 / elapsed
                        } else {
                            0.0
                        }
                    },
                    finished: false,
                };
                on_progress(&snapshot);
                last_emit = Instant::now();
            }
        }

        if let Some(error) = failed {
            drop(output);
            let _ = std::fs::remove_file(&path);
            failures.push(FailedFile {
                candidate: (*candidate).clone(),
                error,
            });
            continue;
        }
        if let Err(error) = output.flush() {
            failures.push(FailedFile {
                candidate: (*candidate).clone(),
                error: format!("flush failed: {error}"),
            });
            let _ = std::fs::remove_file(&path);
            continue;
        }
        files.push(RecoveredFile {
            kind: candidate.kind,
            offset: candidate.offset,
            size: candidate.size,
            path,
            complete: candidate.complete,
        });
    }

    let duration = started.elapsed();
    let manifest_path = options.destination.join("sectorscope-recovery-manifest.json");
    let mut notes = vec![
        "Contiguous carving only; fragmented files may be incomplete.".to_string(),
        "Verify recovered files before deleting or reusing the source.".to_string(),
    ];
    if options.salvage_truncated {
        notes.push("Truncated/unclosed candidates were included with salvage mode.".to_string());
    }
    let report = RecoveryReport {
        schema: REPORT_SCHEMA,
        tool_version: crate::VERSION.to_string(),
        started_at,
        finished_at: util::now_rfc3339(),
        target: target.clone(),
        destination: options.destination.clone(),
        options: options.clone(),
        files,
        failures,
        bytes_written,
        duration_ms: duration.as_millis() as u64,
        required_bytes: required,
        free_bytes_before: destination.free_bytes,
        free_bytes_after: util::free_bytes(&options.destination).ok(),
        manifest_path: manifest_path.clone(),
        notes,
    };
    report::write_json(&manifest_path, &report)?;

    let final_snapshot = RecoverySnapshot {
        phase: "extract".to_string(),
        bytes_done: bytes_written,
        total_bytes: total,
        percent: 100.0,
        candidates_found: candidates.len() as u64,
        files_written: report.files.len() as u64,
        bytes_written,
        current_kind: None,
        elapsed_seconds: duration.as_secs_f64(),
        speed_bps: if duration.as_secs_f64() > 0.0 {
            bytes_written as f64 / duration.as_secs_f64()
        } else {
            0.0
        },
        finished: true,
    };
    on_progress(&final_snapshot);

    Ok(report)
}

fn unique_path(destination: &Path, index: usize, kind: FileKind, offset: u64) -> PathBuf {
    let base = format!(
        "{:06}_{}_{:012}.{}",
        index,
        kind.slug(),
        offset,
        kind.extension()
    );
    let mut path = destination.join(&base);
    if path.exists() {
        let stem = format!(
            "{:06}_{}_{:012}",
            index,
            kind.slug(),
            offset
        );
        for suffix in 1..10_000 {
            path = destination.join(format!("{stem}-{suffix}.{}", kind.extension()));
            if !path.exists() {
                break;
            }
        }
    }
    path
}

fn find_end(
    file: &File,
    total_size: u64,
    candidate_offset: u64,
    kind: FileKind,
    max_size: u64,
) -> io::Result<Option<u64>> {
    let start = candidate_offset
        .saturating_add(kind.starts().iter().map(|s| s.len()).max().unwrap_or(4) as u64);
    let limit = candidate_offset
        .saturating_add(max_size)
        .min(total_size);
    if start >= limit {
        return Ok(None);
    }
    let end = kind.end_marker();
    let overlap = end.len().saturating_sub(1);
    let mut buffer = vec![0u8; READ_CHUNK as usize + overlap];
    let mut position = start;
    while position < limit {
        let desired = ((limit - position).min(READ_CHUNK) as usize + overlap).min(buffer.len());
        let read = read_exact_at(file, &mut buffer[..desired], position)?;
        if read == 0 {
            break;
        }
        if let Some(index) = memmem::find(&buffer[..read], end) {
            let end_offset = position
                .saturating_add(index as u64)
                .saturating_add(end.len() as u64)
                .saturating_add(kind.end_extra())
                .min(total_size);
            return Ok(Some(end_offset));
        }
        if read <= overlap {
            break;
        }
        position += (read - overlap) as u64;
    }
    Ok(None)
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
    let _ = total;
    Ok(done)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn png_blob(size: usize) -> Vec<u8> {
        let mut data = Vec::with_capacity(size);
        data.extend_from_slice(b"\x89PNG\r\n\x1A\n");
        data.extend_from_slice(&[0, 0, 0, 13]);
        data.extend_from_slice(b"IHDR");
        data.extend_from_slice(&[0; 13]);
        while data.len() + 12 < size {
            data.push(0);
        }
        data.extend_from_slice(b"\x00\x00\x00\x00IEND\xAE\x42\x60\x82");
        data
    }

    #[test]
    fn parse_types() {
        let kinds = FileKind::parse_list("jpeg, png,pdf").unwrap();
        assert_eq!(kinds, vec![FileKind::Jpeg, FileKind::Png, FileKind::Pdf]);
        assert!(FileKind::parse_list("bogus").is_err());
    }

    #[test]
    fn survey_and_extract_png() {
        let dir = tempfile::tempdir().unwrap();
        let source_path = dir.path().join("source.img");
        let mut source = File::create(&source_path).unwrap();
        source.write_all(&vec![0u8; 4096]).unwrap();
        let blob = png_blob(1024);
        source.write_all(&blob).unwrap();
        source.write_all(&vec![0u8; 4096]).unwrap();
        source.flush().unwrap();
        drop(source);

        let target = crate::device::inspect_target(&source_path).unwrap();
        let dest = dir.path().join("recovered");
        std::fs::create_dir(&dest).unwrap();
        let options = RecoveryOptions::new(vec![FileKind::Png], dest.clone());
        let cancel = AtomicBool::new(false);
        let survey = survey(&target, &options, &cancel, |_| {}).unwrap();
        assert_eq!(survey.report.per_type[0].complete, 1);
        assert_eq!(survey.candidates.len(), 1);
        assert!(survey.candidates[0].complete);
        assert!(survey.report.required_bytes > 0);

        let report = extract(&target, &survey.candidates, &options, &cancel, |_| {}).unwrap();
        assert_eq!(report.files.len(), 1);
        assert!(report.files[0].path.exists());
        assert!(report.manifest_path.exists());
    }
}
