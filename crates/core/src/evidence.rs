//! Evidence bundles.
//!
//! A bundle is a single folder that holds the artifacts produced during a
//! recovery session — scan reports, image maps, partition and impact reports,
//! salvage plans/manifests, verification results and live SMART snapshots —
//! together with a checksummed index and a human-readable README.
//!
//! Collecting is read-only for every source and writes only into the chosen
//! destination. Each file is copied through a temporary name, synced, and
//! renamed, so an interrupted collection never leaves a half-written artifact.

use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::device::TargetInfo;
use crate::report;
use crate::util;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceKind {
    Scan,
    ImageMap,
    Partition,
    SalvagePlan,
    SalvageManifest,
    Impact,
    Triage,
    Smart,
    Verify,
    History,
    Other,
}

impl EvidenceKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Scan => "surface scan",
            Self::ImageMap => "image map",
            Self::Partition => "partition report",
            Self::SalvagePlan => "salvage plan",
            Self::SalvageManifest => "salvage manifest",
            Self::Impact => "impact report",
            Self::Triage => "triage report",
            Self::Smart => "SMART snapshot",
            Self::Verify => "export verification",
            Self::History => "health history",
            Self::Other => "other artifact",
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            Self::Scan => "scan",
            Self::ImageMap => "image-map",
            Self::Partition => "partitions",
            Self::SalvagePlan => "salvage-plan",
            Self::SalvageManifest => "salvage-manifest",
            Self::Impact => "impact",
            Self::Triage => "triage",
            Self::Smart => "smart",
            Self::Verify => "verify",
            Self::History => "history",
            Self::Other => "artifact",
        }
    }
}

/// One artifact to include.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvidenceSource {
    pub kind: EvidenceKind,
    /// Short human label shown in the README, for example "scan before imaging".
    pub label: String,
    pub path: PathBuf,
}

impl EvidenceSource {
    pub fn new(kind: EvidenceKind, path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let label = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| kind.label().to_string());
        Self { kind, label, path }
    }

    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvidenceEntry {
    pub name: String,
    pub kind: EvidenceKind,
    pub label: String,
    pub source: PathBuf,
    pub bytes: u64,
    pub crc32: u32,
    /// True when the artifact already lived in the destination and was hashed
    /// in place instead of being copied onto itself.
    pub in_place: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvidenceBundle {
    pub schema: u32,
    pub tool_version: String,
    pub created_at: String,
    pub target: TargetInfo,
    pub destination: PathBuf,
    pub entries: Vec<EvidenceEntry>,
    pub total_bytes: u64,
    pub warnings: Vec<String>,
    pub notes: Vec<String>,
}

impl EvidenceBundle {
    pub fn index_path(&self) -> PathBuf {
        self.destination.join("sectorscope-evidence.json")
    }

    pub fn readme_path(&self) -> PathBuf {
        self.destination.join("README.md")
    }
}

/// Copy `sources` into `destination`, then write the index and README.
///
/// Missing sources are recorded as warnings rather than aborting the bundle, so
/// one stale path cannot lose the artifacts that are still available.
pub fn collect(
    target: &TargetInfo,
    destination: &Path,
    sources: &[EvidenceSource],
) -> io::Result<EvidenceBundle> {
    fs::create_dir_all(destination)?;
    let mut entries: Vec<EvidenceEntry> = Vec::new();
    let mut warnings = Vec::new();
    let mut total_bytes = 0u64;

    for source in sources {
        if !source.path.is_file() {
            warnings.push(format!(
                "{} is missing: {}",
                source.kind.label(),
                source.path.display()
            ));
            continue;
        }
        let file_name = source
            .path
            .file_name()
            .map(|name| safe_name(&name.to_string_lossy()))
            .unwrap_or_else(|| "artifact".to_string());
        let base = format!("{}-{}", source.kind.prefix(), file_name);
        let in_place = source
            .path
            .parent()
            .map(|parent| same_path(parent, destination))
            .unwrap_or(false);

        if in_place {
            let (bytes, crc32) = hash_file(&source.path)?;
            entries.push(EvidenceEntry {
                name: file_name,
                kind: source.kind,
                label: source.label.clone(),
                source: source.path.clone(),
                bytes,
                crc32,
                in_place: true,
            });
            total_bytes = total_bytes.saturating_add(bytes);
            continue;
        }

        let mut name = base.clone();
        let mut suffix = 1u32;
        loop {
            let destination_path = destination.join(&name);
            if !destination_path.exists() {
                break;
            }
            suffix += 1;
            name = append_suffix(&base, suffix);
            if suffix > 10_000 {
                warnings.push(format!(
                    "too many name collisions for {}; skipped",
                    source.path.display()
                ));
                break;
            }
        }
        if suffix > 10_000 {
            continue;
        }
        let destination_path = destination.join(&name);
        let (bytes, crc32) = copy_file(&source.path, &destination_path)?;
        total_bytes = total_bytes.saturating_add(bytes);
        entries.push(EvidenceEntry {
            name,
            kind: source.kind,
            label: source.label.clone(),
            source: source.path.clone(),
            bytes,
            crc32,
            in_place: false,
        });
    }

    if entries.is_empty() {
        warnings.push("the bundle contains no artifacts".to_string());
    }

    let mut bundle = EvidenceBundle {
        schema: crate::REPORT_SCHEMA,
        tool_version: crate::VERSION.to_string(),
        created_at: util::now_rfc3339(),
        target: target.clone(),
        destination: destination.to_path_buf(),
        entries,
        total_bytes,
        warnings,
        notes: vec![
            "Every artifact was copied read-only from its source.".to_string(),
            "CRC32 values cover the copy stored in this bundle.".to_string(),
            "Keep this folder with the exported tree; together they are the evidence trail."
                .to_string(),
        ],
    };

    report::write_json(&bundle.index_path(), &bundle)?;
    write_readme(&bundle)?;

    // Make the index itself part of the trail on the next collection without
    // changing this bundle's entry list.
    bundle.notes.push(format!(
        "Index: {}",
        bundle.index_path().display()
    ));
    Ok(bundle)
}

fn same_path(left: &Path, right: &Path) -> bool {
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

fn append_suffix(base: &str, suffix: u32) -> String {
    match base.rsplit_once('.') {
        Some((stem, extension)) => format!("{stem}-{suffix}.{extension}"),
        None => format!("{base}-{suffix}"),
    }
}

fn safe_name(value: &str) -> String {
    let mut result = String::with_capacity(value.len());
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
            result.push(ch);
        } else {
            result.push('_');
        }
    }
    if result.is_empty() {
        "artifact".to_string()
    } else {
        result
    }
}

