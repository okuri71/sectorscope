//! Read-only hex/ASCII dump of a small region of a device or image.
//!
//! The reader is intentionally buffered (not `O_DIRECT`): a hex view starts at
//! an arbitrary byte offset, and `O_DIRECT` only accepts sector-aligned reads.
//! It never writes to the source and caps a single window at [`MAX_WINDOW`] so
//! a typo in a length field cannot allocate an unbounded buffer.

use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::PathBuf;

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
}
