//! Read-only hex/ASCII dump of a small region of a device or image.
//!
//! The reader is intentionally buffered (not `O_DIRECT`): a hex view starts at
//! an arbitrary byte offset, and `O_DIRECT` only accepts sector-aligned reads.
//! It never writes to the source and caps a single window at [`MAX_WINDOW`] so
//! a typo in a length field cannot allocate an unbounded buffer.

use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

use crate::device::TargetInfo;

/// Default number of bytes shown by the GUI and CLI.
pub const DEFAULT_WINDOW: u64 = 512;

/// Hard cap for one dump request (1 MiB).
pub const MAX_WINDOW: u64 = 1024 * 1024;

/// Maximum supported bytes per line.
pub const MAX_WIDTH: usize = 64;

/// A request for a read-only window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HexRequest {
    pub offset: u64,
    /// Requested byte count. Clamped to [`MAX_WINDOW`].
    pub length: u64,
    /// Bytes shown per line. Clamped to `1..=MAX_WIDTH`.
    pub width: usize,
}

impl Default for HexRequest {
    fn default() -> Self {
        Self {
            offset: 0,
            length: DEFAULT_WINDOW,
            width: 16,
        }
    }
}

impl HexRequest {
    pub fn new(offset: u64, length: u64) -> Self {
        Self {
            offset,
            length,
            width: 16,
        }
    }
}

/// One line of the dump.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HexRow {
    pub offset: u64,
    pub bytes: Vec<u8>,
    pub ascii: String,
}

/// A complete (possibly short) read-only window.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HexDump {
    pub path: PathBuf,
    /// Start offset of the first byte in `rows`.
    pub offset: u64,
    /// Effective requested length after the safety cap.
    pub requested: u64,
    pub bytes_read: u64,
    pub width: usize,
    /// True when fewer bytes were available than requested (end of media or a
    /// partial read error).
    pub truncated: bool,
    /// Non-fatal notes, such as a clamped window or an offset past the end.
    pub notes: Vec<String>,
    /// Set when the operating system returned an error after some bytes were
    /// already read. The bytes read before the error are still shown.
    pub error: Option<String>,
    pub rows: Vec<HexRow>,
}

/// Read a window from `target` without writing to it.
///
/// Open and seek failures are returned as `io::Error`; read failures after a
/// partial transfer are recorded in [`HexDump::error`] so the caller can still
/// show the bytes that were recovered.
pub fn read(target: &TargetInfo, request: &HexRequest) -> io::Result<HexDump> {
    let width = request.width.clamp(1, MAX_WIDTH);
    let mut notes = Vec::new();

    let requested = request.length.min(MAX_WINDOW);
    if request.length > MAX_WINDOW {
        notes.push(format!(
            "Window capped at {} bytes per read.",
            crate::util::human_bytes_iec(MAX_WINDOW)
        ));
    }

    let mut length = requested;
    if target.size_bytes > 0 {
        if request.offset >= target.size_bytes {
            notes.push(format!(
                "Offset is at or past the end of the target ({}).",
                crate::util::human_bytes(target.size_bytes)
            ));
            length = 0;
        } else {
            let remaining = target.size_bytes - request.offset;
            if remaining < length {
                length = remaining;
            }
        }
    }

    let mut buffer = vec![0u8; length as usize];
    let mut filled = 0usize;
    let mut error = None;

    if !buffer.is_empty() {
        let mut file = OpenOptions::new().read(true).open(&target.path)?;
        file.seek(SeekFrom::Start(request.offset))?;
        while filled < buffer.len() {
            match file.read(&mut buffer[filled..]) {
                Ok(0) => break,
                Ok(read) => filled += read,
                Err(interrupted) if interrupted.kind() == io::ErrorKind::Interrupted => continue,
                Err(other) => {
                    error = Some(other.to_string());
                    break;
                }
            }
        }
        buffer.truncate(filled);
    }

    let rows = buffer
        .chunks(width)
        .enumerate()
        .map(|(index, chunk)| HexRow {
            offset: request.offset + (index * width) as u64,
            bytes: chunk.to_vec(),
            ascii: ascii_string(chunk),
        })
        .collect();

    let bytes_read = buffer.len() as u64;
    let truncated = bytes_read < requested;

    Ok(HexDump {
        path: target.path.clone(),
        offset: request.offset,
        requested,
        bytes_read,
        width,
        truncated,
        notes,
        error,
        rows,
    })
}

/// Map one byte to the character shown in the ASCII gutter.
pub fn ascii_byte(byte: u8) -> char {
    if is_printable_ascii(byte) {
        byte as char
    } else {
        '.'
    }
}

