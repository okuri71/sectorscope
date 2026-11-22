//! Damage triage: separate media failure from transport and filesystem damage.
//!
//! No single signal is decisive.  The useful evidence is layered:
//!
//! * **SMART** describes the drive's own view of its media health.
//! * **Raw reads** bypass the filesystem, so a failure there is media or
//!   transport, never "just a filesystem problem".
//! * **A read-only fsck** says whether the on-disk structures are consistent.
//! * **Interface counters** (CRC) point at cable, enclosure or bridge.
//!
//! This module only classifies.  It never writes and never opens a device.

use serde::{Deserialize, Serialize};

use crate::fs::CheckOutcome;
use crate::scan::ScanReport;
use crate::smart::{HealthAssessment, SmartInfo};
use crate::util;

/// The dominant failure class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Hardware,
    Software,
    Transport,
    Inconclusive,
}

impl Verdict {
    pub fn label(self) -> &'static str {
        match self {
            Self::Hardware => "HARDWARE / MEDIA",
            Self::Software => "SOFTWARE / FILESYSTEM",
            Self::Transport => "TRANSPORT / CABLE",
            Self::Inconclusive => "INCONCLUSIVE",
        }
    }

    pub fn explanation(self) -> &'static str {
        match self {
            Self::Hardware => {
                "Physical media indicators dominate. Stop writing to the device and image it \
                 before attempting any repair."
            }
            Self::Software => {
                "Raw reads are clean but the filesystem structures are inconsistent. A \
                 filesystem repair or a directory rebuild can help; the data is still there."
            }
            Self::Transport => {
                "Errors point at the cable, enclosure or USB bridge rather than the media. \
                 Retest on a direct connection before condemning the drive."
            }
            Self::Inconclusive => {
                "Not enough evidence to separate media, transport and filesystem damage. \
                 Collect a raw scan and a read-only check before deciding."
            }
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            Self::Hardware => "hardware",
            Self::Software => "software",
            Self::Transport => "transport",
            Self::Inconclusive => "inconclusive",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    High,
    Medium,
    Low,
}

impl Confidence {
    pub fn label(self) -> &'static str {
        match self {
            Self::High => "high",
            Self::Medium => "medium",
            Self::Low => "low",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Hardware,
    Software,
    Transport,
    Context,
}

/// One piece of evidence behind the verdict.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Evidence {
    pub side: Side,
    pub points: i32,
    pub detail: String,
}

/// The subset of a scan report that matters for triage.  Keeping it separate
/// makes the classifier easy to test without fabricating a whole report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanFacts {
    pub bad_bytes: u64,
    pub error_events: u64,
    pub bad_ranges: usize,
    pub slow_ranges: usize,
    pub completed: bool,
    pub bytes_read: u64,
}

impl From<&ScanReport> for ScanFacts {
    fn from(report: &ScanReport) -> Self {
        Self {
            bad_bytes: report.bad_bytes,
            error_events: report.error_events,
            bad_ranges: report.bad_ranges.len(),
            slow_ranges: report.slow_ranges.len(),
            completed: report.completed,
            bytes_read: report.bytes_read,
        }
    }
}

/// The subset of a filesystem check that matters for triage.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CheckFacts {
    pub success: bool,
    pub read_only: bool,
    pub interpretation: String,
}

