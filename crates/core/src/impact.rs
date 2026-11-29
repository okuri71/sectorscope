//! Map unreadable and slow media ranges onto named files.
//!
//! A scan or image map records *where* the media failed. A filesystem plan
//! records *which clusters* each file owns. This module joins the two so a
//! person can see that, for example, `holiday/IMG_2043.JPG` straddles two bad
//! sectors, without opening the filesystem again.

use serde::{Deserialize, Serialize};

use crate::fat::{EntryKind, SalvagePlan};
use crate::image::ImageMap;
use crate::scan::ScanReport;
use crate::util;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpanKind {
    Bad,
    Slow,
}

impl SpanKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Bad => "bad",
            Self::Slow => "slow",
        }
    }
}

/// A media range that may affect files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaSpan {
    pub offset: u64,
    pub length: u64,
    pub kind: SpanKind,
}

impl MediaSpan {
    pub fn end(&self) -> u64 {
        self.offset.saturating_add(self.length)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImpactState {
    Intact,
    Slow,
    Damaged,
    Destroyed,
}

impl ImpactState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Intact => "intact",
            Self::Slow => "slow",
            Self::Damaged => "damaged",
            Self::Destroyed => "destroyed",
        }
    }
}

/// One intersection between a file's cluster run and a media span.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImpactHit {
    pub offset: u64,
    pub length: u64,
    pub overlap: u64,
    pub file_offset: u64,
    pub kind: SpanKind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileImpact {
    pub id: usize,
    pub path: String,
    pub kind: EntryKind,
    pub fat_state: crate::fat::EntryState,
    pub declared_size: u64,
    pub recoverable_size: u64,
    pub bad_bytes: u64,
    pub slow_bytes: u64,
    pub state: ImpactState,
    pub hits: Vec<ImpactHit>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImpactOptions {
    /// Treat slow ranges as hits too (default true).
    pub include_slow: bool,
    /// Include files with no bad or slow bytes in the report.
    pub include_intact: bool,
}

impl Default for ImpactOptions {
    fn default() -> Self {
        Self {
            include_slow: true,
            include_intact: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImpactReport {
    pub schema: u32,
    pub tool_version: String,
    pub generated_at: String,
    pub source: crate::device::TargetInfo,
    pub filesystem: String,
    pub options: ImpactOptions,
    pub spans: Vec<MediaSpan>,
    pub files: Vec<FileImpact>,
    pub affected_files: u64,
    pub bad_files: u64,
    pub slow_files: u64,
    pub bad_bytes: u64,
    pub slow_bytes: u64,
    pub unassigned_bad_bytes: u64,
    pub unassigned_slow_bytes: u64,
    pub notes: Vec<String>,
}

pub fn spans_from_scan(report: &ScanReport, include_slow: bool) -> Vec<MediaSpan> {
    let mut spans: Vec<MediaSpan> = report
        .bad_ranges
        .iter()
        .map(|range| MediaSpan {
            offset: range.offset,
            length: range.length,
            kind: SpanKind::Bad,
        })
        .collect();
    if include_slow {
        spans.extend(report.slow_ranges.iter().map(|range| MediaSpan {
            offset: range.offset,
            length: range.length,
            kind: SpanKind::Slow,
        }));
    }
    spans.sort_by_key(|span| span.offset);
    spans
}

pub fn spans_from_image_map(map: &ImageMap) -> Vec<MediaSpan> {
    let mut spans: Vec<MediaSpan> = map
        .bad_ranges
        .iter()
        .map(|range| MediaSpan {
            offset: range.offset,
            length: range.length,
            kind: SpanKind::Bad,
        })
        .collect();
    spans.sort_by_key(|span| span.offset);
    spans
}

fn intersect(start: u64, length: u64, span: &MediaSpan) -> Option<(u64, u64)> {
    let end = start.saturating_add(length);
    let hit_start = start.max(span.offset);
    let hit_end = end.min(span.end());
    if hit_end > hit_start {
        Some((hit_start, hit_end - hit_start))
    } else {
        None
    }
}

/// Join a salvage plan with media spans.
pub fn from_plan(plan: &SalvagePlan, spans: &[MediaSpan], options: &ImpactOptions) -> ImpactReport {
    let cluster_size = plan.fat.cluster_size as u64;
    let mut files: Vec<FileImpact> = Vec::new();

    for entry in &plan.entries {
        let mut hits = Vec::new();
        let mut bad_bytes = 0u64;
        let mut slow_bytes = 0u64;
        let mut run_base = 0u64;
        for run in &entry.runs {
            let run_length = run.count as u64 * cluster_size;
            if run.start == 0 {
                // Sparse hole in an ext4 plan: no source bytes to map.
                run_base += run_length;
                continue;
            }
            let run_start = plan.fat.cluster_offset(run.start);
            if let Some(run_start) = run_start {
                for span in spans {
                    if span.kind == SpanKind::Slow && !options.include_slow {
                        continue;
                    }
                    if let Some((offset, overlap)) = intersect(run_start, run_length, span) {
                        let file_offset = run_base + offset.saturating_sub(run_start);
                        match span.kind {
                            SpanKind::Bad => bad_bytes += overlap,
                            SpanKind::Slow => slow_bytes += overlap,
                        }
                        hits.push(ImpactHit {
                            offset,
                            length: span.length,
                            overlap,
                            file_offset,
                            kind: span.kind,
                        });
                    }
                }
            }
            run_base = run_base.saturating_add(run_length);
        }
        let data_bytes = entry.recoverable_size.max(entry.size.min(
            entry
                .runs
                .iter()
                .map(|run| run.count as u64 * cluster_size)
                .sum::<u64>(),
        ));
        let state = if bad_bytes > 0 {
            if data_bytes > 0 && bad_bytes >= data_bytes {
                ImpactState::Destroyed
            } else {
                ImpactState::Damaged
            }
        } else if slow_bytes > 0 {
            ImpactState::Slow
        } else {
            ImpactState::Intact
        };
        if !options.include_intact && hits.is_empty() {
            continue;
        }
        hits.sort_by_key(|hit| hit.offset);
        files.push(FileImpact {
            id: entry.id,
            path: entry.path.clone(),
            kind: entry.kind,
            fat_state: entry.state,
            declared_size: entry.size,
            recoverable_size: entry.recoverable_size,
            bad_bytes,
            slow_bytes,
            state,
            hits,
        });
    }

    files.sort_by(|left, right| {
        right
            .bad_bytes
            .cmp(&left.bad_bytes)
            .then_with(|| right.slow_bytes.cmp(&left.slow_bytes))
            .then_with(|| left.path.cmp(&right.path))
    });

    let bad_files = files.iter().filter(|file| file.bad_bytes > 0).count() as u64;
    let slow_files = files.iter().filter(|file| file.slow_bytes > 0).count() as u64;
    let assigned_bad: u64 = files.iter().map(|file| file.bad_bytes).sum();
    let assigned_slow: u64 = files.iter().map(|file| file.slow_bytes).sum();
    let bad_bytes: u64 = spans
        .iter()
        .filter(|span| span.kind == SpanKind::Bad)
        .map(|span| span.length)
        .sum();
    let slow_bytes: u64 = spans
        .iter()
        .filter(|span| span.kind == SpanKind::Slow)
        .map(|span| span.length)
        .sum();

    let mut notes = vec![
        "The scan/map and the filesystem plan must describe the same source offsets.".to_string(),
        "A bad range inside a cluster is reported against every file that owns that cluster."
            .to_string(),
    ];
    if options.include_slow {
        notes.push("Slow ranges are advisory: they are readable now but may fail later.".to_string());
    }

    ImpactReport {
        schema: crate::REPORT_SCHEMA,
        tool_version: crate::VERSION.to_string(),
        generated_at: util::now_rfc3339(),
        source: plan.target.clone(),
        filesystem: plan.fat.kind.label().to_string(),
        options: options.clone(),
        spans: spans.to_vec(),
        affected_files: files.len() as u64,
        bad_files,
        slow_files,
        bad_bytes,
        slow_bytes,
        unassigned_bad_bytes: bad_bytes.saturating_sub(assigned_bad),
        unassigned_slow_bytes: slow_bytes.saturating_sub(assigned_slow),
        files,
        notes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device;
    use crate::fat::{ClusterRun, EntryState, FatInfo, FatKind, SalvagePlan};
    use crate::space::SpaceEstimate;
    use std::io::Write;

    fn fat_info() -> FatInfo {
        FatInfo {
            kind: FatKind::Fat16,
            bytes_per_sector: 512,
            sectors_per_cluster: 1,
            cluster_size: 512,
            reserved_sectors: 1,
            num_fats: 2,
            fat_size_sectors: 20,
            root_entries: 32,
            total_sectors: 10_000,
            root_cluster: 2,
            first_data_sector: 100,
            cluster_count: 100,
            media: 0xF8,
            volume_id: 0,
            volume_label: Some("TEST".to_string()),
            oem: "TEST".to_string(),
            fs_type_hint: "FAT16".to_string(),
            hidden_sectors: 0,
            boot_signature: true,
            warnings: Vec::new(),
        }
    }

    fn entry(id: usize, path: &str, run_start: u32, run_count: u32, size: u64) -> crate::fat::FatEntry {
        crate::fat::FatEntry {
            id,
            no_fat_chain: false,
            path: path.to_string(),
            name: path.to_string(),
            kind: EntryKind::Live,
            state: EntryState::Ready,
            attributes: 0x20,
            size,
            recoverable_size: size,
            start_cluster: run_start,
            runs: vec![ClusterRun {
                start: run_start,
                count: run_count,
            }],
            contiguous: true,
            modified: None,
            deleted_name_reconstructed: false,
            warnings: Vec::new(),
        }
    }

    fn plan(entries: Vec<crate::fat::FatEntry>) -> (tempfile::NamedTempFile, SalvagePlan) {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&vec![0u8; 4096]).unwrap();
        file.flush().unwrap();
        let target = device::inspect_target(file.path()).unwrap();
        let estimate = SpaceEstimate {
            destination: std::path::PathBuf::from("/tmp"),
            required: 0,
            available: Some(1_000_000),
            shortfall: 0,
            sufficient: true,
            block_size: 4096,
            breakdown: Vec::new(),
            blockers: Vec::new(),
            notes: Vec::new(),
        };
        let total = crate::fat::SalvageTotals::default();
        let plan = SalvagePlan {
            schema: crate::REPORT_SCHEMA,
            tool_version: crate::VERSION.to_string(),
            generated_at: util::now_rfc3339(),
            target,
            fat: fat_info(),
            options: crate::fat::SalvageOptions::default(),
            entries,
            directories: Vec::new(),
            totals: total,
            space: estimate,
            notes: Vec::new(),
            warnings: Vec::new(),
            cancelled: false,
        };
        (file, plan)
    }

    #[test]
    fn maps_bad_and_slow_spans_to_files() {
        let (_file, plan) = plan(vec![
            entry(0, "A.BIN", 2, 2, 1024),
            entry(1, "B.BIN", 5, 1, 512),
        ]);
        let spans = vec![
            MediaSpan {
                offset: 100 * 512 + 512,
                length: 512,
                kind: SpanKind::Bad,
            },
            MediaSpan {
                offset: (100 + 3) * 512,
                length: 256,
                kind: SpanKind::Slow,
            },
        ];
        let report = from_plan(&plan, &spans, &ImpactOptions::default());
        assert_eq!(report.affected_files, 2);
        assert_eq!(report.bad_files, 1);
        assert_eq!(report.slow_files, 1);
        let a = report.files.iter().find(|file| file.path == "A.BIN").unwrap();
        assert_eq!(a.bad_bytes, 512);
        assert_eq!(a.state, ImpactState::Damaged);
        assert_eq!(a.hits[0].file_offset, 512);
        let b = report.files.iter().find(|file| file.path == "B.BIN").unwrap();
        assert_eq!(b.slow_bytes, 256);
        assert_eq!(b.state, ImpactState::Slow);
    }

    #[test]
    fn marks_a_file_destroyed_when_all_its_bytes_are_bad() {
        let (_file, plan) = plan(vec![entry(0, "A.BIN", 2, 2, 1024)]);
        let spans = vec![MediaSpan {
            offset: 100 * 512,
            length: 1024,
            kind: SpanKind::Bad,
        }];
        let report = from_plan(&plan, &spans, &ImpactOptions::default());
        assert_eq!(report.files[0].state, ImpactState::Destroyed);
        assert_eq!(report.unassigned_bad_bytes, 0);
    }

    #[test]
    fn counts_bad_bytes_outside_any_file_and_can_hide_intact_files() {
        let (_file, plan) = plan(vec![
            entry(0, "A.BIN", 2, 1, 512),
            entry(1, "B.BIN", 9, 1, 512),
        ]);
        let spans = vec![
            MediaSpan {
                offset: 100 * 512,
                length: 512,
                kind: SpanKind::Bad,
            },
            MediaSpan {
                offset: 0,
                length: 100,
                kind: SpanKind::Bad,
            },
        ];
        let report = from_plan(&plan, &spans, &ImpactOptions::default());
        assert_eq!(report.files.len(), 1);
        assert_eq!(report.files[0].path, "A.BIN");
        assert_eq!(report.unassigned_bad_bytes, 100);

        let report = from_plan(
            &plan,
            &spans,
            &ImpactOptions {
                include_slow: true,
                include_intact: true,
            },
        );
        assert_eq!(report.files.len(), 2);
    }
}