/// True for printable 7-bit ASCII (`0x20..=0x7e`).
pub fn is_printable_ascii(byte: u8) -> bool {
    (0x20..=0x7e).contains(&byte)
}

fn ascii_string(bytes: &[u8]) -> String {
    bytes.iter().copied().map(ascii_byte).collect()
}

/// Default search span for the ASCII finder (16 MiB).
pub const DEFAULT_FIND_BYTES: u64 = 16 * 1024 * 1024;

/// Hard cap for one ASCII search (4 GiB).
pub const MAX_FIND_BYTES: u64 = 4 * 1024 * 1024 * 1024;

const FIND_CHUNK: usize = 1024 * 1024;
const FIND_CONTEXT: usize = 48;

/// A bounded, read-only ASCII search request.
#[derive(Debug, Clone)]
pub struct FindRequest {
    /// First byte to search.
    pub start: u64,
    /// Bytes to search from `start`; clamped to [`MAX_FIND_BYTES`].
    pub max_bytes: u64,
    /// Literal text to find. When empty, printable ASCII runs are extracted.
    pub needle: String,
    /// Minimum run length when `needle` is empty.
    pub min_run: usize,
    /// Case-insensitive literal matching.
    pub ignore_case: bool,
    /// Stop after this many hits (0 = unlimited, capped at 10,000).
    pub limit: usize,
}

impl Default for FindRequest {
    fn default() -> Self {
        Self {
            start: 0,
            max_bytes: DEFAULT_FIND_BYTES,
            needle: String::new(),
            min_run: 4,
            ignore_case: false,
            limit: 200,
        }
    }
}

/// One match: a literal occurrence or a printable run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FindHit {
    pub offset: u64,
    pub length: u64,
    pub text: String,
}

/// Progress for a long ASCII search.
#[derive(Debug, Clone)]
pub struct FindProgress {
    pub bytes_done: u64,
    pub total_bytes: u64,
    pub hits: usize,
    pub finished: bool,
    pub cancelled: bool,
}

/// Result of an ASCII search.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FindReport {
    pub path: PathBuf,
    pub start: u64,
    pub bytes_scanned: u64,
    pub span: u64,
    /// True when the whole requested span was searched.
    pub complete: bool,
    pub cancelled: bool,
    pub stopped_by_limit: bool,
    pub needle: String,
    pub hits: Vec<FindHit>,
    pub notes: Vec<String>,
}

