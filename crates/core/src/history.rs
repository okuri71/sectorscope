//! Per-target health history.
//!
//! A single SMART snapshot cannot answer "is this drive dying?".  A trend can:
//! one reallocated sector on an old drive is normal, ten more this week is not.
//! Samples are appended as JSON Lines so a crash cannot corrupt earlier
//! history, and so the file stays readable with plain tools.

use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::device::TargetInfo;
use crate::report;
use crate::smart::{HealthAssessment, SmartInfo};
use crate::util;

/// One point in a drive's history.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HealthSample {
    pub recorded_at: String,
    pub target: String,
    pub model: Option<String>,
    pub serial: Option<String>,
    pub grade: String,
    pub score: Option<u8>,
    pub power_on_hours: Option<u64>,
    pub temperature_c: Option<f64>,
    pub reallocated_sectors: Option<u64>,
    pub pending_sectors: Option<u64>,
    pub uncorrectable_sectors: Option<u64>,
    pub crc_errors: Option<u64>,
    pub nvme_media_errors: Option<u64>,
    pub spin_retry_count: Option<u64>,
    pub smart_passed: Option<bool>,
}

impl HealthSample {
    pub fn from_parts(
        target: &TargetInfo,
        smart: &SmartInfo,
        health: &HealthAssessment,
    ) -> Self {
        Self {
            recorded_at: util::now_rfc3339(),
            target: target.path.display().to_string(),
            model: smart.model.clone(),
            serial: smart.serial.clone(),
            grade: health.grade.label().to_string(),
            score: health.score,
            power_on_hours: smart.power_on_hours,
            temperature_c: smart.temperature_c,
            reallocated_sectors: smart.reallocated_sectors,
            pending_sectors: smart.pending_sectors,
            uncorrectable_sectors: smart.uncorrectable_sectors,
            crc_errors: smart.crc_errors,
            nvme_media_errors: smart.nvme_media_errors,
            spin_retry_count: smart.spin_retry_count,
            smart_passed: smart.smart_passed,
        }
    }
}

/// One metric's movement between the first and last sample.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Delta {
    pub metric: String,
    pub first: u64,
    pub last: u64,
    pub delta: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Trend {
    pub samples: usize,
    pub first_at: Option<String>,
    pub last_at: Option<String>,
    pub deltas: Vec<Delta>,
    pub warnings: Vec<String>,
}

pub fn history_dir() -> PathBuf {
    report::data_dir().join("history")
}

/// Stable per-target file name.  The hash avoids collisions between paths that
/// sanitise to the same string (for example two image files in one directory).
pub fn history_path(target: &Path) -> PathBuf {
    history_dir().join(format!("{}.jsonl", target_key(target)))
}

fn target_key(target: &Path) -> String {
    let text = target.display().to_string();
    let mut key: String = text
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
        .collect();
    key.truncate(64);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{key}_{hash:016x}")
}

/// Append one sample.  Failures are returned so the caller can decide whether a
/// history write is important enough to surface.
pub fn append(sample: &HealthSample) -> std::io::Result<PathBuf> {
    let path = history_path(Path::new(&sample.target));
    append_to(path.parent().unwrap_or_else(|| Path::new(".")), sample)?;
    Ok(path)
}

/// Append to an explicit directory.  Used by tests and by tooling that keeps
/// history next to a report bundle.
pub fn append_to(dir: &Path, sample: &HealthSample) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let path = dir.join(format!("{}.jsonl", target_key(Path::new(&sample.target))));
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    let line = serde_json::to_string(sample)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::Other, error))?;
    writeln!(file, "{line}")?;
    file.flush()?;
    file.sync_all()?;
    Ok(())
}

/// Load history for one target.  Malformed lines are skipped rather than
/// failing the whole file: a partially written line must not lose the rest.
pub fn load(target: &Path) -> std::io::Result<Vec<HealthSample>> {
    load_from(&history_path(target))
}

pub fn load_from(path: &Path) -> std::io::Result<Vec<HealthSample>> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut samples = Vec::new();
    for line in BufReader::new(file).lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(sample) = serde_json::from_str::<HealthSample>(trimmed) {
            samples.push(sample);
        }
    }
    Ok(samples)
}