/// Copy a file through a `.part` name, sync it, and rename it into place.
fn copy_file(source: &Path, destination: &Path) -> io::Result<(u64, u32)> {
    let input = File::open(source)?;
    let mut reader = BufReader::new(input);
    let part = destination.with_extension(format!("part-{}", std::process::id()));
    let mut output = BufWriter::new(File::create(&part)?);
    let mut buffer = vec![0u8; 256 * 1024];
    let mut bytes = 0u64;
    let mut crc = Crc32::new();
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                let _ = fs::remove_file(&part);
                return Err(error);
            }
        };
        crc.update(&buffer[..read]);
        if let Err(error) = output.write_all(&buffer[..read]) {
            let _ = fs::remove_file(&part);
            return Err(error);
        }
        bytes += read as u64;
    }
    output.flush()?;
    output.get_ref().sync_all()?;
    drop(output);
    fs::rename(&part, destination)?;
    Ok((bytes, crc.finish()))
}

fn hash_file(path: &Path) -> io::Result<(u64, u32)> {
    let input = File::open(path)?;
    let mut reader = BufReader::new(input);
    let mut buffer = vec![0u8; 256 * 1024];
    let mut bytes = 0u64;
    let mut crc = Crc32::new();
    loop {
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        crc.update(&buffer[..read]);
        bytes += read as u64;
    }
    Ok((bytes, crc.finish()))
}

struct Crc32 {
    value: u32,
}

impl Crc32 {
    fn new() -> Self {
        Self { value: 0xFFFF_FFFF }
    }

