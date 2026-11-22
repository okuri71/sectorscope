//! Shared progress metering for every long-running operation.
//!
//! The GUI and the CLI both need the same numbers: a percentage, a smoothed
//! throughput, an ETA and a stage label.  Keeping the arithmetic here means a
//! recovery run and a surface scan report progress in exactly the same way, and
//! that the ETA never comes from a single noisy sample.
//!
//! Nothing in this module touches the disk; it is pure bookkeeping.

use std::time::{Duration, Instant};

/// The stage of a multi-step job.  Weights describe how much of the overall
/// job a stage represents, so a pipeline can show one honest percentage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Preparing,
    Imaging,
    Scanning,
    Surveying,
    Salvaging,
    Exporting,
    Verifying,
    Checking,
    Repairing,
    Reading,
    Idle,
}

impl Stage {
    pub fn label(self) -> &'static str {
        match self {
            Self::Preparing => "Preparing",
            Self::Imaging => "Imaging",
            Self::Scanning => "Scanning",
            Self::Surveying => "Surveying",
            Self::Salvaging => "Salvaging",
            Self::Exporting => "Exporting",
            Self::Verifying => "Verifying",
            Self::Checking => "Checking",
            Self::Repairing => "Repairing",
            Self::Reading => "Reading",
            Self::Idle => "Idle",
        }
    }

    /// Relative cost of the stage inside a full recovery pipeline.  Stages not
    /// part of that pipeline still work; they simply have their own weight.
    pub fn weight(self) -> f32 {
        match self {
            Self::Imaging => 35.0,
            Self::Salvaging => 30.0,
            Self::Exporting => 25.0,
            Self::Verifying => 10.0,
            Self::Scanning => 20.0,
            Self::Surveying => 15.0,
            Self::Checking => 5.0,
            Self::Repairing => 5.0,
            Self::Preparing => 1.0,
            Self::Reading => 1.0,
            Self::Idle => 0.0,
        }
    }

    /// Phases of the standard recover-to-export pipeline, in order.
    pub fn pipeline() -> [Stage; 4] {
        [
            Self::Imaging,
            Self::Salvaging,
            Self::Exporting,
            Self::Verifying,
        ]
    }
}

/// One observation of an operation's progress.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub stage: Stage,
    /// Progress within the stage, `0.0..=1.0`.
    pub fraction: f32,
    pub bytes_done: u64,
    /// `None` when the total is genuinely unknown (for example while a
    /// filesystem tree is still being walked).
    pub bytes_total: Option<u64>,
    pub rate_bps: f64,
    pub eta_seconds: Option<f64>,
    pub elapsed_seconds: f64,
    pub remaining_bytes: Option<u64>,
    /// True when a percentage would be a guess.
    pub indeterminate: bool,
    /// True when no bytes have moved for several seconds.
    pub stalled: bool,
}

impl Sample {
    /// Compact ETA text.  We would rather say "estimating" than invent a time.
    pub fn eta_label(&self) -> String {
        match self.eta_seconds {
            Some(seconds) => crate::util::format_duration(seconds),
            None if self.indeterminate => "unknown".to_string(),
            None if self.elapsed_seconds < 5.0 => "estimating".to_string(),
            None => "--:--".to_string(),
        }
    }

    pub fn percent(&self) -> f32 {
        (self.fraction * 100.0).clamp(0.0, 100.0)
    }
}

/// Stateful rate estimator with an exponentially weighted moving average.
///
/// A single slow chunk (a retry, a firmware hiccup) must not make the ETA jump
/// by an hour, so the rate is smoothed and the ETA is suppressed while the
/// operation is effectively stalled.
#[derive(Debug)]
pub struct Meter {
    started: Instant,
    last_time: Instant,
    last_bytes: u64,
    rate_bps: f64,
    last_change_at: Instant,
    observations: u64,
}

impl Default for Meter {
    fn default() -> Self {
        Self::new()
    }
}