/// Compare the first and last sample and call out counters that grew.
pub fn trend(samples: &[HealthSample]) -> Trend {
    let mut deltas = Vec::new();
    let mut warnings = Vec::new();

    if samples.len() < 2 {
        return Trend {
            samples: samples.len(),
            first_at: samples.first().map(|sample| sample.recorded_at.clone()),
            last_at: samples.last().map(|sample| sample.recorded_at.clone()),
            deltas,
            warnings,
        };
    }

    let first = &samples[0];
    let last = &samples[samples.len() - 1];

    let counters: [(&str, fn(&HealthSample) -> Option<u64>); 6] = [
        ("reallocated sectors", |s| s.reallocated_sectors),
        ("pending sectors", |s| s.pending_sectors),
        ("uncorrectable sectors", |s| s.uncorrectable_sectors),
        ("interface CRC errors", |s| s.crc_errors),
        ("NVMe media errors", |s| s.nvme_media_errors),
        ("spin retries", |s| s.spin_retry_count),
    ];

    for (metric, get) in counters {
        let (Some(start), Some(end)) = (get(first), get(last)) else {
            continue;
        };
        if end == start {
            continue;
        }
        let delta = end as i64 - start as i64;
        deltas.push(Delta {
            metric: metric.to_string(),
            first: start,
            last: end,
            delta,
        });
        if delta > 0 {
            let severity = match metric {
                "pending sectors" | "uncorrectable sectors" | "NVMe media errors" => "critical",
                _ => "warning",
            };
            warnings.push(format!(
                "{severity}: {metric} grew from {start} to {end} (+{delta})"
            ));
        }
    }

    if let (Some(start), Some(end)) = (first.score, last.score) {
        if end + 10 <= start {
            warnings.push(format!(
                "warning: health score dropped from {start} to {end}"
            ));
        }
    }

    let peak_temp = samples
        .iter()
        .filter_map(|sample| sample.temperature_c)
        .fold(f64::NEG_INFINITY, f64::max);
    if peak_temp.is_finite() && peak_temp >= 60.0 {
        warnings.push(format!(
            "warning: peak recorded temperature {peak_temp:.0} °C is above the healthy range"
        ));
    }

    Trend {
        samples: samples.len(),
        first_at: Some(first.recorded_at.clone()),
        last_at: Some(last.recorded_at.clone()),
        deltas,
        warnings,
    }
}

/// Record a health sample for a target and return the trend including it.
pub fn record(
    target: &TargetInfo,
    smart: &SmartInfo,
    health: &HealthAssessment,
) -> std::io::Result<Trend> {
    let sample = HealthSample::from_parts(target, smart, health);
    append(&sample)?;
    let samples = load(&target.path)?;
    Ok(trend(&samples))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(at: &str, pending: u64, reallocated: u64, score: u8) -> HealthSample {
        HealthSample {
            recorded_at: at.to_string(),
            target: "/dev/sdz".to_string(),
            model: Some("Test Drive".to_string()),
            serial: Some("SN1".to_string()),
            grade: "GOOD".to_string(),
            score: Some(score),
            power_on_hours: Some(100),
            temperature_c: Some(35.0),
            reallocated_sectors: Some(reallocated),
            pending_sectors: Some(pending),
            uncorrectable_sectors: Some(0),
            crc_errors: Some(0),
            nvme_media_errors: Some(0),
            spin_retry_count: Some(0),
            smart_passed: Some(true),
        }
    }

    #[test]
    fn target_keys_are_stable_and_distinct() {
        assert_eq!(
            target_key(Path::new("/dev/sda")),
            target_key(Path::new("/dev/sda"))
        );
        assert_ne!(
            target_key(Path::new("/dev/sda")),
            target_key(Path::new("/dev/sdb"))
        );
        assert!(!target_key(Path::new("/a b/c d.img")).contains(' '));
    }

    #[test]
    fn append_and_load_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let first = sample("2026-01-01T00:00:00Z", 0, 0, 100);
        append_to(dir.path(), &first).unwrap();
        append_to(dir.path(), &sample("2026-01-02T00:00:00Z", 2, 1, 85)).unwrap();

        let path = dir
            .path()
            .join(format!("{}.jsonl", target_key(Path::new("/dev/sdz"))));
        let loaded = load_from(&path).unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[1].pending_sectors, Some(2));
    }

    #[test]
    fn malformed_lines_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.jsonl");
        std::fs::write(&path, "not json\n\n{\"bad\":true}\n").unwrap();
        assert!(load_from(&path).unwrap().is_empty());
    }

    #[test]
    fn trend_flags_growing_counters() {
        let samples = vec![
            sample("2026-01-01T00:00:00Z", 0, 0, 100),
            sample("2026-02-01T00:00:00Z", 4, 2, 70),
        ];
        let trend = trend(&samples);
        assert_eq!(trend.deltas.len(), 2);
        assert!(trend.warnings.iter().any(|w| w.contains("pending sectors")));
        assert!(trend.warnings.iter().any(|w| w.contains("health score")));
    }

    #[test]
    fn stable_history_has_no_warnings() {
        let samples = vec![
            sample("2026-01-01T00:00:00Z", 0, 4, 90),
            sample("2026-02-01T00:00:00Z", 0, 4, 90),
        ];
        assert!(trend(&samples).warnings.is_empty());
    }

    #[test]
    fn single_sample_has_no_deltas() {
        let trend = trend(&[sample("2026-01-01T00:00:00Z", 0, 0, 100)]);
        assert_eq!(trend.samples, 1);
        assert!(trend.deltas.is_empty());
        assert!(trend.warnings.is_empty());
    }
}