/// Search a target for literal ASCII text, or for printable ASCII runs when the
/// needle is empty. Reads at most [`MAX_FIND_BYTES`] and never writes.
pub fn find<F>(
    target: &TargetInfo,
    request: &FindRequest,
    cancel: &AtomicBool,
    mut on_progress: F,
) -> io::Result<FindReport>
where
    F: FnMut(&FindProgress),
{
    let mut notes = Vec::new();
    let span = request.max_bytes.min(MAX_FIND_BYTES);
    if request.max_bytes > MAX_FIND_BYTES {
        notes.push(format!(
            "Search capped at {}.",
            crate::util::human_bytes_iec(MAX_FIND_BYTES)
        ));
    }
    let available = target.size_bytes.saturating_sub(request.start);
    let span = span.min(available);
    let limit = if request.limit == 0 {
        10_000
    } else {
        request.limit.min(10_000)
    };

    let needle: Vec<u8> = if request.ignore_case {
        request.needle.to_ascii_lowercase().into_bytes()
    } else {
        request.needle.clone().into_bytes()
    };
    let literal = !request.needle.is_empty();
    let overlap = needle.len().saturating_sub(1);

    let mut hits: Vec<FindHit> = Vec::new();
    let mut run_start: Option<u64> = None;
    let mut run: Vec<u8> = Vec::new();
    let mut carry: Vec<u8> = Vec::new();
    let mut bytes_scanned = 0u64;
    let mut cancelled = false;
    let mut stopped_by_limit = false;

    if span > 0 {
        let mut file = OpenOptions::new().read(true).open(&target.path)?;
        file.seek(SeekFrom::Start(request.start))?;
        let mut buffer = vec![0u8; FIND_CHUNK];
        while bytes_scanned < span {
            if cancel.load(Ordering::Relaxed) {
                cancelled = true;
                break;
            }
            let want = (span - bytes_scanned).min(FIND_CHUNK as u64) as usize;
            let read = match file.read(&mut buffer[..want]) {
                Ok(0) => break,
                Ok(read) => read,
                Err(interrupted) if interrupted.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    notes.push(format!(
                        "read stopped after {} byte(s): {error}",
                        bytes_scanned
                    ));
                    break;
                }
            };
            let chunk_start = request.start + bytes_scanned;
            let mut combined = Vec::with_capacity(carry.len() + read);
            combined.extend_from_slice(&carry);
            combined.extend_from_slice(&buffer[..read]);
            let base = chunk_start
                .saturating_sub(carry.len() as u64)
                .max(request.start);

            if literal {
                let haystack: Vec<u8> = if request.ignore_case {
                    combined
                        .iter()
                        .map(|byte| byte.to_ascii_lowercase())
                        .collect()
                } else {
                    combined.clone()
                };
                let mut from = 0usize;
                while from + needle.len() <= haystack.len() {
                    let Some(found) = haystack[from..]
                        .windows(needle.len())
                        .position(|window| window == needle.as_slice())
                    else {
                        break;
                    };
                    let index = from + found;
                    let offset = base + index as u64;
                    let end_offset = offset + needle.len() as u64;
                    // Record a hit only when it is fully available now and was
                    // not already complete in the previous chunk (a hit that
                    // starts in the carry and crosses the boundary is new).
                    if offset >= request.start
                        && end_offset > chunk_start
                        && end_offset <= chunk_start + read as u64
                    {
                        let end = (index + needle.len() + FIND_CONTEXT).min(combined.len());
                        let text = combined[index..end]
                            .iter()
                            .copied()
                            .take_while(|byte| is_printable_ascii(*byte))
                            .map(|byte| byte as char)
                            .collect::<String>();
                        hits.push(FindHit {
                            offset,
                            length: needle.len() as u64,
                            text,
                        });
                        if hits.len() >= limit {
                            stopped_by_limit = true;
                            break;
                        }
                    }
                    from = index + 1;
                }
            } else {
                for (index, byte) in combined.iter().enumerate() {
                    let offset = base + index as u64;
                    if is_printable_ascii(*byte) {
                        if run_start.is_none() {
                            run_start = Some(offset);
                        }
                        if run.len() < 4096 {
                            run.push(*byte);
                        }
                    } else if run_start.is_some() {
                        if run.len() >= request.min_run.max(1) {
                            let start = run_start.unwrap_or(offset);
                            hits.push(FindHit {
                                offset: start,
                                length: run.len() as u64,
                                text: String::from_utf8_lossy(&run).to_string(),
                            });
                            run.clear();
                        } else {
                            run.clear();
                        }
                        run_start = None;
                        if hits.len() >= limit {
                            stopped_by_limit = true;
                            break;
                        }
                    }
                }
            }

            bytes_scanned += read as u64;
            if overlap > 0 && read >= overlap {
                carry = combined[combined.len() - overlap..].to_vec();
            } else {
                carry.clear();
            }
            on_progress(&FindProgress {
                bytes_done: bytes_scanned,
                total_bytes: span,
                hits: hits.len(),
                finished: false,
                cancelled: false,
            });
            if stopped_by_limit {
                break;
            }
        }
        if !literal {
            if let Some(start) = run_start.take() {
                if run.len() >= request.min_run.max(1) {
                    hits.push(FindHit {
                        offset: start,
                        length: run.len() as u64,
                        text: String::from_utf8_lossy(&run).to_string(),
                    });
                }
            }
        }
    }

    let complete = !cancelled && !stopped_by_limit && bytes_scanned >= span;
    on_progress(&FindProgress {
        bytes_done: bytes_scanned,
        total_bytes: span,
        hits: hits.len(),
        finished: true,
        cancelled,
    });

    Ok(FindReport {
        path: target.path.clone(),
        start: request.start,
        bytes_scanned,
        span,
        complete,
        cancelled,
        stopped_by_limit,
        needle: request.needle.clone(),
        hits,
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn reads_requested_window_and_builds_rows() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        let data: Vec<u8> = (0..=255u8).collect();
        file.write_all(&data).unwrap();
        file.flush().unwrap();

        let target = crate::device::inspect_target(file.path()).unwrap();
        let request = HexRequest {
            offset: 16,
            length: 32,
            width: 16,
        };
        let dump = read(&target, &request).unwrap();

        assert_eq!(dump.offset, 16);
        assert_eq!(dump.bytes_read, 32);
        assert_eq!(dump.rows.len(), 2);
        assert_eq!(dump.rows[0].offset, 16);
        assert_eq!(dump.rows[1].offset, 32);
        assert_eq!(dump.rows[0].bytes[0], 0x10);
        assert!(!dump.truncated);
        assert!(dump.error.is_none());
    }

    #[test]
    fn short_read_at_end_is_marked_truncated() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"hello").unwrap();
        file.flush().unwrap();

        let target = crate::device::inspect_target(file.path()).unwrap();
        let request = HexRequest {
            offset: 2,
            length: 64,
            width: 16,
        };
        let dump = read(&target, &request).unwrap();

        assert_eq!(dump.bytes_read, 3);
        assert!(dump.truncated);
        assert_eq!(dump.rows[0].ascii, "llo");
    }

    #[test]
    fn offset_past_end_is_empty_with_note() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&[0u8; 8]).unwrap();
        file.flush().unwrap();

        let target = crate::device::inspect_target(file.path()).unwrap();
        let request = HexRequest::new(4096, 512);
        let dump = read(&target, &request).unwrap();

        assert_eq!(dump.bytes_read, 0);
        assert!(dump.rows.is_empty());
        assert!(dump.truncated);
        assert!(dump.notes.iter().any(|note| note.contains("past the end")));
    }

    #[test]
    fn ascii_maps_non_printable_bytes_to_dot() {
        assert_eq!(ascii_byte(b'A'), 'A');
        assert_eq!(ascii_byte(0), '.');
        assert_eq!(ascii_byte(0xff), '.');
        assert_eq!(ascii_string(&[b'h', b'i', 0x00, 0x7f]), "hi..");
    }

    fn target_from(bytes: &[u8]) -> (tempfile::NamedTempFile, TargetInfo) {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(bytes).unwrap();
        file.flush().unwrap();
        let target = crate::device::inspect_target(file.path()).unwrap();
        (file, target)
    }

    #[test]
    fn finds_literal_ascii_and_respects_case() {
        let data = b"\x00\x01Hello World\x00hello world\x00".to_vec();
        let (_file, target) = target_from(&data);
        let cancel = AtomicBool::new(false);

        let request = FindRequest {
            needle: "Hello World".to_string(),
            ..Default::default()
        };
        let report = find(&target, &request, &cancel, |_| {}).unwrap();
        assert_eq!(report.hits.len(), 1);
        assert_eq!(report.hits[0].offset, 2);
        assert_eq!(report.hits[0].length, 11);
        assert!(report.complete);

        let request = FindRequest {
            needle: "hello world".to_string(),
            ignore_case: true,
            ..Default::default()
        };
        let report = find(&target, &request, &cancel, |_| {}).unwrap();
        assert_eq!(report.hits.len(), 2);
    }

    #[test]
    fn finds_literal_across_a_chunk_boundary() {
        let mut data = vec![b'.'; FIND_CHUNK + 16];
        let marker = b"boundary-marker";
        let start = FIND_CHUNK - 5;
        data[start..start + marker.len()].copy_from_slice(marker);
        let (_file, target) = target_from(&data);
        let cancel = AtomicBool::new(false);
        let request = FindRequest {
            needle: String::from_utf8(marker.to_vec()).unwrap(),
            max_bytes: data.len() as u64,
            ..Default::default()
        };
        let report = find(&target, &request, &cancel, |_| {}).unwrap();
        assert_eq!(report.hits.len(), 1);
        assert_eq!(report.hits[0].offset, start as u64);
    }

    #[test]
    fn extracts_printable_runs_with_a_minimum_length() {
        let data = b"\x00hello\x00world\x00ab\x00long enough run\xff".to_vec();
        let (_file, target) = target_from(&data);
        let cancel = AtomicBool::new(false);
        let request = FindRequest {
            needle: String::new(),
            min_run: 3,
            ..Default::default()
        };
        let report = find(&target, &request, &cancel, |_| {}).unwrap();
        let texts: Vec<&str> = report.hits.iter().map(|hit| hit.text.as_str()).collect();
        assert_eq!(texts, vec!["hello", "world", "long enough run"]);
        assert_eq!(report.hits[0].offset, 1);
    }

    #[test]
    fn stops_at_the_hit_limit_and_reports_cancellation() {
        let data = b"A A A A A A A A".to_vec();
        let (_file, target) = target_from(&data);
        let cancel = AtomicBool::new(false);
        let request = FindRequest {
            needle: "A".to_string(),
            limit: 3,
            ..Default::default()
        };
        let report = find(&target, &request, &cancel, |_| {}).unwrap();
        assert_eq!(report.hits.len(), 3);
        assert!(report.stopped_by_limit);
        assert!(!report.complete);

        cancel.store(true, Ordering::Relaxed);
        let request = FindRequest {
            needle: "A".to_string(),
            ..Default::default()
        };
        let report = find(&target, &request, &cancel, |_| {}).unwrap();
        assert!(report.cancelled);
        assert!(report.hits.is_empty());
    }
}