impl Meter {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            started: now,
            last_time: now,
            last_bytes: 0,
            rate_bps: 0.0,
            last_change_at: now,
            observations: 0,
        }
    }

    /// Record progress using the current clock.
    pub fn observe(&mut self, stage: Stage, done: u64, total: Option<u64>) -> Sample {
        self.observe_at(Instant::now(), stage, done, total)
    }

    /// Record progress at an explicit instant.  Exposed so tests can drive a
    /// deterministic clock instead of sleeping.
    pub fn observe_at(
        &mut self,
        now: Instant,
        stage: Stage,
        done: u64,
        total: Option<u64>,
    ) -> Sample {
        let delta_time = now.saturating_duration_since(self.last_time);
        let delta_bytes = done.saturating_sub(self.last_bytes);

        if delta_bytes > 0 {
            self.last_change_at = now;
        }

        // Ignore very short intervals: a 2 ms sample produces a meaningless
        // rate.  Keep accumulating time instead.
        if delta_time >= Duration::from_millis(50) {
            let instant_rate = delta_bytes as f64 / delta_time.as_secs_f64();
            if instant_rate.is_finite() && instant_rate >= 0.0 {
                self.rate_bps = if self.observations == 0 {
                    instant_rate
                } else {
                    // 0.3 is responsive but still hides one-off stalls.
                    self.rate_bps * 0.7 + instant_rate * 0.3
                };
            }
            self.last_time = now;
            self.last_bytes = done;
            self.observations += 1;
        }

        let elapsed = now.saturating_duration_since(self.started).as_secs_f64();
        let remaining = total.and_then(|total| total.checked_sub(done));
        let indeterminate = total.map(|total| total == 0).unwrap_or(true);

        // Fast operations can finish before the first 50 ms sample, leaving the
        // EWMA at zero. Fall back to the average rate so a short job still
        // reports a sane throughput.
        let effective_rate = if self.rate_bps > 0.0 {
            self.rate_bps
        } else if elapsed > 0.0
            && done > 0
            && total.map(|total| done >= total).unwrap_or(false)
        {
            // A fast operation can finish before the first 50 ms sample. Use
            // the average only once it is complete, so a short interval in the
            // middle of a job never invents a rate.
            done as f64 / elapsed
        } else {
            0.0
        };

        let eta_seconds = if indeterminate {
            None
        } else if total.map(|total| done >= total).unwrap_or(false) {
            Some(0.0)
        } else {
            remaining.and_then(|remaining| {
                (effective_rate > 1.0).then(|| remaining as f64 / effective_rate)
            })
        };
        // An ETA beyond a month is a failed estimate, not information.
        let eta_seconds = eta_seconds.filter(|seconds| seconds.is_finite() && *seconds < 2_592_000.0);

        let fraction = match total {
            Some(total) if total > 0 => (done as f64 / total as f64).clamp(0.0, 1.0) as f32,
            _ => 0.0,
        };

        let stalled = elapsed > 5.0
            && now
                .saturating_duration_since(self.last_change_at)
                .as_secs_f64()
                > 5.0;

        Sample {
            stage,
            fraction,
            bytes_done: done,
            bytes_total: total,
            rate_bps: effective_rate,
            eta_seconds,
            elapsed_seconds: elapsed,
            remaining_bytes: remaining,
            indeterminate,
            stalled,
        }
    }
}

/// Combine per-stage fractions into one overall fraction using
/// [`Stage::weight`].  Stages are independent; the sum of their weights is the
/// denominator, so passing only the stages that are actually running is fine.
pub fn overall(parts: &[(Stage, f32)]) -> f32 {
    let total_weight: f32 = parts.iter().map(|(stage, _)| stage.weight()).sum();
    if total_weight <= f32::EPSILON {
        return 0.0;
    }
    let weighted: f32 = parts
        .iter()
        .map(|(stage, fraction)| stage.weight() * fraction.clamp(0.0, 1.0))
        .sum();
    (weighted / total_weight).clamp(0.0, 1.0)
}