    fn update(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.value ^= u32::from(*byte);
            for _ in 0..8 {
                let mask = (self.value & 1).wrapping_neg();
                self.value = (self.value >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
    }

    fn finish(self) -> u32 {
        !self.value
    }
}

fn write_readme(bundle: &EvidenceBundle) -> io::Result<()> {
    let mut text = String::new();
    text.push_str("# SectorScope evidence bundle\n\n");
    text.push_str(&format!(
        "Created **{}** by SectorScope {}.\n\n",
        bundle.created_at, bundle.tool_version
    ));
    text.push_str("## Source\n\n");
    text.push_str(&format!(
        "- Path: `{}`\n- Description: {}\n- Size: {}\n",
        bundle.target.path.display(),
        bundle.target.display_name(),
        util::human_bytes(bundle.target.size_bytes)
    ));
    if let Some(model) = &bundle.target.model {
        text.push_str(&format!("- Model: {model}\n"));
    }
    if let Some(serial) = &bundle.target.serial {
        text.push_str(&format!("- Serial: {serial}\n"));
    }
    text.push_str("\n## Artifacts\n\n");
    text.push_str("| File | Label | Kind | Bytes | CRC32 |\n| --- | --- | --- | ---: | --- |\n");
    for entry in &bundle.entries {
        text.push_str(&format!(
            "| `{}` | {} | {} | {} | `{:08x}` |\n",
            entry.name,
            entry.label.replace('|', "\\|"),
            entry.kind.label(),
            entry.bytes,
            entry.crc32
        ));
    }
    text.push_str(&format!(
        "\nTotal: {} in {} artifact(s).\n",
        util::human_bytes(bundle.total_bytes),
        bundle.entries.len()
    ));
    if !bundle.warnings.is_empty() {
        text.push_str("\n## Warnings\n\n");
        for warning in &bundle.warnings {
            text.push_str(&format!("- {warning}\n"));
        }
    }
    text.push_str("\n## How to read this\n\n");
    text.push_str(
        "Each artifact keeps its own `schema` and `tool_version`. CRC32 values here \
         describe the copy in this folder, not the original location. The source was \
         opened read-only; nothing in this bundle was written back to it.\n\n",
    );
    text.push_str(
        "Suggested order: read the scan or image map first, then the partition and \
         impact reports, then the salvage plan/manifest, then the verification report. \
         The exported file tree is kept separately because it is much larger; move it \
         next to this folder and record the new location.\n",
    );
    fs::write(bundle.readme_path(), text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn target_for(path: &Path) -> TargetInfo {
        crate::device::inspect_target(path).unwrap()
    }

    #[test]
    fn copies_artifacts_with_checksums_and_writes_an_index() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("target.img");
        std::fs::write(&source, vec![0u8; 4096]).unwrap();
        let scan = dir.path().join("scan.json");
        std::fs::write(&scan, br#"{"schema":1}"#).unwrap();
        let map = dir.path().join("scan.json"); // same name, different kind
        let destination = dir.path().join("bundle");
        let target = target_for(&source);

        let sources = vec![
            EvidenceSource::new(EvidenceKind::Scan, &scan).with_label("first scan"),
            EvidenceSource::new(EvidenceKind::ImageMap, &map),
        ];
        let bundle = collect(&target, &destination, &sources).unwrap();
        assert_eq!(bundle.entries.len(), 2);
        assert!(bundle.index_path().exists());
        assert!(bundle.readme_path().exists());
        assert_eq!(bundle.entries[0].name, "scan-scan.json");
        assert_eq!(bundle.entries[1].name, "image-map-scan.json");
        assert_eq!(bundle.entries[0].crc32, bundle.entries[1].crc32);
        let readme = std::fs::read_to_string(bundle.readme_path()).unwrap();
        assert!(readme.contains("first scan"));
        assert!(readme.contains("scan-scan.json"));
    }

    #[test]
    fn records_missing_sources_and_keeps_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("target.img");
        std::fs::write(&source, vec![0u8; 1024]).unwrap();
        let present = dir.path().join("present.json");
        std::fs::write(&present, b"{}").unwrap();
        let target = target_for(&source);
        let sources = vec![
            EvidenceSource::new(EvidenceKind::Scan, dir.path().join("absent.json")),
            EvidenceSource::new(EvidenceKind::Impact, &present),
        ];
        let bundle = collect(&target, &dir.path().join("bundle"), &sources).unwrap();
        assert_eq!(bundle.entries.len(), 1);
        assert_eq!(bundle.warnings.len(), 1);
        assert!(bundle.warnings[0].contains("missing"));
    }

    #[test]
    fn hashes_an_artifact_that_already_lives_in_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("target.img");
        std::fs::write(&source, vec![0u8; 512]).unwrap();
        let target = target_for(&source);
        let destination = dir.path().join("bundle");
        std::fs::create_dir(&destination).unwrap();
        let in_place = destination.join("verify-manifest.json");
        let mut file = std::fs::File::create(&in_place).unwrap();
        file.write_all(b"{\"schema\":1}").unwrap();
        file.sync_all().unwrap();

        let sources = vec![EvidenceSource::new(EvidenceKind::Verify, &in_place)];
        let bundle = collect(&target, &destination, &sources).unwrap();
        assert_eq!(bundle.entries.len(), 1);
        assert!(bundle.entries[0].in_place);
        assert_eq!(bundle.entries[0].bytes, 12);
    }
}