impl From<&CheckOutcome> for CheckFacts {
    fn from(outcome: &CheckOutcome) -> Self {
        Self {
            success: outcome.success,
            read_only: outcome.read_only,
            interpretation: outcome.interpretation.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Triage {
    pub verdict: Verdict,
    pub confidence: Confidence,
    pub summary: String,
    pub evidence: Vec<Evidence>,
    pub notes: Vec<String>,
    pub hardware_score: i32,
    pub software_score: i32,
    pub transport_score: i32,
    pub recorded_at: String,
}

#[derive(Default)]
struct Scores {
    hardware: i32,
    software: i32,
    transport: i32,
}

impl Scores {
    fn add(&mut self, side: Side, points: i32, evidence: &mut Vec<Evidence>, detail: String) {
        match side {
            Side::Hardware => self.hardware += points,
            Side::Software => self.software += points,
            Side::Transport => self.transport += points,
            Side::Context => {}
        }
        evidence.push(Evidence {
            side,
            points,
            detail,
        });
    }
}

/// Classify the evidence collected for one target.
///
/// All inputs are optional: a triage run from SMART alone is still useful and
/// simply reports low confidence.
pub fn classify(
    smart: Option<&SmartInfo>,
    health: Option<&HealthAssessment>,
    scan: Option<ScanFacts>,
    check: Option<CheckFacts>,
    mounted_read_write: bool,
) -> Triage {
    let mut scores = Scores::default();
    let mut evidence = Vec::new();
    let mut notes = Vec::new();

    if mounted_read_write {
        notes.push(
            "The target was mounted read-write, so filesystem findings may describe a moving \
             target. Unmount before the next run."
                .to_string(),
        );
    }

    if let Some(smart) = smart {
        if !smart.available {
            notes.push(format!(
                "SMART unavailable: {}",
                smart.error.as_deref().unwrap_or("no telemetry")
            ));
        } else {
            if smart.smart_passed == Some(false) {
                scores.add(
                    Side::Hardware,
                    45,
                    &mut evidence,
                    "SMART overall self-assessment FAILED".to_string(),
                );
            }
            if let Some(value) = smart.pending_sectors.filter(|value| *value > 0) {
                scores.add(
                    Side::Hardware,
                    25,
                    &mut evidence,
                    format!("{value} unstable/pending sector(s)"),
                );
            }
            if let Some(value) = smart.uncorrectable_sectors.filter(|value| *value > 0) {
                scores.add(
                    Side::Hardware,
                    25,
                    &mut evidence,
                    format!("{value} uncorrectable sector(s)"),
                );
            }
            if let Some(value) = smart.nvme_media_errors.filter(|value| *value > 0) {
                scores.add(
                    Side::Hardware,
                    25,
                    &mut evidence,
                    format!("{value} NVMe media error(s)"),
                );
            }
            if let Some(value) = smart.reallocated_sectors.filter(|value| *value > 0) {
                let points = if value >= 100 { 20 } else { 12 };
                scores.add(
                    Side::Hardware,
                    points,
                    &mut evidence,
                    format!("{value} reallocated sector(s)"),
                );
            }
            if let Some(value) = smart.spin_retry_count.filter(|value| *value > 0) {
                scores.add(
                    Side::Hardware,
                    12,
                    &mut evidence,
                    format!("{value} spin retry event(s)"),
                );
            }
            if let Some(value) = smart.crc_errors.filter(|value| *value > 0) {
                scores.add(
                    Side::Transport,
                    30,
                    &mut evidence,
                    format!("{value} interface CRC error(s)"),
                );
            }
            if let Some(temp) = smart.temperature_c {
                if temp >= 60.0 {
                    scores.add(
                        Side::Context,
                        0,
                        &mut evidence,
                        format!("{temp:.0} °C is above the healthy range"),
                    );
                }
            }
        }
    }

    if let Some(health) = health {
        notes.push(format!(
            "Health grade {} (score {})",
            health.grade.label(),
            health
                .score
                .map(|score| score.to_string())
                .unwrap_or_else(|| "--".to_string())
        ));
    }

    if let Some(scan) = &scan {
        if scan.bad_bytes > 0 || scan.error_events > 0 {
            scores.add(
                Side::Hardware,
                35,
                &mut evidence,
                format!(
                    "Raw read failures: {} bad byte(s) in {} range(s), {} error event(s)",
                    scan.bad_bytes, scan.bad_ranges, scan.error_events
                ),
            );
        } else if scan.completed && scan.bytes_read > 0 {
            scores.add(
                Side::Context,
                0,
                &mut evidence,
                "Raw scan completed with no unreadable sectors".to_string(),
            );
            notes.push(
                "Raw reads succeeded everywhere. Any filesystem inconsistency is not caused by \
                 unreadable media."
                    .to_string(),
            );
        }
        if scan.slow_ranges > 0 {
            scores.add(
                Side::Context,
                0,
                &mut evidence,
                format!(
                    "{} slow region(s); re-read them to see whether they are stable",
                    scan.slow_ranges
                ),
            );
        }
    }

    if let Some(check) = &check {
        if !check.success {
            // A failed check on a volume with raw read errors is usually
            // collateral damage, not independent proof of a software fault.
            let raw_clean = scan
                .as_ref()
                .map(|scan| scan.bad_bytes == 0 && scan.completed)
                .unwrap_or(false);
            let points = if raw_clean { 40 } else { 8 };
            scores.add(
                Side::Software,
                points,
                &mut evidence,
                format!("Filesystem check reported issues: {}", check.interpretation),
            );
        } else {
            scores.add(
                Side::Context,
                0,
                &mut evidence,
                "Filesystem check reported a consistent filesystem".to_string(),
            );
        }
        if check.read_only {
            notes.push("The check was read-only; nothing was modified.".to_string());
        }
    }

    let (verdict, confidence, summary) = decide(&scores, &scan, &check);

    Triage {
        verdict,
        confidence,
        summary,
        evidence,
        notes,
        hardware_score: scores.hardware,
        software_score: scores.software,
        transport_score: scores.transport,
        recorded_at: util::now_rfc3339(),
    }
}

fn decide(
    scores: &Scores,
    scan: &Option<ScanFacts>,
    check: &Option<CheckFacts>,
) -> (Verdict, Confidence, String) {
    let mut ranked = [
        (Verdict::Hardware, scores.hardware),
        (Verdict::Software, scores.software),
        (Verdict::Transport, scores.transport),
    ];
    ranked.sort_by(|a, b| b.1.cmp(&a.1));

    let (winner, top) = ranked[0];
    let second = ranked[1].1;

    // No actionable signal at all.
    if top < 10 {
        let summary = match (scan, check) {
            (Some(scan), Some(check))
                if scan.bad_bytes == 0 && scan.completed && check.success =>
            {
                "Raw reads and filesystem metadata are both clean. If files are missing, the \
                 cause is above this layer (application, permissions or a logical overwrite)."
                    .to_string()
            }
            _ => Verdict::Inconclusive.explanation().to_string(),
        };
        return (Verdict::Inconclusive, Confidence::Low, summary);
    }

    // Two strong, close hypotheses are not a verdict.
    if second >= 10 && top - second < 10 {
        return (
            Verdict::Inconclusive,
            Confidence::Low,
            format!(
                "Evidence is split between {} and {}. Collect a raw scan and a read-only \
                 filesystem check before acting.",
                winner.label(),
                ranked[1].0.label()
            ),
        );
    }

    let confidence = if top - second >= 25 {
        Confidence::High
    } else if top - second >= 10 {
        Confidence::Medium
    } else {
        Confidence::Low
    };

    (winner, confidence, winner.explanation().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn clean_check() -> CheckFacts {
        CheckFacts {
            success: true,
            read_only: true,
            interpretation: "clean".to_string(),
        }
    }

    fn failed_check() -> CheckFacts {
        CheckFacts {
            success: false,
            read_only: true,
            interpretation: "metadata inconsistencies found".to_string(),
        }
    }

    fn clean_scan() -> ScanFacts {
        ScanFacts {
            bad_bytes: 0,
            error_events: 0,
            bad_ranges: 0,
            slow_ranges: 0,
            completed: true,
            bytes_read: 100_000,
        }
    }

    fn bad_scan() -> ScanFacts {
        ScanFacts {
            bad_bytes: 4096,
            error_events: 3,
            bad_ranges: 2,
            slow_ranges: 1,
            completed: true,
            bytes_read: 100_000,
        }
    }

    #[test]
    fn raw_errors_mean_hardware() {
        let triage = classify(None, None, Some(bad_scan()), Some(clean_check()), false);
        assert_eq!(triage.verdict, Verdict::Hardware);
        assert!(triage.hardware_score >= 35);
    }

    #[test]
    fn clean_raw_reads_plus_bad_fs_means_software() {
        let triage = classify(None, None, Some(clean_scan()), Some(failed_check()), false);
        assert_eq!(triage.verdict, Verdict::Software);
        assert!(triage.software_score >= 40);
    }

    #[test]
    fn crc_errors_suggest_transport() {
        let smart = SmartInfo {
            available: true,
            crc_errors: Some(12),
            ..Default::default()
        };
        let triage = classify(Some(&smart), None, None, Some(clean_check()), false);
        assert_eq!(triage.verdict, Verdict::Transport);
        assert!(triage.transport_score >= 30);
    }

    #[test]
    fn pending_sectors_mean_hardware() {
        let smart = SmartInfo {
            available: true,
            pending_sectors: Some(8),
            ..Default::default()
        };
        let triage = classify(Some(&smart), None, None, None, false);
        assert_eq!(triage.verdict, Verdict::Hardware);
        assert_eq!(triage.confidence, Confidence::High);
    }

    #[test]
    fn no_evidence_is_inconclusive() {
        let triage = classify(None, None, None, None, false);
        assert_eq!(triage.verdict, Verdict::Inconclusive);
        assert_eq!(triage.confidence, Confidence::Low);
    }

    #[test]
    fn fs_failure_on_bad_media_does_not_win() {
        let triage = classify(None, None, Some(bad_scan()), Some(failed_check()), false);
        assert_eq!(triage.verdict, Verdict::Hardware);
        // The check failure is treated as collateral damage.
        assert!(triage.software_score <= 10);
    }

    #[test]
    fn all_clean_is_inconclusive_with_explanation() {
        let triage = classify(None, None, Some(clean_scan()), Some(clean_check()), false);
        assert_eq!(triage.verdict, Verdict::Inconclusive);
        assert!(triage.summary.contains("clean"));
    }
}