/// Which pipeline stage a fraction belongs to, for a stage-weighted overall
/// display.  Returns every stage up to the current one complete.
pub fn pipeline_parts(current: Stage, fraction: f32) -> Vec<(Stage, f32)> {
    let pipeline = Stage::pipeline();
    let Some(index) = pipeline.iter().position(|stage| *stage == current) else {
        return vec![(current, fraction.clamp(0.0, 1.0))];
    };
    pipeline
        .iter()
        .enumerate()
        .map(|(position, stage)| {
            let value = match position.cmp(&index) {
                std::cmp::Ordering::Less => 1.0,
                std::cmp::Ordering::Equal => fraction.clamp(0.0, 1.0),
                std::cmp::Ordering::Greater => 0.0,
            };
            (*stage, value)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meter_at(start: Instant) -> Meter {
        Meter {
            started: start,
            last_time: start,
            last_bytes: 0,
            rate_bps: 0.0,
            last_change_at: start,
            observations: 0,
        }
    }

    #[test]
    fn rate_and_eta_are_computed_from_observations() {
        let start = Instant::now();
        let mut meter = meter_at(start);

        let first = meter.observe_at(start, Stage::Scanning, 0, Some(1000));
        assert_eq!(first.fraction, 0.0);
        assert_eq!(first.eta_seconds, None);

        let second = meter.observe_at(
            start + Duration::from_secs(1),
            Stage::Scanning,
            400,
            Some(1000),
        );
        assert!((second.fraction - 0.4).abs() < 0.001);
        assert!(second.rate_bps > 300.0 && second.rate_bps < 500.0);
        // 600 bytes left at ~400 B/s.
        let eta = second.eta_seconds.unwrap();
        assert!(eta > 1.0 && eta < 2.0, "unexpected eta {eta}");
    }

    #[test]
    fn completion_reports_zero_eta_and_a_rate() {
        let start = Instant::now();
        let mut meter = meter_at(start);
        let sample = meter.observe_at(
            start + Duration::from_secs(1),
            Stage::Scanning,
            1000,
            Some(1000),
        );
        assert_eq!(sample.eta_seconds, Some(0.0));
        assert!(sample.rate_bps > 900.0);
        assert_eq!(sample.fraction, 1.0);
    }

    #[test]
    fn short_intervals_do_not_poison_the_rate() {
        let start = Instant::now();
        let mut meter = meter_at(start);
        meter.observe_at(start, Stage::Exporting, 0, Some(1_000_000));
        let sample = meter.observe_at(
            start + Duration::from_micros(100),
            Stage::Exporting,
            1024,
            Some(1_000_000),
        );
        assert_eq!(sample.rate_bps, 0.0);
        assert_eq!(sample.eta_seconds, None);
    }

    #[test]
    fn unknown_total_is_indeterminate() {
        let start = Instant::now();
        let mut meter = meter_at(start);
        let sample = meter.observe_at(
            start + Duration::from_secs(2),
            Stage::Salvaging,
            4096,
            None,
        );
        assert!(sample.indeterminate);
        assert_eq!(sample.eta_seconds, None);
        assert_eq!(sample.eta_label(), "unknown");
    }

    #[test]
    fn stalled_is_detected() {
        let start = Instant::now();
        let mut meter = meter_at(start);
        meter.observe_at(start, Stage::Imaging, 100, Some(10_000));
        meter.observe_at(
            start + Duration::from_secs(3),
            Stage::Imaging,
            200,
            Some(10_000),
        );
        let sample = meter.observe_at(
            start + Duration::from_secs(12),
            Stage::Imaging,
            200,
            Some(10_000),
        );
        assert!(sample.stalled);
    }

    #[test]
    fn overall_uses_stage_weights() {
        let parts = [(Stage::Imaging, 1.0), (Stage::Salvaging, 0.0)];
        let total = Stage::Imaging.weight() + Stage::Salvaging.weight();
        let expected = Stage::Imaging.weight() / total;
        assert!((overall(&parts) - expected).abs() < 0.001);
        assert_eq!(overall(&[]), 0.0);
        assert_eq!(overall(&[(Stage::Idle, 1.0)]), 0.0);
    }

    #[test]
    fn pipeline_parts_marks_earlier_stages_complete() {
        let parts = pipeline_parts(Stage::Exporting, 0.5);
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[0], (Stage::Imaging, 1.0));
        assert_eq!(parts[1], (Stage::Salvaging, 1.0));
        assert_eq!(parts[2], (Stage::Exporting, 0.5));
        assert_eq!(parts[3], (Stage::Verifying, 0.0));
    }
}
