use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::Duration;

use eframe::egui::{self, Align, Color32, Layout, RichText, Stroke, Vec2};
use sectorscope_core::carve::{
    self, Candidate, FileKind, RecoveryOptions, RecoveryReport, RecoverySnapshot, SurveyReport,
};
use sectorscope_core::device::{self, TargetInfo, TargetKind};
use sectorscope_core::evidence::{self, EvidenceBundle, EvidenceKind, EvidenceSource};
use sectorscope_core::fat::{
    self, EntryState, SalvageOptions, SalvagePlan, SalvageReport, SalvageSnapshot,
};
use sectorscope_core::flash::{self, FlashHealth};
use sectorscope_core::fs::{self, CheckOutcome, FsInfo, RepairAuthority};
use sectorscope_core::hex::{self, FindProgress, FindReport, FindRequest, HexDump, HexRequest};
use sectorscope_core::history;
use sectorscope_core::impact::{self, ImpactOptions, ImpactReport, MediaSpan};
use sectorscope_core::partition::{self, PartitionReport};
use sectorscope_core::relink::{self, ApplyOptions};
use sectorscope_core::report;
use sectorscope_core::salvage;
use sectorscope_core::scan::{self, ScanOptions, ScanReport, ScanSnapshot};
use sectorscope_core::smart::{self, HealthAssessment, HealthGrade, SmartInfo};
use sectorscope_core::triage::{self, CheckFacts, ScanFacts};
use sectorscope_core::util;

use crate::grid;

const ACCENT: Color32 = Color32::from_rgb(64, 196, 210);
const GREEN: Color32 = Color32::from_rgb(46, 204, 113);
const YELLOW: Color32 = Color32::from_rgb(241, 196, 15);
const ORANGE: Color32 = Color32::from_rgb(230, 126, 34);
const RED: Color32 = Color32::from_rgb(231, 76, 60);
const MUTED: Color32 = Color32::from_rgb(150, 160, 175);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Overview,
    Health,
    Triage,
    Scan,
    Hex,
    Forensics,
    Salvage,
    Recover,
    Check,
    Log,
}

struct GlobalProgress {
    stage: &'static str,
    detail: String,
    right: String,
    fraction: f32,
    indeterminate: bool,
}

struct InfoData {
    path: PathBuf,
    smart: SmartInfo,
    health: HealthAssessment,
    fs: FsInfo,
}

#[derive(Clone)]
struct DiskHealth {
    target: TargetInfo,
    smart: SmartInfo,
    health: HealthAssessment,
    flash: FlashHealth,
}

struct HealthUi {
    running: bool,
    rx: Option<Receiver<Result<Vec<DiskHealth>, String>>>,
    items: Vec<DiskHealth>,
    error: Option<String>,
}

impl Default for HealthUi {
    fn default() -> Self {
        Self {
            running: false,
            rx: None,
            items: Vec::new(),
            error: None,
        }
    }
}

enum ScanMessage {
    Progress(ScanSnapshot),
    Done {
        result: Result<ScanReport, String>,
        report_path: Option<PathBuf>,
        save_error: Option<String>,
    },
}

#[derive(Clone)]
struct SurveyState {
    report: SurveyReport,
    candidates: Arc<Vec<Candidate>>,
}

enum RecoveryMessage {
    Progress(RecoverySnapshot),
    SurveyDone(Result<SurveyState, String>),
    ExtractDone(Result<RecoveryReport, String>),
}

struct ScanUi {
    running: bool,
    cancel: Arc<AtomicBool>,
    rx: Option<Receiver<ScanMessage>>,
    snapshot: Option<ScanSnapshot>,
    report: Option<ScanReport>,
    report_path: Option<PathBuf>,
    error: Option<String>,
    tiles: usize,
    slow_ms: u64,
    direct: bool,
    include_smart: bool,
    stop_on_error: bool,
}

impl Default for ScanUi {
    fn default() -> Self {
        Self {
            running: false,
            cancel: Arc::new(AtomicBool::new(false)),
            rx: None,
            snapshot: None,
            report: None,
            report_path: None,
            error: None,
            tiles: 4096,
            slow_ms: 750,
            direct: true,
            include_smart: true,
            stop_on_error: false,
        }
    }
}

struct ContactThumb {
    path: PathBuf,
    name: String,
    size: u64,
    image: egui::ColorImage,
}

struct ContactItem {
    path: PathBuf,
    name: String,
    size: u64,
    texture: egui::TextureHandle,
    display: Vec2,
}

#[derive(Default)]
struct ContactUi {
    loading: bool,
    rx: Option<Receiver<Vec<ContactThumb>>>,
    items: Vec<ContactItem>,
    error: Option<String>,
}

struct RecoveryUi {
    destination: String,
    kinds: Vec<FileKind>,
    min_size: u64,
    salvage: bool,
    running: bool,
    cancel: Arc<AtomicBool>,
    rx: Option<Receiver<RecoveryMessage>>,
    snapshot: Option<RecoverySnapshot>,
    survey: Option<SurveyState>,
    report: Option<RecoveryReport>,
    error: Option<String>,
    contact: ContactUi,
}

impl Default for RecoveryUi {
    fn default() -> Self {
        Self {
            destination: default_recovery_destination(),
            kinds: FileKind::ALL.to_vec(),
            min_size: 512,
            salvage: false,
            running: false,
            cancel: Arc::new(AtomicBool::new(false)),
            rx: None,
            snapshot: None,
            survey: None,
            report: None,
            error: None,
            contact: ContactUi::default(),
        }
    }
}

enum SalvageMessage {
    Progress(SalvageSnapshot),
    PlanDone(Result<SalvagePlan, String>),
    ExportDone(Result<SalvageReport, String>),
}

struct SalvageUi {
    destination: String,
    include_deleted: bool,
    lost_chains: bool,
    orphan_inodes: bool,
    include_overwritten: bool,
    verify: bool,
    resume: bool,
    running: bool,
    exporting: bool,
    cancel: Arc<AtomicBool>,
    rx: Option<Receiver<SalvageMessage>>,
    snapshot: Option<SalvageSnapshot>,
    plan: Option<SalvagePlan>,
    report: Option<SalvageReport>,
    error: Option<String>,
    relink_prepared: Option<relink::RelinkPrepared>,
    relink_confirm: String,
    relink_backup: bool,
    relink_journal: Option<PathBuf>,
    relink_report: Option<relink::RelinkReport>,
    relink_error: Option<String>,
}

impl Default for SalvageUi {
    fn default() -> Self {
        Self {
            destination: default_salvage_destination(),
            include_deleted: true,
            lost_chains: false,
            orphan_inodes: false,
            include_overwritten: false,
            verify: true,
            resume: true,
            running: false,
            exporting: false,
            cancel: Arc::new(AtomicBool::new(false)),
            rx: None,
            snapshot: None,
            plan: None,
            report: None,
            error: None,
            relink_prepared: None,
            relink_confirm: String::new(),
            relink_backup: false,
            relink_journal: None,
            relink_report: None,
            relink_error: None,
        }
    }
}

struct ForensicsUi {
    partitions_running: bool,
    partitions_rx: Option<Receiver<Result<PartitionReport, String>>>,
    partition_report: Option<PartitionReport>,
    partition_error: Option<String>,
    impact_running: bool,
    impact_cancel: Arc<AtomicBool>,
    impact_rx: Option<Receiver<Result<ImpactReport, String>>>,
    impact_report: Option<ImpactReport>,
    impact_error: Option<String>,
    include_slow: bool,
    include_intact: bool,
    evidence_destination: String,
    evidence_running: bool,
    evidence_rx: Option<Receiver<Result<EvidenceBundle, String>>>,
    evidence_bundle: Option<EvidenceBundle>,
    evidence_error: Option<String>,
    verify_running: bool,
    verify_rx: Option<Receiver<Result<fat::VerifyReport, String>>>,
    verify_report: Option<fat::VerifyReport>,
    verify_error: Option<String>,
}

impl Default for ForensicsUi {
    fn default() -> Self {
        Self {
            partitions_running: false,
            partitions_rx: None,
            partition_report: None,
            partition_error: None,
            impact_running: false,
            impact_cancel: Arc::new(AtomicBool::new(false)),
            impact_rx: None,
            impact_report: None,
            impact_error: None,
            include_slow: true,
            include_intact: false,
            evidence_destination: default_evidence_destination(),
            evidence_running: false,
            evidence_rx: None,
            evidence_bundle: None,
            evidence_error: None,
            verify_running: false,
            verify_rx: None,
            verify_report: None,
            verify_error: None,
        }
    }
}

struct CheckUi {
    use_repair: bool,
    running: bool,
    rx: Option<Receiver<Result<CheckOutcome, String>>>,
    outcome: Option<CheckOutcome>,
    error: Option<String>,
    acknowledge_backup: bool,
    confirmation: String,
}
impl Default for CheckUi {
    fn default() -> Self {
        Self {
            use_repair: false,
            running: false,
            rx: None,
            outcome: None,
            error: None,
            acknowledge_backup: false,
            confirmation: String::new(),
        }
    }
}

struct HexOutcome {
    path: PathBuf,
    result: Result<HexDump, String>,
}

struct HexUi {
    offset_text: String,
    length_text: String,
    width: usize,
    show_ascii: bool,
    loading: bool,
    /// Whether the tab has already tried to load this target automatically.
    auto_loaded: bool,
    rx: Option<Receiver<HexOutcome>>,
    dump: Option<HexDump>,
    error: Option<String>,
    find_text: String,
    find_bytes_text: String,
    find_min_run: usize,
    find_ignore_case: bool,
    find_loading: bool,
    find_progress: Option<FindProgress>,
    find_rx: Option<Receiver<FindMessage>>,
    find_report: Option<FindReport>,
    find_error: Option<String>,
    find_cancel: Arc<AtomicBool>,
}

enum FindMessage {
    Progress(FindProgress),
    Done(Result<FindReport, String>),
}

impl Default for HexUi {
    fn default() -> Self {
        Self {
            offset_text: "0".to_string(),
            length_text: "512".to_string(),
            width: 16,
            show_ascii: true,
            loading: false,
            auto_loaded: false,
            rx: None,
            dump: None,
            error: None,
            find_text: String::new(),
            find_bytes_text: "16MiB".to_string(),
            find_min_run: 4,
            find_ignore_case: false,
            find_loading: false,
            find_progress: None,
            find_rx: None,
            find_report: None,
            find_error: None,
            find_cancel: Arc::new(AtomicBool::new(false)),
        }
    }
}

struct TriageRun {
    triage: triage::Triage,
    trend: Option<history::Trend>,
    scan_used: bool,
    check_used: bool,
}

struct TriageUi {
    running: bool,
    rx: Option<Receiver<Result<TriageRun, String>>>,
    result: Option<TriageRun>,
    error: Option<String>,
    use_last_scan: bool,
    run_check: bool,
}

impl Default for TriageUi {
    fn default() -> Self {
        Self {
            running: false,
            rx: None,
            result: None,
            error: None,
            use_last_scan: true,
            run_check: false,
        }
    }
}

pub struct SectorScopeApp {
    tab: Tab,
    targets: Vec<TargetInfo>,
    selected_path: Option<PathBuf>,
    target: Option<TargetInfo>,
    custom_path: String,
    smart: Option<SmartInfo>,
    health: Option<HealthAssessment>,
    fs_info: Option<FsInfo>,
    info_loading: bool,
    info_rx: Option<Receiver<InfoData>>,
    health_scan: HealthUi,
    triage: TriageUi,
    scan: ScanUi,
    forensics: ForensicsUi,
    salvage: SalvageUi,
    recovery: RecoveryUi,
    check: CheckUi,
    hex: HexUi,
    logs: Vec<String>,
    status: String,
}

impl Default for SectorScopeApp {
    fn default() -> Self {
        Self {
            tab: Tab::Overview,
            targets: Vec::new(),
            selected_path: None,
            target: None,
            custom_path: String::new(),
            smart: None,
            health: None,
            fs_info: None,
            info_loading: false,
            info_rx: None,
            health_scan: HealthUi::default(),
            triage: TriageUi::default(),
            scan: ScanUi::default(),
            forensics: ForensicsUi::default(),
            salvage: SalvageUi::default(),
            recovery: RecoveryUi::default(),
            check: CheckUi::default(),
            hex: HexUi::default(),
            logs: Vec::new(),
            status: "Ready".to_string(),
        }
    }
}

impl SectorScopeApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        configure_style(&cc.egui_ctx);
        let mut app = Self::default();
        app.log("SectorScope started. Raw source access is read-only by default.");
        app.refresh_targets();
        app
    }

    fn log(&mut self, message: impl Into<String>) {
        let message = message.into();
        let stamp = util::now_rfc3339();
        let time = stamp.get(11..19).unwrap_or("--:--:--");
        self.logs.push(format!("[{time}] {message}"));
        if self.logs.len() > 800 {
            self.logs.drain(0..200);
        }
        self.status = message;
    }

    fn refresh_targets(&mut self) {
        match device::list_targets() {
            Ok(targets) => {
                let previous = self.selected_path.clone();
                self.targets = targets;
                self.log(format!("Found {} block target(s).", self.targets.len()));
                if let Some(path) = previous {
                    if let Some(target) = self
                        .targets
                        .iter()
                        .find(|target| target.path == path)
                        .cloned()
                    {
                        self.target = Some(target);
                    } else {
                        self.selected_path = None;
                        self.target = None;
                    }
                }
                if self.target.is_none() {
                    let candidate = self
                        .targets
                        .iter()
                        .find(|target| target.filesystem.is_some())
                        .cloned()
                        .or_else(|| {
                            self.targets
                                .iter()
                                .find(|target| target.kind == TargetKind::Disk)
                                .cloned()
                        })
                        .or_else(|| self.targets.first().cloned());
                    if let Some(target) = candidate {
                        self.select_target(target);
                    }
                }
                self.start_health_scan();
            }
            Err(error) => {
                self.log(format!("Could not enumerate devices: {error}"));
            }
        }
    }

    fn stop_background(&mut self) {
        self.scan.cancel.store(true, Ordering::SeqCst);
        self.recovery.cancel.store(true, Ordering::SeqCst);
        self.scan.running = false;
        self.scan.rx = None;
        self.salvage.cancel.store(true, Ordering::SeqCst);
        self.salvage.running = false;
        self.salvage.exporting = false;
        self.salvage.rx = None;
        self.recovery.running = false;
        self.recovery.rx = None;
        self.check.running = false;
        self.check.rx = None;
        self.hex.loading = false;
        self.hex.rx = None;
        self.hex.find_cancel.store(true, Ordering::SeqCst);
        self.hex.find_loading = false;
        self.hex.find_rx = None;
        self.triage.running = false;
        self.triage.rx = None;
        self.forensics.impact_cancel.store(true, Ordering::SeqCst);
        self.forensics.partitions_running = false;
        self.forensics.partitions_rx = None;
        self.forensics.impact_running = false;
        self.forensics.impact_rx = None;
        self.forensics.verify_running = false;
        self.forensics.verify_rx = None;
        self.forensics.evidence_running = false;
        self.forensics.evidence_rx = None;
        self.recovery.contact.loading = false;
        self.recovery.contact.rx = None;
    }

    fn select_target(&mut self, target: TargetInfo) {
        self.stop_background();
        self.selected_path = Some(target.path.clone());
        self.target = Some(target.clone());
        self.smart = None;
        self.health = None;
        self.fs_info = None;
        self.info_loading = true;
        self.scan.snapshot = None;
        self.scan.report = None;
        self.scan.report_path = None;
        self.scan.error = None;
        self.forensics.partition_report = None;
        self.forensics.partition_error = None;
        self.forensics.impact_report = None;
        self.forensics.impact_error = None;
        self.forensics.verify_report = None;
        self.forensics.verify_error = None;
        self.forensics.evidence_bundle = None;
        self.forensics.evidence_error = None;
        self.recovery.contact.items.clear();
        self.recovery.contact.error = None;
        self.salvage.plan = None;
        self.salvage.report = None;
        self.salvage.snapshot = None;
        self.salvage.error = None;
        self.salvage.relink_prepared = None;
        self.salvage.relink_confirm.clear();
        self.salvage.relink_backup = false;
        self.salvage.relink_journal = None;
        self.salvage.relink_report = None;
        self.salvage.relink_error = None;
        self.salvage.running = false;
        self.salvage.exporting = false;
        self.salvage.rx = None;
        self.salvage.cancel.store(false, Ordering::SeqCst);
        self.recovery.survey = None;
        self.recovery.report = None;
        self.recovery.snapshot = None;
        self.recovery.error = None;
        self.check.outcome = None;
        self.check.error = None;
        self.check.acknowledge_backup = false;
        self.check.confirmation.clear();
        self.hex.dump = None;
        self.hex.error = None;
        self.hex.loading = false;
        self.hex.rx = None;
        self.hex.auto_loaded = false;
        self.hex.find_cancel.store(true, Ordering::SeqCst);
        self.hex.find_loading = false;
        self.hex.find_progress = None;
        self.hex.find_rx = None;
        self.hex.find_report = None;
        self.hex.find_error = None;
        self.triage.result = None;
        self.triage.error = None;
        self.triage.running = false;
        self.triage.rx = None;
        self.log(format!(
            "Selected {} ({}, {}).",
            target.path.display(),
            target.kind.label(),
            util::human_bytes(target.size_bytes)
        ));

        let (tx, rx) = mpsc::channel();
        self.info_rx = Some(rx);
        let path = target.path.clone();
        std::thread::spawn(move || {
            let smart = smart::read_smart(&target);
            let health = smart::assess(&smart, target.rotational);
            let fs = fs::inspect_fs(&target, true);
            let _ = tx.send(InfoData {
                path,
                smart,
                health,
                fs,
            });
        });
    }

    fn poll_info(&mut self) {
        let mut received = None;
        let mut disconnected = false;
        if let Some(rx) = &self.info_rx {
            match rx.try_recv() {
                Ok(data) => received = Some(data),
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => disconnected = true,
            }
        }
        if let Some(data) = received {
            if Some(&data.path) == self.selected_path.as_ref() {
                self.smart = Some(data.smart);
                self.health = Some(data.health);
                self.fs_info = Some(data.fs);
            }
            self.info_loading = false;
            self.info_rx = None;
        } else if disconnected {
            self.info_loading = false;
            self.info_rx = None;
            self.log("Information worker disconnected before returning data.");
        }
    }

    fn poll_scan(&mut self) {
        let mut messages = Vec::new();
        let mut disconnected = false;
        if let Some(rx) = &self.scan.rx {
            loop {
                match rx.try_recv() {
                    Ok(message) => messages.push(message),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        for message in messages {
            match message {
                ScanMessage::Progress(snapshot) => self.scan.snapshot = Some(snapshot),
                ScanMessage::Done {
                    result,
                    report_path,
                    save_error,
                } => {
                    self.scan.running = false;
                    match result {
                        Ok(report) => {
                            let bad = report.error_events;
                            let bytes = report.bytes_read;
                            self.scan.report = Some(report);
                            self.scan.report_path = report_path;
                            if let Some(error) = save_error {
                                self.log(format!("Scan finished but report save failed: {error}"));
                            } else {
                                self.log(format!(
                                    "Scan finished: {} read, {} unreadable sector event(s).",
                                    util::human_bytes(bytes),
                                    bad
                                ));
                            }
                        }
                        Err(error) => {
                            self.scan.error = Some(error.clone());
                            self.log(format!("Scan failed: {error}"));
                        }
                    }
                }
            }
        }
        if disconnected {
            self.scan.rx = None;
            if self.scan.running {
                self.scan.running = false;
                self.scan.error = Some("scan worker stopped unexpectedly".to_string());
            }
        }
    }

    fn start_partition_inspect(&mut self) {
        let Some(target) = self.target.clone() else {
            return;
        };
        if target.is_block_device() && !util::is_root() {
            self.forensics.partition_error = Some(
                "Raw block-device access needs root. Use an image file or launch with sudo."
                    .to_string(),
            );
            return;
        }
        self.forensics.partitions_running = true;
        self.forensics.partition_report = None;
        self.forensics.partition_error = None;
        let (tx, rx) = mpsc::channel();
        self.forensics.partitions_rx = Some(rx);
        self.log("Reading the partition table (read-only)…");
        std::thread::spawn(move || {
            let result = partition::inspect(&target).map_err(|error| error.to_string());
            let _ = tx.send(result);
        });
    }

    fn start_impact(&mut self) {
        let Some(target) = self.target.clone() else {
            return;
        };
        if target.is_block_device() && !util::is_root() {
            self.forensics.impact_error = Some(
                "Raw block-device access needs root. Use an image file or launch with sudo."
                    .to_string(),
            );
            return;
        }
        let include_slow = self.forensics.include_slow;

        let mut spans: Vec<MediaSpan> = Vec::new();
        let mut evidence = Vec::new();
        if let Some(scan) = &self.scan.report {
            if scan.target.path == target.path {
                spans.extend(impact::spans_from_scan(scan, include_slow));
                evidence.push("the last surface scan".to_string());
            }
        }
        if spans.is_empty() {
            let map_path = PathBuf::from(format!("{}.map.json", target.path.display()));
            if map_path.is_file() {
                match report::load_json::<sectorscope_core::image::ImageMap>(&map_path) {
                    Ok(map) => {
                        spans.extend(impact::spans_from_image_map(&map));
                        evidence.push(format!("image map {}", map_path.display()));
                    }
                    Err(error) => {
                        self.forensics.impact_error = Some(format!(
                            "could not read the image map {}: {error}",
                            map_path.display()
                        ));
                        return;
                    }
                }
            }
        }
        if spans.is_empty() {
            self.forensics.impact_error = Some(
                "No bad ranges are known yet. Run a surface scan first, or image the source so a \
                 map file exists next to it."
                    .to_string(),
            );
            return;
        }

        let options = ImpactOptions {
            include_slow,
            include_intact: self.forensics.include_intact,
        };
        let plan = self
            .salvage
            .plan
            .clone()
            .filter(|plan| plan.target.path == target.path);
        let cancel = Arc::new(AtomicBool::new(false));
        self.forensics.impact_cancel = cancel.clone();
        self.forensics.impact_running = true;
        self.forensics.impact_report = None;
        self.forensics.impact_error = None;
        let (tx, rx) = mpsc::channel();
        self.forensics.impact_rx = Some(rx);
        self.log(format!(
            "Mapping {} media range(s) onto files using {}…",
            spans.len(),
            evidence.join(" and ")
        ));
        std::thread::spawn(move || {
            let plan = match plan {
                Some(plan) => Ok(plan),
                None => salvage::plan(
                    &target,
                    &SalvageOptions {
                        destination: PathBuf::from("."),
                        ..Default::default()
                    },
                    &cancel,
                    |_| {},
                )
                .map_err(|error| error.to_string()),
            };
            let result = plan
                .map(|plan| impact::from_plan(&plan, &spans, &options))
                .map_err(|error| {
                    format!(
                        "{error}. A saved plan can be supplied from the salvage tab after it is built."
                    )
                });
            let _ = tx.send(result);
        });
    }

    fn start_verify(&mut self) {
        let Some(report) = &self.salvage.report else {
            self.forensics.verify_error =
                Some("Export a tree first; verification reads its manifest.".to_string());
            return;
        };
        let manifest = report.manifest_path.clone();
        self.forensics.verify_running = true;
        self.forensics.verify_report = None;
        self.forensics.verify_error = None;
        let (tx, rx) = mpsc::channel();
        self.forensics.verify_rx = Some(rx);
        self.log(format!("Re-verifying exported files in {}…", manifest.display()));
        std::thread::spawn(move || {
            let result = fat::verify_export(&manifest).map_err(|error| error.to_string());
            let _ = tx.send(result);
        });
    }

    fn start_evidence(&mut self) {
        let Some(target) = self.target.clone() else {
            self.forensics.evidence_error = Some("Select a target first.".to_string());
            return;
        };
        let destination = PathBuf::from(self.forensics.evidence_destination.trim());
        if destination.as_os_str().is_empty() {
            self.forensics.evidence_error = Some("Choose a destination folder.".to_string());
            return;
        }
        if let Err(error) = std::fs::create_dir_all(&destination) {
            self.forensics.evidence_error =
                Some(format!("cannot create {}: {error}", destination.display()));
            return;
        }
        let stamp = evidence_stamp();

        let mut sources: Vec<EvidenceSource> = Vec::new();
        if let Some(scan) = &self.scan.report {
            if let Some(path) = &self.scan.report_path {
                if path.is_file() {
                    sources.push(
                        EvidenceSource::new(EvidenceKind::Scan, path)
                            .with_label("surface scan saved by the GUI"),
                    );
                }
            } else {
                let path = destination.join(format!("scan-{stamp}.json"));
                if let Err(error) = report::write_json(&path, scan) {
                    self.forensics.evidence_error =
                        Some(format!("cannot write {}: {error}", path.display()));
                    return;
                }
                sources.push(
                    EvidenceSource::new(EvidenceKind::Scan, &path)
                        .with_label("surface scan (in memory)"),
                );
            }
        }
        let map_path = PathBuf::from(format!("{}.map.json", target.path.display()));
        if map_path.is_file() {
            sources.push(EvidenceSource::new(EvidenceKind::ImageMap, &map_path));
        }
        if let Some(report) = &self.forensics.partition_report {
            let path = destination.join(format!("partitions-{stamp}.json"));
            if let Err(error) = report::write_json(&path, report) {
                self.forensics.evidence_error =
                    Some(format!("cannot write {}: {error}", path.display()));
                return;
            }
            sources.push(EvidenceSource::new(EvidenceKind::Partition, &path));
        }
        if let Some(plan) = &self.salvage.plan {
            let path = destination.join(format!("salvage-plan-{stamp}.json"));
            if let Err(error) = report::write_json(&path, plan) {
                self.forensics.evidence_error =
                    Some(format!("cannot write {}: {error}", path.display()));
                return;
            }
            sources.push(EvidenceSource::new(EvidenceKind::SalvagePlan, &path));
        }
        if let Some(report) = &self.salvage.report {
            if report.manifest_path.is_file() {
                sources.push(EvidenceSource::new(
                    EvidenceKind::SalvageManifest,
                    &report.manifest_path,
                ));
            }
        }
        if let Some(report) = &self.forensics.impact_report {
            let path = destination.join(format!("impact-{stamp}.json"));
            if let Err(error) = report::write_json(&path, report) {
                self.forensics.evidence_error =
                    Some(format!("cannot write {}: {error}", path.display()));
                return;
            }
            sources.push(EvidenceSource::new(EvidenceKind::Impact, &path));
        }
        if let Some(report) = &self.forensics.verify_report {
            let path = destination.join(format!("verify-{stamp}.json"));
            if let Err(error) = report::write_json(&path, report) {
                self.forensics.evidence_error =
                    Some(format!("cannot write {}: {error}", path.display()));
                return;
            }
            sources.push(EvidenceSource::new(EvidenceKind::Verify, &path));
        }
        if let Some(smart) = &self.smart {
            let path = destination.join(format!("smart-{stamp}.json"));
            if let Err(error) = report::write_json(&path, smart) {
                self.forensics.evidence_error =
                    Some(format!("cannot write {}: {error}", path.display()));
                return;
            }
            sources.push(EvidenceSource::new(EvidenceKind::Smart, &path));
        }
        if sources.is_empty() {
            self.forensics.evidence_error = Some(
                "Nothing to collect yet. Run a scan, partition inspection, salvage or impact \
                 mapping first."
                    .to_string(),
            );
            return;
        }

        self.forensics.evidence_running = true;
        self.forensics.evidence_bundle = None;
        self.forensics.evidence_error = None;
        let (tx, rx) = mpsc::channel();
        self.forensics.evidence_rx = Some(rx);
        self.log(format!(
            "Collecting {} artifact(s) into {}…",
            sources.len(),
            destination.display()
        ));
        std::thread::spawn(move || {
            let result = evidence::collect(&target, &destination, &sources)
                .map_err(|error| error.to_string());
            let _ = tx.send(result);
        });
    }

    fn poll_forensics(&mut self) {
        if let Some(rx) = &self.forensics.partitions_rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.forensics.partitions_running = false;
                    match result {
                        Ok(report) => {
                            self.log(format!(
                                "Partition table: {} with {} partition(s).",
                                report.scheme.label(),
                                report.entries.len()
                            ));
                            self.forensics.partition_report = Some(report);
                        }
                        Err(error) => {
                            self.log(format!("Partition inspection failed: {error}"));
                            self.forensics.partition_error = Some(error);
                        }
                    }
                    self.forensics.partitions_rx = None;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.forensics.partitions_running = false;
                    self.forensics.partitions_rx = None;
                    self.forensics.partition_error =
                        Some("partition worker stopped unexpectedly".to_string());
                }
            }
        }
        if let Some(rx) = &self.forensics.impact_rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.forensics.impact_running = false;
                    match result {
                        Ok(report) => {
                            self.log(format!(
                                "Impact: {} file(s) damaged, {} slow, {} unassigned bad byte(s).",
                                report.bad_files, report.slow_files, report.unassigned_bad_bytes
                            ));
                            self.forensics.impact_report = Some(report);
                        }
                        Err(error) => {
                            self.log(format!("Impact mapping failed: {error}"));
                            self.forensics.impact_error = Some(error);
                        }
                    }
                    self.forensics.impact_rx = None;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.forensics.impact_running = false;
                    self.forensics.impact_rx = None;
                    self.forensics.impact_error =
                        Some("impact worker stopped unexpectedly".to_string());
                }
            }
        }
        if let Some(rx) = &self.forensics.verify_rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.forensics.verify_running = false;
                    match result {
                        Ok(report) => {
                            self.log(format!(
                                "Verification: {} ok, {} mismatch, {} missing, {} failed.",
                                report.ok, report.mismatched, report.missing, report.failed
                            ));
                            self.forensics.verify_report = Some(report);
                        }
                        Err(error) => {
                            self.log(format!("Verification failed: {error}"));
                            self.forensics.verify_error = Some(error);
                        }
                    }
                    self.forensics.verify_rx = None;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.forensics.verify_running = false;
                    self.forensics.verify_rx = None;
                    self.forensics.verify_error =
                        Some("verification worker stopped unexpectedly".to_string());
                }
            }
        }
        if let Some(rx) = &self.forensics.evidence_rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.forensics.evidence_running = false;
                    match result {
                        Ok(bundle) => {
                            self.log(format!(
                                "Evidence bundle: {} artifact(s), {}.",
                                bundle.entries.len(),
                                util::human_bytes(bundle.total_bytes)
                            ));
                            self.forensics.evidence_bundle = Some(bundle);
                        }
                        Err(error) => {
                            self.log(format!("Evidence bundle failed: {error}"));
                            self.forensics.evidence_error = Some(error);
                        }
                    }
                    self.forensics.evidence_rx = None;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    self.forensics.evidence_running = false;
                    self.forensics.evidence_rx = None;
                    self.forensics.evidence_error =
                        Some("evidence worker stopped unexpectedly".to_string());
                }
            }
        }
    }

    fn start_salvage_plan(&mut self) {
        let Some(target) = self.target.clone() else {
            return;
        };
        if target.is_block_device() && !util::is_root() {
            self.salvage.error = Some(
                "Raw block-device access needs root. Use an image file or launch with sudo."
                    .to_string(),
            );
            return;
        }
        let destination = PathBuf::from(self.salvage.destination.trim());
        if destination.as_os_str().is_empty() {
            self.salvage.error = Some("Choose a destination directory first.".to_string());
            return;
        }
        let options = SalvageOptions {
            destination,
            include_deleted: self.salvage.include_deleted,
            lost_chains: self.salvage.lost_chains,
            include_overwritten: self.salvage.include_overwritten,
            verify: self.salvage.verify,
            resume: self.salvage.resume,
            orphan_inodes: self.salvage.orphan_inodes,
        };
        self.salvage.cancel.store(false, Ordering::SeqCst);
        self.salvage.running = true;
        self.salvage.exporting = false;
        self.salvage.plan = None;
        self.salvage.report = None;
        self.salvage.snapshot = None;
        self.salvage.error = None;
        self.salvage.relink_prepared = None;
        self.salvage.relink_report = None;
        self.salvage.relink_error = None;
        self.salvage.relink_confirm.clear();
        let (tx, rx) = mpsc::channel();
        self.salvage.rx = Some(rx);
        let cancel = self.salvage.cancel.clone();
        self.log("Building a salvage plan (read-only)…");
        std::thread::spawn(move || {
            let result = salvage::plan(&target, &options, &cancel, |snapshot| {
                let _ = tx.send(SalvageMessage::Progress(snapshot.clone()));
            })
            .map_err(|error| error.to_string());
            let _ = tx.send(SalvageMessage::PlanDone(result));
        });
    }

    fn start_salvage_export(&mut self) {
        let Some(plan) = self.salvage.plan.clone() else {
            return;
        };
        let Some(target) = self.target.clone() else {
            return;
        };
        let destination = PathBuf::from(self.salvage.destination.trim());
        if destination != plan.options.destination {
            self.salvage.error = Some(
                "The destination changed since the plan was built. Rebuild the plan.".to_string(),
            );
            return;
        }
        if !plan.space.sufficient {
            self.salvage.error = Some(
                "The plan does not fit the destination. Choose another disk or free space first."
                    .to_string(),
            );
            return;
        }
        if let Err(error) = std::fs::create_dir_all(&destination) {
            self.salvage.error = Some(format!(
                "cannot create destination {}: {error}",
                destination.display()
            ));
            return;
        }
        self.salvage.cancel.store(false, Ordering::SeqCst);
        self.salvage.running = true;
        self.salvage.exporting = true;
        self.salvage.snapshot = None;
        self.salvage.report = None;
        self.salvage.error = None;
        self.salvage.relink_prepared = None;
        self.salvage.relink_report = None;
        self.salvage.relink_error = None;
        self.salvage.relink_confirm.clear();
        let (tx, rx) = mpsc::channel();
        self.salvage.rx = Some(rx);
        let cancel = self.salvage.cancel.clone();
        self.log(format!(
            "Exporting {} entries to {}…",
            plan.entries.len(),
            destination.display()
        ));
        std::thread::spawn(move || {
            let result = fat::export(&target, &plan, &cancel, |snapshot| {
                let _ = tx.send(SalvageMessage::Progress(snapshot.clone()));
            })
            .map_err(|error| error.to_string());
            let _ = tx.send(SalvageMessage::ExportDone(result));
        });
    }

    fn preview_relink(&mut self) {
        let Some(target) = self.target.clone() else {
            return;
        };
        let Some(report) = self.salvage.report.clone() else {
            self.salvage.relink_error =
                Some("Export and verify the files first.".to_string());
            return;
        };
        if target.is_block_device() && !util::is_root() {
            self.salvage.relink_error = Some(
                "Raw block-device access needs root. Use an image file or launch with sudo."
                    .to_string(),
            );
            return;
        }
        self.salvage.relink_error = None;
        match relink::prepare(&target, &report.manifest_path, None) {
            Ok(prepared) => {
                self.log(format!(
                    "Re-link preview: {} file(s), {} write(s), {} byte(s). Nothing was changed.",
                    prepared.plan.entries.len(),
                    prepared.plan.writes.len(),
                    prepared.plan.writes.iter().map(|write| write.length).sum::<u64>()
                ));
                self.salvage.relink_journal = Some(prepared.plan.journal_path.clone());
                self.salvage.relink_prepared = Some(prepared);
            }
            Err(error) => {
                self.salvage.relink_prepared = None;
                self.salvage.relink_error = Some(error.to_string());
            }
        }
    }

    fn apply_relink(&mut self) {
        let Some(target) = self.target.clone() else {
            return;
        };
        let Some(prepared) = self.salvage.relink_prepared.clone() else {
            return;
        };
        if target.size_bytes != prepared.plan.source_size {
            self.salvage.relink_error =
                Some("The target changed size since the preview. Rebuild it.".to_string());
            return;
        }
        let confirmation = self.salvage.relink_confirm.clone();
        match relink::apply(
            &target,
            &prepared,
            &ApplyOptions {
                backup_ack: self.salvage.relink_backup,
                confirmation,
            },
        ) {
            Ok(report) => {
                self.log(format!(
                    "Re-link applied: {} file(s); journal {}. Undo restores the before-image.",
                    report.files_relinked,
                    report.journal_path.display()
                ));
                self.salvage.relink_journal = Some(report.journal_path.clone());
                self.salvage.relink_report = Some(report);
                self.salvage.relink_prepared = None;
                self.salvage.relink_confirm.clear();
                self.salvage.relink_backup = false;
            }
            Err(error) => {
                self.salvage.relink_error = Some(error.to_string());
                self.log(format!("Re-link failed: {error}"));
            }
        }
    }

    fn undo_relink(&mut self) {
        let Some(target) = self.target.clone() else {
            return;
        };
        let Some(journal) = self.salvage.relink_journal.clone() else {
            return;
        };
        match relink::undo(&target, &journal) {
            Ok(report) => {
                self.log(format!(
                    "Undo restored {} sector(s) from {}.",
                    report.sectors,
                    journal.display()
                ));
                self.salvage.relink_report = None;
                self.salvage.relink_prepared = None;
                self.salvage.relink_error = None;
            }
            Err(error) => {
                self.salvage.relink_error = Some(error.to_string());
                self.log(format!("Undo failed: {error}"));
            }
        }
    }

    fn poll_salvage(&mut self) {
        let mut messages = Vec::new();
        let mut disconnected = false;
        if let Some(rx) = &self.salvage.rx {
            loop {
                match rx.try_recv() {
                    Ok(message) => messages.push(message),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        for message in messages {
            match message {
                SalvageMessage::Progress(snapshot) => self.salvage.snapshot = Some(snapshot),
                SalvageMessage::PlanDone(result) => {
                    self.salvage.running = false;
                    self.salvage.exporting = false;
                    match result {
                        Ok(plan) => {
                            self.log(format!(
                                "Salvage plan: {} entries ({} ready, {} partial, {} overwritten); needs {}.",
                                plan.entries.len(),
                                plan.totals.ready,
                                plan.totals.partial,
                                plan.totals.overwritten,
                                util::human_bytes(plan.space.required)
                            ));
                            self.salvage.plan = Some(plan);
                        }
                        Err(error) => {
                            self.salvage.error = Some(error.clone());
                            self.log(format!("Salvage plan failed: {error}"));
                        }
                    }
                }
                SalvageMessage::ExportDone(result) => {
                    self.salvage.running = false;
                    self.salvage.exporting = false;
                    match result {
                        Ok(report) => {
                            self.log(format!(
                                "Salvage export: {} written, {} verified, {} failure(s).",
                                util::human_bytes(report.bytes_written),
                                report.verified,
                                report.failures
                            ));
                            self.salvage.report = Some(report);
                        }
                        Err(error) => {
                            self.salvage.error = Some(error.clone());
                            self.log(format!("Salvage export failed: {error}"));
                        }
                    }
                }
            }
        }
        if disconnected {
            self.salvage.rx = None;
            if self.salvage.running {
                self.salvage.running = false;
                self.salvage.exporting = false;
                self.salvage.error = Some("salvage worker stopped unexpectedly".to_string());
            }
        }
    }

    fn poll_recovery(&mut self) {
        let mut messages = Vec::new();
        let mut disconnected = false;
        if let Some(rx) = &self.recovery.rx {
            loop {
                match rx.try_recv() {
                    Ok(message) => messages.push(message),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        for message in messages {
            match message {
                RecoveryMessage::Progress(snapshot) => {
                    self.recovery.snapshot = Some(snapshot);
                }
                RecoveryMessage::SurveyDone(result) => {
                    self.recovery.running = false;
                    match result {
                        Ok(survey) => {
                            self.log(format!(
                                "Recovery survey: {} complete candidate(s), {} payload.",
                                survey.report.complete_candidates,
                                util::human_bytes(survey.report.complete_bytes)
                            ));
                            self.recovery.report = None;
                            self.recovery.survey = Some(survey);
                        }
                        Err(error) => {
                            self.recovery.error = Some(error.clone());
                            self.log(format!("Recovery survey failed: {error}"));
                        }
                    }
                }
                RecoveryMessage::ExtractDone(result) => {
                    self.recovery.running = false;
                    match result {
                        Ok(recovery) => {
                            self.log(format!(
                                "Recovery extracted {} file(s), {} written.",
                                recovery.files.len(),
                                util::human_bytes(recovery.bytes_written)
                            ));
                            self.recovery.report = Some(recovery);
                        }
                        Err(error) => {
                            self.recovery.error = Some(error.clone());
                            self.log(format!("Recovery extraction failed: {error}"));
                        }
                    }
                }
            }
        }
        if disconnected {
            self.recovery.rx = None;
            if self.recovery.running {
                self.recovery.running = false;
                self.recovery.error = Some("recovery worker stopped unexpectedly".to_string());
            }
        }
    }

    fn start_contact_sheet(&mut self) {
        let Some(report) = &self.recovery.report else {
            self.recovery.contact.error =
                Some("Extract some files first; the sheet reads the recovered copies.".to_string());
            return;
        };
        let mut paths: Vec<(PathBuf, String, u64)> = report
            .files
            .iter()
            .filter(|file| matches!(file.kind, FileKind::Jpeg | FileKind::Png | FileKind::Gif))
            .take(120)
            .map(|file| {
                let name = file
                    .path
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                    .unwrap_or_else(|| file.path.display().to_string());
                (file.path.clone(), name, file.size)
            })
            .collect();
        if paths.is_empty() {
            self.recovery.contact.error =
                Some("The last extraction contains no JPEG, PNG or GIF files.".to_string());
            return;
        }
        paths.shrink_to_fit();
        self.recovery.contact.loading = true;
        self.recovery.contact.error = None;
        self.recovery.contact.items.clear();
        let (tx, rx) = mpsc::channel();
        self.recovery.contact.rx = Some(rx);
        self.log(format!(
            "Building a contact sheet for {} recovered image(s)…",
            paths.len()
        ));
        std::thread::spawn(move || {
            let mut thumbs = Vec::new();
            for (path, name, size) in paths {
                if size > 64 * 1024 * 1024 {
                    continue;
                }
                let decoded = image::ImageReader::open(&path)
                    .and_then(|reader| reader.with_guessed_format())
                    .map_err(|error| error.to_string())
                    .and_then(|reader| reader.decode().map_err(|error| error.to_string()));
                let Ok(decoded) = decoded else {
                    continue;
                };
                let thumb = decoded.thumbnail(220, 160);
                let rgba = thumb.to_rgba8();
                let width = rgba.width() as usize;
                let height = rgba.height() as usize;
                if width == 0 || height == 0 {
                    continue;
                }
                thumbs.push(ContactThumb {
                    path,
                    name,
                    size,
                    image: egui::ColorImage::from_rgba_unmultiplied(
                        [width, height],
                        rgba.as_raw(),
                    ),
                });
            }
            let _ = tx.send(thumbs);
        });
    }

    fn poll_contact(&mut self, ctx: &egui::Context) {
        let mut received = None;
        let mut disconnected = false;
        if let Some(rx) = &self.recovery.contact.rx {
            match rx.try_recv() {
                Ok(thumbs) => received = Some(thumbs),
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => disconnected = true,
            }
        }
        if let Some(thumbs) = received {
            self.recovery.contact.items = thumbs
                .into_iter()
                .map(|thumb| {
                    let [width, height] = thumb.image.size;
                    let source = Vec2::new(width as f32, height as f32);
                    let scale: f32 = (200.0 / source.x)
                        .min(150.0 / source.y)
                        .min(1.0)
                        .max(0.05);
                    let display = source * scale;
                    let texture =
                        ctx.load_texture(&thumb.name, thumb.image, egui::TextureOptions::LINEAR);
                    ContactItem {
                        path: thumb.path,
                        name: thumb.name,
                        size: thumb.size,
                        texture,
                        display,
                    }
                })
                .collect();
            self.recovery.contact.loading = false;
            self.recovery.contact.rx = None;
        } else if disconnected {
            self.recovery.contact.loading = false;
            self.recovery.contact.rx = None;
            self.recovery.contact.error =
                Some("contact-sheet worker stopped unexpectedly".to_string());
        }
    }

    fn poll_check(&mut self) {
        let mut received = None;
        let mut disconnected = false;
        if let Some(rx) = &self.check.rx {
            match rx.try_recv() {
                Ok(result) => received = Some(result),
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => disconnected = true,
            }
        }
        if disconnected {
            self.check.rx = None;
            if self.check.running {
                self.check.running = false;
                self.check.error = Some("check worker stopped unexpectedly".to_string());
            }
        }
        if let Some(result) = received {
            self.check.running = false;
            self.check.rx = None;
            match result {
                Ok(outcome) => {
                    self.log(format!(
                        "Filesystem check: {} ({})",
                        if outcome.success { "success" } else { "attention" },
                        outcome.interpretation
                    ));
                    self.check.outcome = Some(outcome);
                    self.check.error = None;
                }
                Err(error) => {
                    self.check.error = Some(error.clone());
                    self.log(format!("Filesystem check failed: {error}"));
                }
            }
        }
    }

    fn poll_hex(&mut self) {
        let mut received = None;
        let mut disconnected = false;
        if let Some(rx) = &self.hex.rx {
            match rx.try_recv() {
                Ok(outcome) => received = Some(outcome),
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => disconnected = true,
            }
        }
        if disconnected {
            self.hex.rx = None;
            if self.hex.loading {
                self.hex.loading = false;
                self.hex.error = Some("hex worker stopped unexpectedly".to_string());
            }
        }
        if let Some(outcome) = received {
            self.hex.loading = false;
            self.hex.rx = None;
            if Some(&outcome.path) != self.selected_path.as_ref() {
                return;
            }
            match outcome.result {
                Ok(dump) => {
                    let message = match &dump.error {
                        Some(error) => format!(
                            "Hex read at 0x{:x}: {} byte(s), then {error}",
                            dump.offset, dump.bytes_read
                        ),
                        None => format!(
                            "Hex read at 0x{:x}: {} byte(s).",
                            dump.offset, dump.bytes_read
                        ),
                    };
                    self.log(message);
                    self.hex.dump = Some(dump);
                    self.hex.error = None;
                }
                Err(error) => {
                    self.hex.error = Some(error.clone());
                    self.log(format!("Hex read failed: {error}"));
                }
            }
        }
    }

    fn start_hex_read(&mut self) {
        if self.hex.loading {
            return;
        }
        let Some(target) = self.target.clone() else {
            self.hex.error = Some("Select a target first.".to_string());
            return;
        };
        let offset = match util::parse_size(&self.hex.offset_text) {
            Ok(value) => value,
            Err(error) => {
                self.hex.error = Some(format!("Invalid offset: {error}"));
                return;
            }
        };
        let length = match util::parse_size(&self.hex.length_text) {
            Ok(value) => value,
            Err(error) => {
                self.hex.error = Some(format!("Invalid length: {error}"));
                return;
            }
        };
        if length == 0 {
            self.hex.error = Some("Length must be greater than zero.".to_string());
            return;
        }

        let request = HexRequest {
            offset,
            length,
            width: self.hex.width,
        };
        let (tx, rx) = mpsc::channel();
        self.hex.rx = Some(rx);
        self.hex.loading = true;
        self.hex.error = None;
        self.hex.auto_loaded = true;
        let path = target.path.clone();
        self.log(format!(
            "Reading {} byte(s) at 0x{offset:x} from {}.",
            request.length.min(hex::MAX_WINDOW),
            target.path.display()
        ));

        std::thread::spawn(move || {
            let result = hex::read(&target, &request).map_err(|error| error.to_string());
            let _ = tx.send(HexOutcome { path, result });
        });
    }

    fn start_hex_find(&mut self) {
        if self.hex.find_loading {
            return;
        }
        let Some(target) = self.target.clone() else {
            self.hex.find_error = Some("Select a target first.".to_string());
            return;
        };
        let start = match util::parse_size(&self.hex.offset_text) {
            Ok(value) => value,
            Err(error) => {
                self.hex.find_error = Some(format!("Invalid start offset: {error}"));
                return;
            }
        };
        let max_bytes = match util::parse_size(&self.hex.find_bytes_text) {
            Ok(value) => value,
            Err(error) => {
                self.hex.find_error = Some(format!("Invalid search size: {error}"));
                return;
            }
        };
        if max_bytes == 0 {
            self.hex.find_error = Some("Search size must be greater than zero.".to_string());
            return;
        }
        let needle = self.hex.find_text.clone();
        let request = FindRequest {
            start,
            max_bytes,
            needle: needle.clone(),
            min_run: self.hex.find_min_run.max(1),
            ignore_case: self.hex.find_ignore_case,
            limit: 500,
        };
        self.hex.find_cancel.store(false, Ordering::SeqCst);
        self.hex.find_loading = true;
        self.hex.find_progress = None;
        self.hex.find_report = None;
        self.hex.find_error = None;
        let (tx, rx) = mpsc::channel();
        self.hex.find_rx = Some(rx);
        let cancel = self.hex.find_cancel.clone();
        self.log(if needle.is_empty() {
            format!(
                "Searching {} for printable runs from 0x{start:x}…",
                util::human_bytes(max_bytes.min(hex::MAX_FIND_BYTES))
            )
        } else {
            format!(
                "Searching {} for {needle:?} from 0x{start:x}…",
                util::human_bytes(max_bytes.min(hex::MAX_FIND_BYTES))
            )
        });
        std::thread::spawn(move || {
            let result = hex::find(&target, &request, &cancel, |snapshot| {
                let _ = tx.send(FindMessage::Progress(snapshot.clone()));
            })
            .map_err(|error| error.to_string());
            let _ = tx.send(FindMessage::Done(result));
        });
    }

    fn poll_hex_find(&mut self) {
        let mut finished = None;
        let mut disconnected = false;
        if let Some(rx) = &self.hex.find_rx {
            loop {
                match rx.try_recv() {
                    Ok(FindMessage::Progress(snapshot)) => {
                        self.hex.find_progress = Some(snapshot);
                    }
                    Ok(FindMessage::Done(result)) => finished = Some(result),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if let Some(result) = finished {
            self.hex.find_loading = false;
            self.hex.find_rx = None;
            match result {
                Ok(report) => {
                    self.log(format!(
                        "ASCII search: {} match(es) in {}.",
                        report.hits.len(),
                        util::human_bytes(report.bytes_scanned)
                    ));
                    self.hex.find_report = Some(report);
                    self.hex.find_error = None;
                }
                Err(error) => {
                    self.hex.find_error = Some(error.clone());
                    self.log(format!("ASCII search failed: {error}"));
                }
            }
        } else if disconnected {
            self.hex.find_rx = None;
            if self.hex.find_loading {
                self.hex.find_loading = false;
                self.hex.find_error = Some("search worker stopped unexpectedly".to_string());
            }
        }
    }

    fn poll_triage(&mut self) {
        let mut received = None;
        let mut disconnected = false;
        if let Some(rx) = &self.triage.rx {
            match rx.try_recv() {
                Ok(result) => received = Some(result),
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => disconnected = true,
            }
        }
        if disconnected {
            self.triage.rx = None;
            if self.triage.running {
                self.triage.running = false;
                self.triage.error = Some("triage worker stopped unexpectedly".to_string());
            }
        }
        if let Some(result) = received {
            self.triage.running = false;
            self.triage.rx = None;
            match result {
                Ok(run) => {
                    self.log(format!(
                        "Triage: {} ({})",
                        run.triage.verdict.label(),
                        run.triage.confidence.label()
                    ));
                    if let Some(trend) = &run.trend {
                        for warning in &trend.warnings {
                            self.log(format!("Trend: {warning}"));
                        }
                    }
                    self.triage.result = Some(run);
                    self.triage.error = None;
                }
                Err(error) => {
                    self.triage.error = Some(error.clone());
                    self.log(format!("Triage failed: {error}"));
                }
            }
        }
    }

    fn start_triage(&mut self) {
        if self.triage.running {
            return;
        }
        let Some(target) = self.target.clone() else {
            self.triage.error = Some("Select a target first.".to_string());
            return;
        };
        let scan_facts = if self.triage.use_last_scan {
            self.scan.report.as_ref().map(ScanFacts::from)
        } else {
            None
        };
        let scan_used = scan_facts.is_some();
        let run_check = self.triage.run_check;
        let (tx, rx) = mpsc::channel();
        self.triage.rx = Some(rx);
        self.triage.running = true;
        self.triage.error = None;
        self.triage.result = None;
        self.log(format!(
            "Running damage triage on {}{}.",
            target.path.display(),
            if scan_used {
                " with the last scan report"
            } else {
                ""
            }
        ));

        std::thread::spawn(move || {
            let smart_info = smart::read_smart(&target);
            let health = smart::assess(&smart_info, target.rotational);
            let check_facts = if run_check {
                let fs_info = fs::inspect_fs(&target, true);
                fs_info
                    .check
                    .as_ref()
                    .and_then(|plan| fs::run_check(&target, plan, false, None).ok())
                    .map(|outcome| CheckFacts::from(&outcome))
            } else {
                None
            };
            let check_used = check_facts.is_some();
            let mounted = device::mounted_read_write(&target);
            let result = triage::classify(
                Some(&smart_info),
                Some(&health),
                scan_facts,
                check_facts,
                mounted,
            );
            let trend = if smart_info.available {
                history::record(&target, &smart_info, &health).ok()
            } else {
                None
            };
            let _ = tx.send(Ok(TriageRun {
                triage: result,
                trend,
                scan_used,
                check_used,
            }));
        });
    }

    fn start_health_scan(&mut self) {
        if self.health_scan.running {
            return;
        }
        let targets = match device::physical_targets() {
            Ok(targets) => targets,
            Err(error) => {
                self.health_scan.error = Some(error.to_string());
                self.log(format!("Could not enumerate drives for health scan: {error}"));
                return;
            }
        };
        if targets.is_empty() {
            self.health_scan.items.clear();
            self.health_scan.error = None;
            return;
        }

        let (tx, rx) = mpsc::channel();
        self.health_scan.rx = Some(rx);
        self.health_scan.running = true;
        self.health_scan.error = None;
        self.log(format!(
            "Checking SMART health of {} drive(s)...",
            targets.len()
        ));

        std::thread::spawn(move || {
            let mut items = Vec::with_capacity(targets.len());
            for target in targets {
                let flash = flash::inspect(&target);
                let smart = flash.smart.clone();
                let health = flash.health.clone();
                items.push(DiskHealth {
                    target,
                    smart,
                    health,
                    flash,
                });
            }
            let _ = tx.send(Ok(items));
        });
    }

    fn poll_health(&mut self) {
        let mut received = None;
        let mut disconnected = false;
        if let Some(rx) = &self.health_scan.rx {
            match rx.try_recv() {
                Ok(result) => received = Some(result),
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => disconnected = true,
            }
        }
        if disconnected {
            self.health_scan.rx = None;
            if self.health_scan.running {
                self.health_scan.running = false;
                self.health_scan.error = Some("health worker stopped unexpectedly".to_string());
            }
        }
        if let Some(result) = received {
            self.health_scan.rx = None;
            self.health_scan.running = false;
            match result {
                Ok(items) => {
                    let attention = items
                        .iter()
                        .filter(|item| item.health.grade >= HealthGrade::Warning)
                        .count();
                    let unknown = items
                        .iter()
                        .filter(|item| item.health.grade == HealthGrade::Unknown)
                        .count();
                    self.log(format!(
                        "Health scan complete: {} drive(s), {} need attention, {} unknown.",
                        items.len(),
                        attention,
                        unknown
                    ));
                    self.health_scan.items = items;
                    self.health_scan.error = None;
                }
                Err(error) => {
                    self.health_scan.error = Some(error.clone());
                    self.log(format!("Health scan failed: {error}"));
                }
            }
        }
    }

    fn poll_background(&mut self, ctx: &egui::Context) {
        self.poll_info();
        self.poll_health();
        self.poll_triage();
        self.poll_scan();
        self.poll_forensics();
        self.poll_salvage();
        self.poll_recovery();
        self.poll_contact(ctx);
        self.poll_check();
        self.poll_hex();
        self.poll_hex_find();
        if self.info_loading
            || self.health_scan.running
            || self.triage.running
            || self.scan.running
            || self.forensics.partitions_running
            || self.forensics.impact_running
            || self.forensics.verify_running
            || self.forensics.evidence_running
            || self.salvage.running
            || self.recovery.running
            || self.recovery.contact.loading
            || self.check.running
            || self.hex.loading
            || self.hex.find_loading
        {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
    }

    fn start_scan(&mut self) {
        let Some(target) = self.target.clone() else {
            self.scan.error = Some("Select a target first.".to_string());
            return;
        };
        if target.is_block_device() && !util::is_root() {
            self.scan.error = Some(
                "Raw block-device access needs root. Relaunch the GUI with sudo (or install the \
                 planned privileged helper). Image-file scans do not need root."
                    .to_string(),
            );
            self.log("Scan refused: raw device access needs root.");
            return;
        }

        let options = ScanOptions {
            chunk_size: 4 * 1024 * 1024,
            tiles: self.scan.tiles,
            slow_threshold_ms: self.scan.slow_ms,
            max_retries: 1,
            stop_on_error: self.scan.stop_on_error,
            direct_io: self.scan.direct,
            include_smart: self.scan.include_smart,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.scan.cancel = cancel.clone();
        self.scan.running = true;
        self.scan.snapshot = None;
        self.scan.report = None;
        self.scan.report_path = None;
        self.scan.error = None;
        let (tx, rx) = mpsc::channel();
        self.scan.rx = Some(rx);
        self.log(format!(
            "Starting read-only scan of {} ({} tiles).",
            target.path.display(),
            self.scan.tiles
        ));

        std::thread::spawn(move || {
            let result = scan::scan(&target, &options, None, &cancel, |snapshot| {
                let _ = tx.send(ScanMessage::Progress(snapshot.clone()));
            });
            match result {
                Ok(report) => {
                    let report_path = report::default_report_path("scan", &target.name);
                    let save_error = report::write_json(&report_path, &report)
                        .err()
                        .map(|error| error.to_string());
                    let _ = tx.send(ScanMessage::Done {
                        result: Ok(report),
                        report_path: Some(report_path),
                        save_error,
                    });
                }
                Err(error) => {
                    let _ = tx.send(ScanMessage::Done {
                        result: Err(error.to_string()),
                        report_path: None,
                        save_error: None,
                    });
                }
            }
        });
    }

    fn start_survey(&mut self) {
        let Some(target) = self.target.clone() else {
            return;
        };
        let destination = PathBuf::from(self.recovery.destination.trim());
        if destination.as_os_str().is_empty() {
            self.recovery.error = Some("Choose a recovery destination folder.".to_string());
            return;
        }
        if let Err(error) = std::fs::create_dir_all(&destination) {
            self.recovery.error = Some(format!(
                "Could not create {}: {error}",
                destination.display()
            ));
            return;
        }
        if self.recovery.kinds.is_empty() {
            self.recovery.error = Some("Select at least one file type.".to_string());
            return;
        }
        let mut options = RecoveryOptions::new(self.recovery.kinds.clone(), destination);
        options.min_size = self.recovery.min_size;
        options.salvage_truncated = self.recovery.salvage;

        let cancel = Arc::new(AtomicBool::new(false));
        self.recovery.cancel = cancel.clone();
        self.recovery.running = true;
        self.recovery.snapshot = None;
        self.recovery.survey = None;
        self.recovery.report = None;
        self.recovery.error = None;
        self.recovery.contact.items.clear();
        self.recovery.contact.error = None;
        let (tx, rx) = mpsc::channel();
        self.recovery.rx = Some(rx);
        self.log("Starting read-only recovery survey...");
        std::thread::spawn(move || {
            let result = carve::survey(&target, &options, &cancel, |snapshot| {
                let _ = tx.send(RecoveryMessage::Progress(snapshot.clone()));
            });
            let message = match result {
                Ok(survey) => RecoveryMessage::SurveyDone(Ok(SurveyState {
                    report: survey.report,
                    candidates: Arc::new(survey.candidates),
                })),
                Err(error) => RecoveryMessage::SurveyDone(Err(error.to_string())),
            };
            let _ = tx.send(message);
        });
    }

    fn start_extract(&mut self) {
        let Some(target) = self.target.clone() else {
            return;
        };
        let Some(survey) = self.recovery.survey.clone() else {
            self.recovery.error = Some("Run a survey first.".to_string());
            return;
        };
        let mut options =
            RecoveryOptions::new(self.recovery.kinds.clone(), PathBuf::from(&self.recovery.destination));
        options.min_size = self.recovery.min_size;
        options.salvage_truncated = self.recovery.salvage;
        let cancel = Arc::new(AtomicBool::new(false));
        self.recovery.cancel = cancel.clone();
        self.recovery.running = true;
        self.recovery.snapshot = None;
        self.recovery.report = None;
        self.recovery.error = None;
        self.recovery.contact.items.clear();
        self.recovery.contact.error = None;
        let (tx, rx) = mpsc::channel();
        self.recovery.rx = Some(rx);
        self.log("Extracting selected recoverable files...");
        std::thread::spawn(move || {
            let result = carve::extract(&target, &survey.candidates, &options, &cancel, |snapshot| {
                let _ = tx.send(RecoveryMessage::Progress(snapshot.clone()));
            });
            let message = match result {
                Ok(report) => RecoveryMessage::ExtractDone(Ok(report)),
                Err(error) => RecoveryMessage::ExtractDone(Err(error.to_string())),
            };
            let _ = tx.send(message);
        });
    }

    fn start_check(&mut self, repair: bool) {
        let Some(target) = self.target.clone() else {
            return;
        };
        let Some(fs_info) = self.fs_info.clone() else {
            self.check.error = Some("Filesystem information is still loading.".to_string());
            return;
        };
        let plan = if repair {
            fs_info.repair.clone()
        } else {
            fs_info.check.clone()
        };
        let Some(plan) = plan else {
            self.check.error = Some("No plan available for this filesystem.".to_string());
            return;
        };

        let authority = if repair {
            Some(RepairAuthority {
                confirmation: self.check.confirmation.clone(),
                acknowledge_backup: self.check.acknowledge_backup,
            })
        } else {
            None
        };
        self.check.running = true;
        self.check.outcome = None;
        self.check.error = None;
        let (tx, rx) = mpsc::channel();
        self.check.rx = Some(rx);
        self.log(format!(
            "Running {} filesystem {} on {}...",
            if repair { "repair" } else { "read-only check" },
            plan.command_preview,
            target.path.display()
        ));
        std::thread::spawn(move || {
            let result = fs::run_check(&target, &plan, repair, authority.as_ref())
                .map_err(|error| error.to_string());
            let _ = tx.send(result);
        });
    }

    fn progress_strip(&mut self, ctx: &egui::Context) {
        let Some(state) = self.active_progress() else {
            return;
        };
        egui::TopBottomPanel::top("global_progress")
            .exact_height(52.0)
            .show(ctx, |ui| {
                ui.add_space(3.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(state.stage).strong().color(ACCENT));
                    ui.label(RichText::new(&state.detail).small().color(MUTED));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if !state.right.is_empty() {
                            ui.label(RichText::new(&state.right).small().color(MUTED));
                        }
                    });
                });
                let mut bar = egui::ProgressBar::new(if state.indeterminate {
                    0.0
                } else {
                    state.fraction.clamp(0.0, 1.0)
                })
                .desired_width(ui.available_width())
                .fill(ACCENT)
                .animate(true);
                bar = if state.indeterminate {
                    bar.text("working…")
                } else {
                    bar.text(format!("{:.2}%", state.fraction.clamp(0.0, 1.0) * 100.0))
                };
                ui.add(bar);
            });
    }

    fn active_progress(&self) -> Option<GlobalProgress> {
        if self.scan.running {
            if let Some(snapshot) = &self.scan.snapshot {
                return Some(GlobalProgress {
                    stage: "Surface scan",
                    detail: format!(
                        "{} / {}  ·  {}  ·  ETA {}",
                        util::human_bytes(snapshot.bytes_done),
                        util::human_bytes(snapshot.total_bytes),
                        util::human_rate(snapshot.speed_bps),
                        snapshot
                            .eta_seconds
                            .map(util::format_duration)
                            .unwrap_or_else(|| "estimating".to_string())
                    ),
                    right: format!("elapsed {}", util::format_duration(snapshot.elapsed_seconds)),
                    fraction: snapshot.percent / 100.0,
                    indeterminate: false,
                });
            }
            return Some(GlobalProgress {
                stage: "Surface scan",
                detail: "opening the device".to_string(),
                right: String::new(),
                fraction: 0.0,
                indeterminate: true,
            });
        }
        if self.salvage.running {
            if let Some(snapshot) = &self.salvage.snapshot {
                let detail = match &snapshot.current_path {
                    Some(path) if snapshot.phase == "export" => {
                        format!("writing {}", path.chars().take(60).collect::<String>())
                    }
                    _ => format!("{} entries found", snapshot.entries_found),
                };
                return Some(GlobalProgress {
                    stage: if snapshot.phase == "export" {
                        "FAT export"
                    } else {
                        "Salvage plan"
                    },
                    detail,
                    right: format!("{} file(s)", snapshot.files_written),
                    fraction: snapshot.sample.fraction,
                    indeterminate: false,
                });
            }
            return Some(GlobalProgress {
                stage: "Filesystem salvage",
                detail: "reading the filesystem".to_string(),
                right: String::new(),
                fraction: 0.0,
                indeterminate: true,
            });
        }
        if self.recovery.running {
            if let Some(snapshot) = &self.recovery.snapshot {
                return Some(GlobalProgress {
                    stage: "Recovery",
                    detail: format!(
                        "{}  ·  {} candidate(s)  ·  {} file(s)",
                        snapshot.phase, snapshot.candidates_found, snapshot.files_written
                    ),
                    right: format!("{} / {}", util::human_bytes(snapshot.bytes_done), util::human_bytes(snapshot.total_bytes)),
                    fraction: snapshot.percent / 100.0,
                    indeterminate: false,
                });
            }
            return Some(GlobalProgress {
                stage: "Recovery",
                detail: "preparing".to_string(),
                right: String::new(),
                fraction: 0.0,
                indeterminate: true,
            });
        }
        if self.hex.find_loading {
            if let Some(progress) = &self.hex.find_progress {
                return Some(GlobalProgress {
                    stage: "ASCII search",
                    detail: format!("{} match(es)", progress.hits),
                    right: format!(
                        "{} / {}",
                        util::human_bytes(progress.bytes_done),
                        util::human_bytes(progress.total_bytes)
                    ),
                    fraction: if progress.total_bytes > 0 {
                        progress.bytes_done as f32 / progress.total_bytes as f32
                    } else {
                        0.0
                    },
                    indeterminate: false,
                });
            }
            return Some(GlobalProgress {
                stage: "ASCII search",
                detail: "opening the target".to_string(),
                right: String::new(),
                fraction: 0.0,
                indeterminate: true,
            });
        }
        let (stage, detail) = if self.check.running {
            ("Filesystem check", "running the read-only tool")
        } else if self.triage.running {
            ("Damage triage", "collecting SMART, scan and filesystem evidence")
        } else if self.hex.loading {
            ("Hex read", "reading a bounded window")
        } else if self.health_scan.running {
            ("Health sweep", "querying every physical drive")
        } else if self.info_loading {
            ("Device info", "reading SMART and filesystem metadata")
        } else {
            return None;
        };
        Some(GlobalProgress {
            stage,
            detail: detail.to_string(),
            right: String::new(),
            fraction: 0.0,
            indeterminate: true,
        })
    }

    fn top_bar(&mut self, ctx: &egui::Context) {
        let mut refresh = false;
        egui::TopBottomPanel::top("top")
            .exact_height(48.0)
            .show(ctx, |ui| {
                let compact = ui.available_width() < 1420.0;
                ui.horizontal_centered(|ui| {
                    ui.label(
                        RichText::new("SectorScope")
                            .size(20.0)
                            .strong()
                            .color(ACCENT),
                    );
                    if !compact {
                        ui.label(
                            RichText::new("disk triage & recovery")
                                .small()
                                .color(MUTED),
                        );
                    }
                    ui.separator();
                    ui.selectable_value(&mut self.tab, Tab::Overview, "Overview");
                    ui.selectable_value(&mut self.tab, Tab::Health, "Health");
                    ui.selectable_value(&mut self.tab, Tab::Triage, "Triage");
                    ui.selectable_value(
                        &mut self.tab,
                        Tab::Scan,
                        if compact { "Scan" } else { "Surface scan" },
                    );
                    ui.selectable_value(
                        &mut self.tab,
                        Tab::Hex,
                        if compact { "Hex" } else { "Hex / ASCII" },
                    );
                    ui.selectable_value(
                        &mut self.tab,
                        Tab::Forensics,
                        if compact { "Forensic" } else { "Forensics" },
                    );
                    ui.selectable_value(
                        &mut self.tab,
                        Tab::Salvage,
                        if compact { "Salvage" } else { "Filesystem salvage" },
                    );
                    ui.selectable_value(
                        &mut self.tab,
                        Tab::Recover,
                        if compact { "Recover" } else { "Recovery" },
                    );
                    ui.selectable_value(
                        &mut self.tab,
                        Tab::Check,
                        if compact { "Check" } else { "Check / repair" },
                    );
                    ui.selectable_value(&mut self.tab, Tab::Log, "Log");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .button(if compact { "Refresh" } else { "Refresh devices" })
                            .clicked()
                        {
                            refresh = true;
                        }
                        let (label, color) = if util::is_root() {
                            ("root", GREEN)
                        } else {
                            ("user mode", YELLOW)
                        };
                        ui.label(RichText::new(label).small().color(color));
                        ui.label(
                            RichText::new(if compact {
                                "READ-ONLY"
                            } else {
                                "READ-ONLY DEFAULT"
                            })
                            .small()
                            .strong()
                            .color(GREEN),
                        );
                    });
                });
            });
        if refresh {
            self.refresh_targets();
        }
    }

    fn left_panel(&mut self, ctx: &egui::Context) {
        let mut selected = None;
        let mut open_path = false;
        let health_items = self.health_scan.items.clone();
        egui::SidePanel::left("targets")
            .resizable(true)
            .default_width(350.0)
            .min_width(260.0)
            .max_width(520.0)
            .show(ctx, |ui| {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.heading("Targets");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Refresh").clicked() {
                            self.refresh_targets();
                        }
                    });
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Open").clicked() {
                            open_path = true;
                        }
                        ui.add(
                            egui::TextEdit::singleline(&mut self.custom_path)
                                .hint_text("/dev/sdb or /path/image.img")
                                .desired_width(ui.available_width()),
                        );
                    });
                });
                ui.add_space(6.0);
                ui.separator();

                // Reserve the footer before the list so it can never overlap the
                // last targets.  Measure the wrapped text so the reserved height
                // matches the current panel width.
                let footer_height = {
                    let width = ui.available_width();
                    let font = egui::TextStyle::Small.resolve(ui.style());
                    let spacing = ui.spacing().item_spacing.y;
                    let measure = |text: &str| {
                        ui.fonts(|fonts| {
                            fonts
                                .layout(text.to_owned(), font.clone(), Color32::WHITE, width)
                                .size()
                                .y
                        })
                    };
                    let mut height = 10.0;
                    if !util::is_root() {
                        height +=
                            measure("Raw devices need sudo. Image files work unprivileged.")
                                + spacing;
                    }
                    height += measure("Never write recovered data to the source disk.");
                    height + 6.0
                };
                egui::TopBottomPanel::bottom("targets_footer")
                    .frame(egui::Frame::NONE)
                    .exact_height(footer_height)
                    .show_inside(ui, |ui| {
                        ui.add_space(4.0);
                        ui.separator();
                        if !util::is_root() {
                            ui.label(
                                RichText::new(
                                    "Raw devices need sudo. Image files work unprivileged.",
                                )
                                .small()
                                .color(YELLOW),
                            );
                        }
                        ui.label(
                            RichText::new("Never write recovered data to the source disk.")
                                .small()
                                .color(MUTED),
                        );
                    });

                let targets = self.targets.clone();
                egui::ScrollArea::vertical()
                    .id_salt("targets_list")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if targets.is_empty() {
                            ui.label(
                                RichText::new(
                                    "No block devices found. You can still open a disk image file.",
                                )
                                .color(MUTED),
                            );
                        }
                        for target in targets {
                            let is_selected = self.selected_path.as_ref() == Some(&target.path);
                            let title = format!(
                                "{}   {}",
                                target.name,
                                util::human_bytes(target.size_bytes)
                            );
                            let disk_key = device::resolve_disk_path(&target);
                            let disk_health = health_items
                                .iter()
                                .find(|item| device::resolve_disk_path(&item.target) == disk_key);
                            ui.horizontal(|ui| {
                                if ui
                                    .add(egui::SelectableLabel::new(
                                        is_selected,
                                        RichText::new(title).strong(),
                                    ))
                                    .clicked()
                                {
                                    selected = Some(target.clone());
                                }
                                if let Some(item) = disk_health {
                                    ui.label(
                                        RichText::new(item.health.grade.label())
                                            .small()
                                            .strong()
                                            .color(grade_color(item.health.grade)),
                                    );
                                }
                            });
                            let mut line = format!(
                                "{} • {}",
                                target.kind.label(),
                                target.filesystem.as_deref().unwrap_or("no filesystem")
                            );
                            if target.removable {
                                line.push_str(" • removable");
                            }
                            if !target.mountpoints.is_empty() {
                                line.push_str(" • mounted");
                            }
                            ui.label(RichText::new(line).small().color(if target.mountpoints.is_empty() {
                                MUTED
                            } else {
                                YELLOW
                            }));
                            if let Some(model) = &target.model {
                                ui.label(
                                    RichText::new(truncate(model, 42))
                                        .small()
                                        .color(Color32::from_gray(120)),
                                );
                            }
                            ui.add_space(4.0);
                        }
                    });
            });

        if open_path {
            let path = PathBuf::from(self.custom_path.trim());
            if path.as_os_str().is_empty() {
                return;
            }
            match device::inspect_target(&path) {
                Ok(target) => self.select_target(target),
                Err(error) => self.log(format!("Could not open {}: {error}", path.display())),
            }
        }
        if let Some(target) = selected {
            self.select_target(target);
        }
    }

    fn bottom_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("bottom").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("SectorScope v{}", sectorscope_core::VERSION))
                        .small()
                        .color(MUTED),
                );
                ui.separator();
                if let Some(target) = &self.target {
                    ui.label(
                        RichText::new(format!(
                            "{} • {} • {}",
                            target.name,
                            util::human_bytes(target.size_bytes),
                            target.kind.label()
                        ))
                        .small(),
                    );
                } else {
                    ui.label(RichText::new("no target selected").small().color(MUTED));
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new(&self.status).small().color(MUTED));
                });
            });
        });
    }

    fn welcome(&mut self, ui: &mut egui::Ui) {
        ui.add_space(40.0);
        ui.vertical_centered(|ui| {
            ui.label(
                RichText::new("SectorScope")
                    .size(42.0)
                    .strong()
                    .color(ACCENT),
            );
            ui.label(
                RichText::new("Read-only disk triage, surface scan and file carving")
                    .size(16.0)
                    .color(MUTED),
            );
            ui.add_space(16.0);
            ui.label("1. Select a disk or partition on the left.");
            ui.label("2. Open the Health tab to see every drive's state and usage age.");
            ui.label("3. Review SMART health, usage age and filesystem metadata.");
            ui.label("4. Run a read-only surface scan and watch the block map.");
            ui.label("5. Separate media, cable and filesystem damage in the Triage tab.");
            ui.label("6. Inspect raw bytes at any offset in the Hex / ASCII tab.");
            ui.label("7. Survey recoverable files by type, then extract to a separate disk.");
            ui.add_space(16.0);
            ui.label(
                RichText::new(
                    "No writes are made to the source. Filesystem repair is gated behind an \
                     exact confirmation string.",
                )
                .color(YELLOW),
            );
        });
    }

    fn overview(&mut self, ui: &mut egui::Ui) {
        let Some(target) = self.target.clone() else {
            self.welcome(ui);
            return;
        };
        ui.horizontal(|ui| {
            ui.heading(target.display_name());
            badge(ui, target.kind.label(), ACCENT);
            if target.removable {
                badge(ui, "removable", YELLOW);
            }
            if !target.mountpoints.is_empty() {
                badge(ui, "mounted", ORANGE);
            }
        });
        ui.label(
            RichText::new(format!(
                "{}   •   {}   •   {}",
                target.path.display(),
                util::human_bytes(target.size_bytes),
                target.media_type()
            ))
            .color(MUTED),
        );
        ui.add_space(8.0);

        egui::ScrollArea::vertical()
            .id_salt("health_tab")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.health_card(ui);
                self.identity_card(ui, &target);
                self.filesystem_card(ui);
                self.safety_card(ui, &target);
            });
    }

    fn health_card(&mut self, ui: &mut egui::Ui) {
        let health = self.health.clone();
        let smart = self.smart.clone();
        let loading = self.info_loading;
        card(ui, "Health & age", |ui| {
            if loading {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Reading SMART telemetry and filesystem metadata...");
                });
                return;
            }
            match health {
                Some(health) => {
                    let color = grade_color(health.grade);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(health.grade.label())
                                .size(26.0)
                                .strong()
                                .color(color),
                        );
                        ui.label(health.summary.clone());
                    });
                    if let Some(score) = health.score {
                        ui.add(
                            egui::ProgressBar::new(score as f32 / 100.0)
                                .desired_width(ui.available_width().min(420.0))
                                .fill(color)
                                .text(format!("health score {score}/100")),
                        );
                    }
                    ui.add_space(4.0);
                    egui::Grid::new("health_grid")
                        .num_columns(2)
                        .spacing([16.0, 4.0])
                        .show(ui, |ui| {
                            if let Some(hours) = smart.as_ref().and_then(|smart| smart.power_on_hours) {
                                kv(ui, "Power-on hours", format!("{hours} h"));
                                kv(
                                    ui,
                                    "Usage age",
                                    format!(
                                        "{:.1} days ({:.2} years of power-on time)",
                                        hours as f64 / 24.0,
                                        hours as f64 / 8760.0
                                    ),
                                );
                            } else if let Some(days) = health.usage_age_days {
                                kv(ui, "Usage age", format!("{days:.1} days"));
                            } else {
                                kv(ui, "Usage age", "unknown");
                            }
                            kv(ui, "Calendar age", "unknown (not exposed by SMART)");
                            if let Some(smart) = &smart {
                                if let Some(cycles) = smart.power_cycles {
                                    kv(ui, "Power cycles", cycles.to_string());
                                }
                                if let Some(temp) = smart.temperature_c {
                                    kv(ui, "Temperature", format!("{temp:.0} C"));
                                }
                                if let Some(value) = smart.reallocated_sectors {
                                    kv(ui, "Reallocated sectors", value.to_string());
                                }
                                if let Some(value) = smart.pending_sectors {
                                    kv(ui, "Pending sectors", value.to_string());
                                }
                                if let Some(value) = smart.uncorrectable_sectors {
                                    kv(ui, "Uncorrectable sectors", value.to_string());
                                }
                                if let Some(value) = smart.crc_errors {
                                    kv(ui, "Interface CRC errors", value.to_string());
                                }
                                if let Some(used) = smart.nvme_percentage_used {
                                    kv(ui, "NVMe endurance used", format!("{used}%"));
                                }
                                if let Some(written) = smart.total_bytes_written {
                                    kv(ui, "Total written", util::human_bytes(written));
                                }
                            }
                        });
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(health.calendar_age_note.clone())
                            .small()
                            .color(MUTED),
                    );
                    if !health.reasons.is_empty() {
                        ui.add_space(4.0);
                        for reason in &health.reasons {
                            ui.label(format!("• {reason}"));
                        }
                    }
                }
                None => {
                    ui.label("No health data yet.");
                    if let Some(smart) = &smart {
                        if let Some(error) = &smart.error {
                            ui.label(RichText::new(error.clone()).color(ORANGE));
                        }
                    }
                }
            }
        });
    }

    fn identity_card(&mut self, ui: &mut egui::Ui, target: &TargetInfo) {
        card(ui, "Identity & geometry", |ui| {
            egui::Grid::new("identity_grid")
                .num_columns(2)
                .spacing([16.0, 4.0])
                .show(ui, |ui| {
                    kv(ui, "Path", target.path.display().to_string());
                    kv(ui, "Type", target.kind.label().to_string());
                    kv(ui, "Size", format!("{} ({} bytes)", util::human_bytes(target.size_bytes), target.size_bytes));
                    kv(ui, "Model", target.model.clone().unwrap_or_else(|| "-".to_string()));
                    kv(ui, "Vendor", target.vendor.clone().unwrap_or_else(|| "-".to_string()));
                    kv(ui, "Serial", target.serial.clone().unwrap_or_else(|| "-".to_string()));
                    kv(ui, "Firmware", target.firmware.clone().unwrap_or_else(|| "-".to_string()));
                    kv(ui, "Transport", target.transport.clone().unwrap_or_else(|| "-".to_string()));
                    kv(ui, "Media", target.media_type().to_string());
                    kv(
                        ui,
                        "Sector size",
                        format!(
                            "logical {} / physical {}",
                            target.logical_sector_size,
                            target
                                .physical_sector_size
                                .map(|value| value.to_string())
                                .unwrap_or_else(|| "unknown".to_string())
                        ),
                    );
                    kv(ui, "Read-only flag", yes_no(target.read_only));
                    kv(ui, "Removable", yes_no(target.removable));
                    kv(ui, "Parent disk", target.parent.clone().unwrap_or_else(|| "-".to_string()));
                    kv(
                        ui,
                        "Partition table",
                        target.partition_table.clone().unwrap_or_else(|| "-".to_string()),
                    );
                    kv(ui, "Label", target.label.clone().unwrap_or_else(|| "-".to_string()));
                    kv(ui, "UUID", target.uuid.clone().unwrap_or_else(|| "-".to_string()));
                    if let Some(smart) = &self.smart {
                        if let Some(serial) = &smart.serial {
                            if target.serial.is_none() {
                                kv(ui, "SMART serial", serial.clone());
                            }
                        }
                    }
                });
        });
    }

    fn filesystem_card(&mut self, ui: &mut egui::Ui) {
        let fs_info = self.fs_info.clone();
        card(ui, "Filesystem", |ui| {
            let Some(info) = fs_info else {
                ui.label("Loading filesystem information...");
                return;
            };
            egui::Grid::new("fs_grid")
                .num_columns(2)
                .spacing([16.0, 4.0])
                .show(ui, |ui| {
                    kv(ui, "Type", info.fstype.clone().unwrap_or_else(|| "not detected".to_string()));
                    kv(ui, "Label", info.label.clone().unwrap_or_else(|| "-".to_string()));
                    kv(ui, "UUID", info.uuid.clone().unwrap_or_else(|| "-".to_string()));
                    kv(ui, "Mounted", yes_no(info.mounted));
                    kv(ui, "Read-write mount", yes_no(info.mounted_read_write));
                    if !info.mountpoints.is_empty() {
                        kv(ui, "Mountpoints", info.mountpoints.join(", "));
                    }
                    if let Some(value) = &info.metadata.created {
                        kv(ui, "Filesystem created", value.clone());
                    }
                    if let Some(value) = &info.metadata.last_checked {
                        kv(ui, "Last checked", value.clone());
                    }
                    if let Some(value) = &info.metadata.last_mounted {
                        kv(ui, "Last mounted", value.clone());
                    }
                    if let Some(value) = info.metadata.mount_count {
                        kv(ui, "Mount count", value.to_string());
                    }
                    if let Some(value) = &info.metadata.state {
                        kv(ui, "State", value.clone());
                    }
                });
            if let Some(plan) = &info.check {
                ui.add_space(4.0);
                ui.label(RichText::new("Read-only check plan").small().color(MUTED));
                ui.label(RichText::new(plan.command_preview.clone()).monospace());
                if !plan.available {
                    ui.label(
                        RichText::new(format!(
                            "Tool missing: install {}",
                            plan.install_hint.as_deref().unwrap_or("the fsck tool")
                        ))
                        .color(ORANGE),
                    );
                }
            }
            if !info.notes.is_empty() {
                ui.add_space(4.0);
                for note in &info.notes {
                    ui.label(RichText::new(format!("• {note}")).small().color(MUTED));
                }
            }
        });
    }

    fn safety_card(&mut self, ui: &mut egui::Ui, target: &TargetInfo) {
        card(ui, "Safety", |ui| {
            ui.label("Raw scans and surveys open the source read-only; no source write is issued.");
            if target.is_block_device() && !util::is_root() {
                ui.label(
                    RichText::new(
                        "Raw block access needs root. Relaunch with sudo, or use an image file for \
                         an unprivileged demo.",
                    )
                    .color(YELLOW),
                );
            }
            if self.fs_info.as_ref().map(|info| info.mounted).unwrap_or(false) {
                ui.label(
                    RichText::new(
                        "A filesystem on this target is mounted. Unmount it before filesystem \
                         check or repair.",
                    )
                    .color(ORANGE),
                );
            }
            if target.removable {
                ui.label(
                    RichText::new(
                        "Removable media: avoid unplugging during a scan; USB bridges often hide \
                         SMART telemetry.",
                    )
                    .small()
                    .color(MUTED),
                );
            }
        });
    }

    fn health_tab(&mut self, ui: &mut egui::Ui) {
        let items = self.health_scan.items.clone();
        let running = self.health_scan.running;
        let scan_error = self.health_scan.error.clone();
        let mut refresh = false;
        let mut open_target: Option<TargetInfo> = None;

        ui.horizontal(|ui| {
            ui.heading("Drive health");
            if ui
                .add_enabled(!running, egui::Button::new("Re-scan health"))
                .clicked()
            {
                refresh = true;
            }
            if running {
                ui.spinner();
                ui.label("Reading SMART telemetry...");
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if !util::is_root() {
                    ui.label(
                        RichText::new("SMART needs root for real values")
                            .small()
                            .color(YELLOW),
                    );
                }
            });
        });
        ui.label(
            RichText::new(
                "Health comes from each drive's SMART firmware. HDDs, SSDs and removable \
                 media are included when the USB/SATA bridge passes SMART through. Usage age \
                 is power-on time; calendar age is not exposed by SMART.",
            )
            .small()
            .color(MUTED),
        );
        ui.add_space(6.0);

        if let Some(error) = &scan_error {
            ui.label(RichText::new(error).color(RED));
        }

        let count = |grade: HealthGrade| {
            items
                .iter()
                .filter(|item| item.health.grade == grade)
                .count()
        };
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(format!("{} drive(s):", items.len())).strong());
            for grade in [
                HealthGrade::Good,
                HealthGrade::Aging,
                HealthGrade::Warning,
                HealthGrade::Critical,
                HealthGrade::Unknown,
            ] {
                ui.label(
                    RichText::new(format!("{} {}", count(grade), grade.label()))
                        .strong()
                        .color(grade_color(grade)),
                );
            }
        });
        ui.add_space(8.0);

        egui::ScrollArea::vertical()
            .id_salt("triage_tab")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if items.is_empty() {
                    ui.label(if running {
                        "Scanning drives..."
                    } else {
                        "No physical drives detected."
                    });
                    return;
                }

                for item in &items {
                    let target = &item.target;
                    let color = grade_color(item.health.grade);
                    ui.group(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(target.display_name()).size(16.0).strong());
                            badge(ui, target.media_type(), ACCENT);
                            if target.removable {
                                badge(ui, "removable", YELLOW);
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(
                                    RichText::new(item.health.grade.label())
                                        .size(18.0)
                                        .strong()
                                        .color(color),
                                );
                            });
                        });
                        ui.label(
                            RichText::new(format!(
                                "{} • {}",
                                target.path.display(),
                                util::human_bytes(target.size_bytes)
                            ))
                            .small()
                            .color(MUTED),
                        );
                        ui.label(item.health.summary.clone());

                        if let Some(score) = item.health.score {
                            ui.add(
                                egui::ProgressBar::new(score as f32 / 100.0)
                                    .desired_width(ui.available_width().min(420.0))
                                    .fill(color)
                                    .text(format!("health score {score}/100")),
                            );
                        }
                        ui.add_space(4.0);

                        if item.smart.available {
                            egui::Grid::new(format!("health_disk_{}", target.name))
                                .num_columns(2)
                                .spacing([16.0, 4.0])
                                .show(ui, |ui| {
                                    let usage = item
                                        .smart
                                        .power_on_hours
                                        .map(|hours| {
                                            format!(
                                                "{hours} h • {:.2} years of power-on time",
                                                hours as f64 / 8760.0
                                            )
                                        })
                                        .unwrap_or_else(|| "unknown".to_string());
                                    kv(ui, "Usage age", usage);
                                    if let Some(cycles) = item.smart.power_cycles {
                                        kv(ui, "Power cycles", cycles.to_string());
                                    }
                                    if let Some(temp) = item.smart.temperature_c {
                                        kv(ui, "Temperature", format!("{temp:.0} C"));
                                    }
                                    if let Some(value) = item.smart.reallocated_sectors {
                                        kv(ui, "Reallocated sectors", value.to_string());
                                    }
                                    if let Some(value) = item.smart.pending_sectors {
                                        kv(ui, "Pending sectors", value.to_string());
                                    }
                                    if let Some(value) = item.smart.uncorrectable_sectors {
                                        kv(ui, "Uncorrectable sectors", value.to_string());
                                    }
                                    if let Some(value) = item.smart.crc_errors {
                                        kv(ui, "Interface CRC errors", value.to_string());
                                    }
                                    if let Some(value) = item.smart.nvme_percentage_used {
                                        kv(ui, "NVMe endurance used", format!("{value}%"));
                                    }
                                    if let Some(value) = item.smart.total_bytes_written {
                                        kv(ui, "Total written", util::human_bytes(value));
                                    }
                                });
                            for reason in item.health.reasons.iter().take(4) {
                                ui.label(
                                    RichText::new(format!("• {reason}"))
                                        .small()
                                        .color(if item.health.grade >= HealthGrade::Warning {
                                            ORANGE
                                        } else {
                                            MUTED
                                        }),
                                );
                            }
                        } else {
                            ui.label(
                                RichText::new(
                                    item.smart
                                        .error
                                        .clone()
                                        .unwrap_or_else(|| "SMART is unavailable".to_string()),
                                )
                                .color(ORANGE),
                            );
                            if !util::is_root()
                                && item
                                    .smart
                                    .error
                                    .as_deref()
                                    .map(|error| {
                                        error.to_ascii_lowercase().contains("permission")
                                    })
                                    .unwrap_or(false)
                            {
                                ui.label(
                                    RichText::new(
                                        "Run SectorScope with sudo to read SMART. Image files \
                                         never expose SMART.",
                                    )
                                    .small()
                                    .color(YELLOW),
                                );
                            }
                            ui.label(
                                RichText::new(
                                    "Surface scanning and recovery still work; only telemetry is \
                                     missing.",
                                )
                                .small()
                                .color(MUTED),
                            );
                        }

                        if item.flash.is_flash {
                            ui.add_space(4.0);
                            egui::Grid::new(format!("flash_info_{}", target.name))
                                .num_columns(2)
                                .spacing([16.0, 4.0])
                                .show(ui, |ui| {
                                    for (label, value) in flash_detail_rows(&item.flash) {
                                        kv(ui, &label, value);
                                    }
                                });
                            ui.label(
                                RichText::new(item.flash.health.calendar_age_note.clone())
                                    .small()
                                    .color(MUTED),
                            );
                            for note in item.flash.notes.iter().take(2) {
                                ui.label(RichText::new(note).small().color(MUTED));
                            }
                        }

                        if ui.small_button("Open details").clicked() {
                            open_target = Some(target.clone());
                        }
                    });
                    ui.add_space(6.0);
                }
            });

        if refresh {
            self.start_health_scan();
        }
        if let Some(target) = open_target {
            self.tab = Tab::Overview;
            self.select_target(target);
        }
    }

    fn triage_tab(&mut self, ui: &mut egui::Ui) {
        let Some(_target) = self.target.clone() else {
            self.welcome(ui);
            return;
        };
        let mut run = false;
        let scan_ready = self.scan.report.is_some();

        egui::ScrollArea::vertical()
            .id_salt("scan_tab")
            .auto_shrink([false, false])
            .show(ui, |ui| {
        card(ui, "Damage triage", |ui| {
            ui.label(
                "Separates physical media failure from cable/bridge problems and filesystem \
                 damage. Evidence is collected read-only: SMART, the last surface scan, and \
                 optionally a read-only filesystem check.",
            );
            ui.add_space(6.0);
            ui.add_enabled_ui(scan_ready, |ui| {
                ui.checkbox(
                    &mut self.triage.use_last_scan,
                    "Use the last surface scan report",
                );
            });
            if !scan_ready {
                ui.label(
                    RichText::new(
                        "No scan report yet. Run the Surface scan tab for a decisive verdict; \
                         without raw-read evidence the result stays conservative.",
                    )
                    .small()
                    .color(YELLOW),
                );
            }
            ui.checkbox(
                &mut self.triage.run_check,
                "Run a read-only filesystem check",
            );
            ui.label(
                RichText::new("Read-only checks never modify metadata; repair is separate and gated.")
                    .small()
                    .color(MUTED),
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        !self.triage.running,
                        egui::Button::new(
                            RichText::new("Run triage").strong().color(Color32::BLACK),
                        )
                        .fill(ACCENT),
                    )
                    .clicked()
                {
                    run = true;
                }
                if self.triage.running {
                    ui.spinner();
                    ui.label("Collecting evidence...");
                }
            });
            if let Some(error) = &self.triage.error {
                ui.label(RichText::new(error).color(RED));
            }
        });

        if let Some(run_result) = &self.triage.result {
            let result = &run_result.triage;
            let color = match result.verdict {
                triage::Verdict::Hardware => RED,
                triage::Verdict::Software => ORANGE,
                triage::Verdict::Transport => ACCENT,
                triage::Verdict::Inconclusive => MUTED,
            };
            card(ui, "Verdict", |ui| {
                ui.horizontal_wrapped(|ui| {
                    badge(ui, result.verdict.label(), color);
                    ui.label(
                        RichText::new(format!("confidence: {}", result.confidence.label()))
                            .small()
                            .color(MUTED),
                    );
                    if run_result.scan_used {
                        badge(ui, "raw scan", GREEN);
                    } else {
                        badge(ui, "no raw scan", YELLOW);
                    }
                    if run_result.check_used {
                        badge(ui, "filesystem check", GREEN);
                    } else {
                        badge(ui, "no filesystem check", YELLOW);
                    }
                });
                ui.add_space(4.0);
                ui.label(RichText::new(&result.summary).size(14.0));
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!("hardware {}", result.hardware_score))
                            .monospace()
                            .color(RED),
                    );
                    ui.separator();
                    ui.label(
                        RichText::new(format!("software {}", result.software_score))
                            .monospace()
                            .color(ORANGE),
                    );
                    ui.separator();
                    ui.label(
                        RichText::new(format!("transport {}", result.transport_score))
                            .monospace()
                            .color(ACCENT),
                    );
                });
                ui.add_space(6.0);
                if result.evidence.is_empty() {
                    ui.label(RichText::new("No evidence collected.").color(MUTED));
                } else {
                    egui::Grid::new("triage_evidence")
                        .num_columns(2)
                        .striped(true)
                        .spacing([12.0, 4.0])
                        .show(ui, |ui| {
                            for evidence in &result.evidence {
                                let (label, color) = match evidence.side {
                                    triage::Side::Hardware => ("hardware", RED),
                                    triage::Side::Software => ("software", ORANGE),
                                    triage::Side::Transport => ("transport", ACCENT),
                                    triage::Side::Context => ("context", MUTED),
                                };
                                ui.label(
                                    RichText::new(if evidence.points > 0 {
                                        format!("{label} +{}", evidence.points)
                                    } else {
                                        label.to_string()
                                    })
                                    .small()
                                    .monospace()
                                    .color(color),
                                );
                                ui.label(RichText::new(&evidence.detail).small());
                                ui.end_row();
                            }
                        });
                }
            });

            if !result.notes.is_empty() {
                card(ui, "Notes", |ui| {
                    for note in &result.notes {
                        ui.label(RichText::new(format!("• {note}")).small().color(MUTED));
                    }
                });
            }

            if let Some(trend) = &run_result.trend {
                card(ui, "Trend history", |ui| {
                    ui.label(format!(
                        "{} recorded sample(s), {} to {}",
                        trend.samples,
                        trend.first_at.as_deref().unwrap_or("?"),
                        trend.last_at.as_deref().unwrap_or("?")
                    ));
                    if trend.deltas.is_empty() {
                        ui.label(RichText::new("No counter changes.").small().color(MUTED));
                    } else {
                        for delta in &trend.deltas {
                            ui.label(
                                RichText::new(format!(
                                    "{}: {} → {} ({:+})",
                                    delta.metric, delta.first, delta.last, delta.delta
                                ))
                                .small(),
                            );
                        }
                    }
                    for warning in &trend.warnings {
                        let color = if warning.starts_with("critical") {
                            RED
                        } else {
                            YELLOW
                        };
                        ui.label(RichText::new(format!("• {warning}")).small().color(color));
                    }
                });
            }
        } else if !self.triage.running {
            card(ui, "How to read the result", |ui| {
                ui.label("• HARDWARE / MEDIA: raw reads failed or SMART has pending, uncorrectable or media errors. Image the drive before anything else.");
                ui.label("• SOFTWARE / FILESYSTEM: raw reads are clean but fsck found inconsistent metadata. A repair or directory rebuild can help.");
                ui.label("• TRANSPORT / CABLE: interface CRC errors without media errors. Retest on a direct connection.");
                ui.label("• INCONCLUSIVE: evidence is missing or split. Add a scan and a check.");
            });
        }

            });

        if run {
            self.start_triage();
        }
    }

    fn scan_tab(&mut self, ui: &mut egui::Ui) {
        let Some(target) = self.target.clone() else {
            self.welcome(ui);
            return;
        };
        let mut start = false;
        let mut stop = false;

        card(ui, "Read-only surface scan", |ui| {
            ui.label(
                "Sequential reads with O_DIRECT when supported. Unreadable sectors are isolated \
                 down to the logical sector; the grid shows the whole device, not just the current \
                 read window.",
            );
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label("Map tiles");
                ui.add(egui::Slider::new(&mut self.scan.tiles, 256..=16_384).logarithmic(true));
                ui.separator();
                ui.label("Slow threshold");
                ui.add(
                    egui::DragValue::new(&mut self.scan.slow_ms)
                        .range(50..=10_000)
                        .speed(25.0)
                        .suffix(" ms"),
                );
                ui.checkbox(&mut self.scan.direct, "Direct I/O");
                ui.checkbox(&mut self.scan.include_smart, "Read SMART after scan");
                ui.checkbox(&mut self.scan.stop_on_error, "Stop at first error");
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        !self.scan.running,
                        egui::Button::new(
                            RichText::new("Start read-only scan").strong().color(Color32::BLACK),
                        )
                        .fill(ACCENT),
                    )
                    .clicked()
                {
                    start = true;
                }
                if self.scan.running && ui.button("Stop").clicked() {
                    stop = true;
                }
                ui.label(
                    RichText::new(format!(
                        "{} • {} • {}",
                        target.path.display(),
                        util::human_bytes(target.size_bytes),
                        target.kind.label()
                    ))
                    .small()
                    .color(MUTED),
                );
            });
            if target.is_block_device() && !util::is_root() {
                ui.label(
                    RichText::new("Raw device scanning needs root; this will open an image file only.")
                        .color(YELLOW),
                );
            }
            if let Some(error) = &self.scan.error {
                ui.label(RichText::new(error).color(RED));
            }
        });

        if let Some(snapshot) = &self.scan.snapshot {
            card(ui, "Progress", |ui| {
                let fraction = (snapshot.percent / 100.0).clamp(0.0, 1.0);
                ui.add(
                    egui::ProgressBar::new(fraction)
                        .show_percentage()
                        .animate(self.scan.running)
                        .desired_width(ui.available_width())
                        .fill(ACCENT)
                        .text(format!("{:.2}%", snapshot.percent)),
                );
                ui.horizontal_wrapped(|ui| {
                    ui.label(format!(
                        "{} / {}",
                        util::human_bytes(snapshot.bytes_done),
                        util::human_bytes(snapshot.total_bytes)
                    ));
                    ui.separator();
                    ui.label(format!("{}", util::human_rate(snapshot.speed_bps)));
                    ui.separator();
                    ui.label(format!(
                        "ETA {}",
                        snapshot
                            .eta_seconds
                            .map(util::format_duration)
                            .unwrap_or_else(|| "--:--".to_string())
                    ));
                    ui.separator();
                    ui.label(format!("{} error event(s)", snapshot.error_events));
                    ui.separator();
                    ui.label(format!("{} slow region(s)", snapshot.slow_ranges));
                });
                ui.add_space(8.0);
                egui::ScrollArea::vertical()
                    .id_salt("scan_block_map")
                    .max_height(360.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        grid::draw(
                            ui,
                            &snapshot.tiles,
                            snapshot.current_tile,
                            snapshot.tile_size,
                            self.scan.running,
                        );
                    });
                grid::legend(ui, &snapshot.tiles);
                ui.label(
                    RichText::new("Scroll inside the map to reach the end of the disk.")
                        .small()
                        .color(MUTED),
                );
                ui.label(
                    RichText::new(format!(
                        "Each square = {} • current tile {} / {}",
                        util::human_bytes(snapshot.tile_size),
                        snapshot.current_tile + 1,
                        snapshot.tiles.len()
                    ))
                    .small()
                    .color(MUTED),
                );
                if !snapshot.direct_io {
                    ui.label(
                        RichText::new(
                            "Buffered I/O in use (O_DIRECT unsupported). The OS cache may hide \
                             marginal sectors.",
                        )
                        .small()
                        .color(YELLOW),
                    );
                }
            });
        } else {
            card(ui, "Progress", |ui| {
                ui.label("No scan running. Start a scan to populate the block map.");
                ui.label(
                    RichText::new(
                        "The bouncing/white square marks the region currently being read.",
                    )
                    .small()
                    .color(MUTED),
                );
            });
        }

        if let Some(report) = &self.scan.report {
            card(ui, "Scan report", |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(format!(
                        "Read {} in {:.1}s ({}/s)",
                        util::human_bytes(report.bytes_read),
                        report.duration_ms as f64 / 1000.0,
                        util::human_rate(report.throughput_bps)
                    ));
                    ui.separator();
                    ui.label(format!(
                        "{} unreadable range(s), {}",
                        report.bad_ranges.len(),
                        util::human_bytes(report.bad_bytes)
                    ));
                    ui.separator();
                    ui.label(format!("{} slow range(s)", report.slow_ranges.len()));
                });
                if let Some(path) = &self.scan.report_path {
                    ui.label(RichText::new(format!("Report: {}", path.display())).small().color(MUTED));
                }
                if let Some(health) = &report.health {
                    ui.label(format!(
                        "Health: {} — {}",
                        health.grade.label(),
                        health.summary
                    ));
                }
                if !report.bad_ranges.is_empty() {
                    ui.add_space(4.0);
                    ui.label(RichText::new("Unreadable regions").strong());
                    egui::ScrollArea::vertical()
                        .id_salt("scan_bad_ranges")
                        .max_height(120.0)
                        .show(ui, |ui| {
                            for range in report.bad_ranges.iter().take(200) {
                                ui.label(
                                    RichText::new(format!(
                                        "{}  +{}",
                                        util::human_bytes(range.offset),
                                        util::human_bytes(range.length)
                                    ))
                                    .monospace(),
                                );
                            }
                        });
                }
                for note in &report.notes {
                    ui.label(RichText::new(format!("• {note}")).small().color(MUTED));
                }
            });
        }

        if start {
            self.start_scan();
        }
        if stop {
            self.scan.cancel.store(true, Ordering::SeqCst);
            self.log("Stop requested; finishing the current I/O chunk.");
        }
    }

    fn hex_tab(&mut self, ui: &mut egui::Ui) {
        let Some(target) = self.target.clone() else {
            self.welcome(ui);
            return;
        };
        let mut start = false;
        let mut new_offset: Option<u64> = None;
        let mut width_changed = false;
        let mut run_find = false;
        let mut jump_to: Option<u64> = None;

        // Open the first window automatically the first time this target is
        // shown in the tab; every later read is explicit or page navigation.
        if self.hex.dump.is_none()
            && !self.hex.loading
            && self.hex.rx.is_none()
            && !self.hex.auto_loaded
        {
            start = true;
        }

        card(ui, "Read-only hex / ASCII reader", |ui| {
            ui.label(
                "Shows raw bytes at any offset. Reads are buffered and read-only, so this works \
                 on image files and raw devices and never changes the source.",
            );
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label("Offset");
                ui.add(
                    egui::TextEdit::singleline(&mut self.hex.offset_text)
                        .desired_width(120.0)
                        .hint_text("0 or 0x200"),
                );
                ui.label("Length");
                ui.add(
                    egui::TextEdit::singleline(&mut self.hex.length_text)
                        .desired_width(90.0)
                        .hint_text("512"),
                );
                ui.separator();
                ui.label("Bytes / line");
                egui::ComboBox::from_id_salt("hex_width")
                    .selected_text(self.hex.width.to_string())
                    .width(64.0)
                    .show_ui(ui, |ui| {
                        for width in [8usize, 16, 24, 32, 48, 64] {
                            let response =
                                ui.selectable_value(&mut self.hex.width, width, width.to_string());
                            if response.changed() {
                                width_changed = true;
                            }
                        }
                    });
                ui.checkbox(&mut self.hex.show_ascii, "ASCII gutter");
            });

            let current_offset = util::parse_size(&self.hex.offset_text).unwrap_or(0);
            let step = self
                .hex
                .dump
                .as_ref()
                .map(|dump| dump.requested.max(1))
                .or_else(|| util::parse_size(&self.hex.length_text).ok())
                .unwrap_or(hex::DEFAULT_WINDOW)
                .max(1);
            let max_offset = target.size_bytes.saturating_sub(1);
            let next_offset = if target.size_bytes > 0 {
                current_offset.saturating_add(step).min(max_offset)
            } else {
                current_offset.saturating_add(step)
            };
            let end_offset = if target.size_bytes > 0 {
                target.size_bytes.saturating_sub(step)
            } else {
                current_offset
            };

            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(!self.hex.loading, egui::Button::new("⏮ Start"))
                    .clicked()
                {
                    new_offset = Some(0);
                }
                if ui
                    .add_enabled(!self.hex.loading, egui::Button::new("◀ Prev"))
                    .clicked()
                {
                    new_offset = Some(current_offset.saturating_sub(step));
                }
                if ui
                    .add_enabled(
                        !self.hex.loading,
                        egui::Button::new(
                            RichText::new("Read window").strong().color(Color32::BLACK),
                        )
                        .fill(ACCENT),
                    )
                    .clicked()
                {
                    start = true;
                }
                if ui
                    .add_enabled(!self.hex.loading, egui::Button::new("Next ▶"))
                    .clicked()
                {
                    new_offset = Some(next_offset);
                }
                if ui
                    .add_enabled(!self.hex.loading, egui::Button::new("End ⏭"))
                    .clicked()
                {
                    new_offset = Some(end_offset);
                }
                if self.hex.loading {
                    ui.spinner();
                }
            });

            ui.add_space(6.0);
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                ui.label("Find ASCII");
                ui.add(
                    egui::TextEdit::singleline(&mut self.hex.find_text)
                        .desired_width(170.0)
                        .hint_text("text, or empty for strings"),
                );
                ui.label("Search bytes");
                ui.add(
                    egui::TextEdit::singleline(&mut self.hex.find_bytes_text)
                        .desired_width(90.0)
                        .hint_text("16MiB"),
                );
                ui.label("Min run");
                ui.add(
                    egui::DragValue::new(&mut self.hex.find_min_run)
                        .range(2..=64)
                        .speed(1.0),
                );
                ui.checkbox(&mut self.hex.find_ignore_case, "ignore case");
                let label = if self.hex.find_text.is_empty() {
                    "Find strings"
                } else {
                    "Find"
                };
                if ui
                    .add_enabled(
                        !self.hex.find_loading,
                        egui::Button::new(RichText::new(label).strong().color(Color32::BLACK))
                            .fill(ACCENT),
                    )
                    .clicked()
                {
                    run_find = true;
                }
                if self.hex.find_loading && ui.button("Stop search").clicked() {
                    self.hex.find_cancel.store(true, Ordering::SeqCst);
                    self.log("Stop requested for ASCII search.");
                }
                if self.hex.find_loading {
                    ui.spinner();
                }
            });
            if let Some(progress) = &self.hex.find_progress {
                if self.hex.find_loading {
                    let fraction = if progress.total_bytes > 0 {
                        progress.bytes_done as f32 / progress.total_bytes as f32
                    } else {
                        0.0
                    };
                    ui.add(
                        egui::ProgressBar::new(fraction)
                            .show_percentage()
                            .desired_width(ui.available_width())
                            .fill(ACCENT)
                            .text(format!("{} match(es)", progress.hits)),
                    );
                }
            }

            ui.add_space(4.0);
            ui.label(
                RichText::new(format!(
                    "{} • {} • offset 0x{:x} • window {}",
                    target.path.display(),
                    util::human_bytes(target.size_bytes),
                    current_offset,
                    util::human_bytes_iec(step)
                ))
                .small()
                .color(MUTED),
            );
            if target.is_block_device() && !util::is_root() {
                ui.label(
                    RichText::new(
                        "Raw block-device reads need root. Image files work unprivileged.",
                    )
                    .small()
                    .color(YELLOW),
                );
            }
        });

        if let Some(offset) = new_offset {
            self.hex.offset_text = offset.to_string();
            start = true;
        }
        if width_changed && self.hex.dump.is_some() {
            start = true;
        }
        if start {
            self.start_hex_read();
        }

        if let Some(error) = &self.hex.error {
            ui.label(RichText::new(error).color(RED));
        }

        if let Some(dump) = &self.hex.dump {
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("offset 0x{:x}", dump.offset));
                ui.separator();
                ui.label(format!(
                    "{} byte(s) of {} requested",
                    dump.bytes_read, dump.requested
                ));
                ui.separator();
                ui.label(format!("{} byte(s) / line", dump.width));
                if dump.truncated {
                    badge(ui, "short window", YELLOW);
                }
            });
            for note in &dump.notes {
                ui.label(RichText::new(format!("• {note}")).small().color(MUTED));
            }
            if let Some(error) = &dump.error {
                ui.label(
                    RichText::new(format!(
                        "Read error after {} byte(s): {error}",
                        dump.bytes_read
                    ))
                    .color(ORANGE),
                );
            }
            draw_hex_view(ui, dump, self.hex.show_ascii);
        } else if !self.hex.loading {
            card(ui, "Window", |ui| {
                ui.label("No window loaded. Press Read window to dump the selected offset.");
            });
        }

        if let Some(error) = &self.hex.find_error {
            ui.label(RichText::new(error).color(RED));
        }
        if let Some(report) = &self.hex.find_report {
            let hits = report.hits.clone();
            let summary = format!(
                "{} match(es) in {} of {} searched{}",
                hits.len(),
                util::human_bytes(report.bytes_scanned),
                util::human_bytes(report.span),
                if report.needle.is_empty() {
                    " • printable runs"
                } else {
                    " • literal"
                }
            );
            let mode = if report.needle.is_empty() {
                format!("printable runs of at least {}", self.hex.find_min_run.max(1))
            } else {
                format!("{:?}", report.needle)
            };
            let incomplete = report.stopped_by_limit || (!report.complete && !report.cancelled);
            let cancelled = report.cancelled;
            card(ui, "ASCII matches", |ui| {
                ui.label(summary);
                ui.label(RichText::new(format!("Query: {mode}")).small().color(MUTED));
                if cancelled {
                    ui.label(RichText::new("Search was cancelled.").color(YELLOW));
                }
                if incomplete {
                    ui.label(
                        RichText::new(
                            "Search stopped before the end of the requested span. Increase \
                             Search bytes to go further.",
                        )
                        .small()
                        .color(YELLOW),
                    );
                }
                if hits.is_empty() {
                    ui.label("No matches. Empty text searches for printable runs.");
                } else {
                    egui::ScrollArea::vertical()
                        .id_salt("hex_find_results")
                        .max_height(220.0)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            egui::Grid::new("hex_find_grid")
                                .num_columns(3)
                                .striped(true)
                                .spacing([14.0, 3.0])
                                .show(ui, |ui| {
                                    for header in ["OFFSET", "SIZE", "TEXT"] {
                                        ui.label(
                                            RichText::new(header).small().strong().color(MUTED),
                                        );
                                    }
                                    ui.end_row();
                                    for hit in &hits {
                                        if ui
                                            .button(format!("0x{:x}", hit.offset))
                                            .on_hover_text("Jump to this offset")
                                            .clicked()
                                        {
                                            jump_to = Some(hit.offset);
                                        }
                                        ui.label(util::human_bytes(hit.length));
                                        let text: String = hit
                                            .text
                                            .chars()
                                            .map(|ch| {
                                                if ch.is_ascii_graphic() || ch == ' ' {
                                                    ch
                                                } else {
                                                    '.'
                                                }
                                            })
                                            .take(80)
                                            .collect();
                                        ui.label(RichText::new(text).monospace());
                                        ui.end_row();
                                    }
                                });
                        });
                }
            });
        }

        if run_find {
            self.start_hex_find();
        }
        if let Some(offset) = jump_to {
            self.hex.offset_text = offset.to_string();
            if !self.hex.loading {
                self.start_hex_read();
            }
        }
    }

    fn forensics_tab(&mut self, ui: &mut egui::Ui) {
        let Some(target) = self.target.clone() else {
            self.welcome(ui);
            return;
        };
        let mut inspect = false;
        let mut map_impact = false;
        let mut collect_evidence = false;

        egui::ScrollArea::vertical()
            .id_salt("forensics_tab")
            .auto_shrink([false, false])
            .show(ui, |ui| {
        card(ui, "Partition-table forensics", |ui| {
            ui.label(
                "Describes the MBR, extended-partition chain and GPT headers exactly as found, \
                 including the backup header and CRC validity. Gaps and overlaps are reported, \
                 but the table is never edited.",
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        !self.forensics.partitions_running,
                        egui::Button::new(
                            RichText::new("Inspect partition table")
                                .strong()
                                .color(Color32::BLACK),
                        )
                        .fill(ACCENT),
                    )
                    .clicked()
                {
                    inspect = true;
                }
                if self.forensics.partitions_running {
                    ui.spinner();
                    ui.label(RichText::new("reading…").small().color(MUTED));
                }
            });
            if let Some(error) = &self.forensics.partition_error {
                ui.label(RichText::new(error).color(RED));
            }
        });

        if let Some(report) = &self.forensics.partition_report {
            card(ui, "Declared layout", |ui| {
                ui.horizontal_wrapped(|ui| {
                    badge(ui, report.scheme.label(), ACCENT);
                    if let Some(mbr) = &report.mbr {
                        ui.label(format!(
                            "MBR signature {}",
                            if mbr.signature_ok { "ok" } else { "missing" }
                        ));
                        if mbr.protective {
                            badge(ui, "protective", GREEN);
                        }
                        if mbr.logical_partitions > 0 {
                            ui.label(format!("{} logical", mbr.logical_partitions));
                        }
                    }
                    if let Some(gpt) = &report.gpt {
                        badge(
                            ui,
                            if gpt.primary_valid {
                                "primary GPT ok"
                            } else {
                                "primary GPT invalid"
                            },
                            if gpt.primary_valid { GREEN } else { RED },
                        );
                        badge(
                            ui,
                            if gpt.backup_valid {
                                "backup GPT ok"
                            } else {
                                "backup GPT invalid"
                            },
                            if gpt.backup_valid { GREEN } else { RED },
                        );
                        ui.label(format!(
                            "header CRC {}, entries CRC {}",
                            if gpt.header_crc_ok { "ok" } else { "mismatch" },
                            if gpt.entries_crc_ok { "ok" } else { "mismatch" }
                        ));
                    }
                });
                if let Some(gpt) = &report.gpt {
                    ui.label(
                        RichText::new(format!(
                            "Disk GUID {} • usable LBA {}..={} • {} entries of {} B",
                            gpt.disk_guid,
                            gpt.first_usable_lba,
                            gpt.last_usable_lba,
                            gpt.entries_count,
                            gpt.entry_size
                        ))
                        .small()
                        .color(MUTED),
                    );
                }
                ui.add_space(6.0);
                if report.entries.is_empty() {
                    ui.label("No partitions are declared.");
                } else {
                    egui::Grid::new("partition_entries")
                        .num_columns(7)
                        .striped(true)
                        .show(ui, |ui| {
                            ui.label(RichText::new("SLOT").small().strong());
                            ui.label(RichText::new("TYPE").small().strong());
                            ui.label(RichText::new("START").small().strong());
                            ui.label(RichText::new("SECTORS").small().strong());
                            ui.label(RichText::new("SIZE").small().strong());
                            ui.label(RichText::new("NAME").small().strong());
                            ui.label(RichText::new("FLAGS").small().strong());
                            ui.end_row();
                            for entry in &report.entries {
                                ui.label(&entry.slot);
                                ui.label(&entry.type_label);
                                ui.label(entry.start_lba.to_string());
                                ui.label(entry.sectors.to_string());
                                ui.label(util::human_bytes(entry.length));
                                ui.label(entry.name.clone().unwrap_or_default());
                                ui.label(
                                    RichText::new(entry.flags.join(",")).small().color(MUTED),
                                );
                                ui.end_row();
                            }
                        });
                }
                if !report.gaps.is_empty() {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(format!(
                            "Gaps (>= 1 MiB, first {}):",
                            report.gaps.len()
                        ))
                        .small()
                        .color(MUTED),
                    );
                    for gap in report.gaps.iter().take(8) {
                        ui.label(
                            RichText::new(format!(
                                "0x{:012x}  {}",
                                gap.offset,
                                util::human_bytes(gap.length)
                            ))
                            .small()
                            .color(MUTED),
                        );
                    }
                }
            });
        }

        card(ui, "Bad-sector to file impact", |ui| {
            ui.label(
                "Joins the bad (and optionally slow) ranges from the last surface scan or an image \
                 map with the cluster runs in a salvage plan, so each damaged file is named.",
            );
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(&mut self.forensics.include_slow, "Include slow ranges");
                ui.checkbox(&mut self.forensics.include_intact, "Include intact files");
                if ui
                    .add_enabled(
                        !self.forensics.impact_running,
                        egui::Button::new("Map damage to files"),
                    )
                    .clicked()
                {
                    map_impact = true;
                }
                if self.forensics.impact_running {
                    ui.spinner();
                    if ui.button("Stop").clicked() {
                        self.forensics.impact_cancel.store(true, Ordering::SeqCst);
                    }
                }
            });
            ui.label(
                RichText::new(format!(
                    "Evidence: {}",
                    if self
                        .scan
                        .report
                        .as_ref()
                        .map(|scan| scan.target.path == target.path)
                        .unwrap_or(false)
                    {
                        match self.scan.report_path.as_ref() {
                            Some(path) => format!("last scan (saved to {})", path.display()),
                            None => "last scan (in memory)".to_string(),
                        }
                    } else {
                        let map_path =
                            PathBuf::from(format!("{}.map.json", target.path.display()));
                        if map_path.is_file() {
                            format!("image map {}", map_path.display())
                        } else {
                            "none yet — run a surface scan, or image the source so a map file \
                             exists next to it"
                                .to_string()
                        }
                    }
                ))
                .small()
                .color(MUTED),
            );
            if let Some(error) = &self.forensics.impact_error {
                ui.label(RichText::new(error).color(RED));
            }
        });

        if let Some(report) = &self.forensics.impact_report {
            card(ui, "Files touched by damaged media", |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!("{} bad", util::human_bytes(report.bad_bytes)))
                            .color(RED)
                            .strong(),
                    );
                    ui.label(format!("in {} file(s)", report.bad_files));
                    ui.label(format!(
                        "• {} unassigned",
                        util::human_bytes(report.unassigned_bad_bytes)
                    ));
                    if report.options.include_slow {
                        ui.label(
                            RichText::new(format!(
                                "• {} slow in {} file(s)",
                                util::human_bytes(report.slow_bytes),
                                report.slow_files
                            ))
                            .color(YELLOW),
                        );
                    }
                    ui.label(
                        RichText::new(format!("• filesystem {}", report.filesystem))
                            .small()
                            .color(MUTED),
                    );
                });
                ui.add_space(6.0);
                if report.files.is_empty() {
                    ui.label("No file owns a bad range.");
                } else {
                    egui::ScrollArea::vertical()
                        .id_salt("impact_files")
                        .max_height(280.0)
                        .show(ui, |ui| {
                            egui::Grid::new("impact_files")
                                .num_columns(5)
                                .striped(true)
                                .show(ui, |ui| {
                                    ui.label(RichText::new("STATE").small().strong());
                                    ui.label(RichText::new("BAD").small().strong());
                                    ui.label(RichText::new("SLOW").small().strong());
                                    ui.label(RichText::new("SIZE").small().strong());
                                    ui.label(RichText::new("PATH").small().strong());
                                    ui.end_row();
                                    for file in &report.files {
                                        ui.label(
                                            RichText::new(file.state.label())
                                                .color(impact_color(file.state))
                                                .strong(),
                                        );
                                        ui.label(util::human_bytes(file.bad_bytes));
                                        ui.label(util::human_bytes(file.slow_bytes));
                                        ui.label(util::human_bytes(file.declared_size));
                                        ui.label(&file.path);
                                        ui.end_row();
                                    }
                                });
                        });
                }
                for note in &report.notes {
                    ui.label(RichText::new(note).small().color(MUTED));
                }
            });
        }

        card(ui, "Evidence bundle", |ui| {
            ui.label(
                "Copies the reports produced so far into one folder with a checksummed index and \
                 a README. In-memory results are written first; sources are only read.",
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label("Destination");
                ui.add(
                    egui::TextEdit::singleline(&mut self.forensics.evidence_destination)
                        .desired_width(ui.available_width() - 8.0),
                );
            });
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        !self.forensics.evidence_running,
                        egui::Button::new("Collect evidence bundle"),
                    )
                    .clicked()
                {
                    collect_evidence = true;
                }
                if self.forensics.evidence_running {
                    ui.spinner();
                    ui.label(RichText::new("copying…").small().color(MUTED));
                }
            });
            if let Some(error) = &self.forensics.evidence_error {
                ui.label(RichText::new(error).color(RED));
            }
        });

        if let Some(bundle) = &self.forensics.evidence_bundle {
            card(ui, "Bundle collected", |ui| {
                ui.label(format!(
                    "{} artifact(s), {} total.",
                    bundle.entries.len(),
                    util::human_bytes(bundle.total_bytes)
                ));
                ui.label(
                    RichText::new(format!("Index: {}", bundle.index_path().display()))
                        .small()
                        .color(MUTED),
                );
                ui.label(
                    RichText::new(format!("README: {}", bundle.readme_path().display()))
                        .small()
                        .color(MUTED),
                );
                if !bundle.entries.is_empty() {
                    egui::Grid::new("evidence_entries")
                        .num_columns(4)
                        .striped(true)
                        .show(ui, |ui| {
                            ui.label(RichText::new("FILE").small().strong());
                            ui.label(RichText::new("KIND").small().strong());
                            ui.label(RichText::new("SIZE").small().strong());
                            ui.label(RichText::new("CRC32").small().strong());
                            ui.end_row();
                            for entry in &bundle.entries {
                                ui.label(&entry.name);
                                ui.label(entry.kind.label());
                                ui.label(util::human_bytes(entry.bytes));
                                ui.label(RichText::new(format!("{:08x}", entry.crc32)).monospace());
                                ui.end_row();
                            }
                        });
                }
                for warning in &bundle.warnings {
                    ui.label(RichText::new(format!("warning: {warning}")).color(YELLOW));
                }
            });
        }
            });

        if inspect {
            self.start_partition_inspect();
        }
        if map_impact {
            self.start_impact();
        }
        if collect_evidence {
            self.start_evidence();
        }
    }

    fn salvage_tab(&mut self, ui: &mut egui::Ui) {
        let Some(target) = self.target.clone() else {
            self.welcome(ui);
            return;
        };
        let mut build = false;
        let mut export = false;
        let mut verify = false;
        let mut prepare_relink = false;
        let mut apply_relink = false;
        let mut undo_relink = false;

        egui::ScrollArea::vertical()
            .id_salt("salvage_tab")
            .auto_shrink([false, false])
            .show(ui, |ui| {
        card(ui, "Filesystem salvage (export-first)", |ui| {
            ui.label(
                "Reads a FAT12/16/32, exFAT, ext2/3/4 or NTFS filesystem, maps recoverable files, states how \
                 much space the export needs, then writes a verified copy into a separate \
                 destination. The source is never modified.",
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label("Destination");
                ui.add(
                    egui::TextEdit::singleline(&mut self.salvage.destination)
                        .desired_width(ui.available_width() - 8.0),
                );
            });
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(&mut self.salvage.include_deleted, "Include deleted entries");
                ui.checkbox(&mut self.salvage.lost_chains, "Export orphaned chains");
                ui.checkbox(
                    &mut self.salvage.orphan_inodes,
                    "Preview unlinked inodes / MFT records",
                );
                ui.checkbox(
                    &mut self.salvage.include_overwritten,
                    "Include overwritten (empty placeholder)",
                );
                ui.checkbox(&mut self.salvage.verify, "Verify written files");
                ui.checkbox(&mut self.salvage.resume, "Resume from manifest");
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        !self.salvage.running,
                        egui::Button::new(
                            RichText::new("Build plan").strong().color(Color32::BLACK),
                        )
                        .fill(ACCENT),
                    )
                    .clicked()
                {
                    build = true;
                }
                let can_export = !self.salvage.running
                    && self.salvage.plan.is_some()
                    && self
                        .salvage
                        .plan
                        .as_ref()
                        .map(|plan| plan.space.sufficient)
                        .unwrap_or(false);
                if ui
                    .add_enabled(can_export, egui::Button::new("Export now"))
                    .clicked()
                {
                    export = true;
                }
                if self.salvage.running && ui.button("Stop").clicked() {
                    self.salvage.cancel.store(true, Ordering::SeqCst);
                    self.log("Stop requested for salvage operation.");
                }
            });
            if let Some(error) = &self.salvage.error {
                ui.label(RichText::new(error).color(RED));
            }
        });

        if let Some(snapshot) = &self.salvage.snapshot {
            if self.salvage.running {
                card(ui, "Progress", |ui| {
                    ui.add(
                        egui::ProgressBar::new(snapshot.sample.fraction.clamp(0.0, 1.0))
                            .show_percentage()
                            .animate(true)
                            .desired_width(ui.available_width())
                            .fill(ACCENT)
                            .text(format!("{} • {} entries", snapshot.phase, snapshot.entries_found)),
                    );
                    if let Some(path) = &snapshot.current_path {
                        ui.label(
                            RichText::new(path.chars().take(96).collect::<String>())
                                .small()
                                .color(MUTED),
                        );
                    }
                });
            }
        }

        if let Some(plan) = &self.salvage.plan {
            card(ui, "Space preflight", |ui| {
                let space = &plan.space;
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(format!("Needed {}", util::human_bytes(space.required))).strong());
                    match space.available {
                        Some(available) => ui.label(format!(
                            "• available {}",
                            util::human_bytes(available)
                        )),
                        None => ui.label("• available unknown"),
                    };
                    if space.shortfall > 0 {
                        ui.label(
                            RichText::new(format!(
                                "• short {}",
                                util::human_bytes(space.shortfall)
                            ))
                            .color(RED)
                            .strong(),
                        );
                    } else {
                        ui.label(RichText::new("• fits").color(GREEN).strong());
                    }
                });
                egui::Grid::new("salvage_space_grid")
                    .num_columns(2)
                    .striped(true)
                    .spacing([14.0, 4.0])
                    .show(ui, |ui| {
                        for line in &space.breakdown {
                            ui.label(&line.label);
                            ui.label(util::human_bytes(line.bytes));
                            ui.end_row();
                        }
                    });
                for blocker in &space.blockers {
                    ui.label(RichText::new(format!("blocker: {blocker}")).color(RED));
                }
            });

            card(ui, "Filesystem & entries", |ui| {
                egui::Grid::new("salvage_fs_grid")
                    .num_columns(2)
                    .striped(true)
                    .spacing([14.0, 4.0])
                    .show(ui, |ui| {
                        ui.label("Filesystem");
                        ui.label(plan.fat.kind.label());
                        ui.end_row();
                        ui.label("Volume label");
                        ui.label(plan.fat.volume_label.clone().unwrap_or_else(|| "—".to_string()));
                        ui.end_row();
                        ui.label("Clusters");
                        ui.label(format!(
                            "{} × {}",
                            plan.fat.cluster_count,
                            util::human_bytes(plan.fat.cluster_size.into())
                        ));
                        ui.end_row();
                        ui.label("Entries");
                        ui.label(format!(
                            "{} ({} live, {} deleted, {} lost)",
                            plan.totals.files,
                            plan.totals.live_files,
                            plan.totals.deleted_files,
                            plan.totals.lost_chains
                        ));
                        ui.end_row();
                        ui.label("State");
                        ui.label(format!(
                            "{} ready, {} partial, {} overwritten",
                            plan.totals.ready, plan.totals.partial, plan.totals.overwritten
                        ));
                        ui.end_row();
                        ui.label("Recoverable");
                        ui.label(util::human_bytes(plan.totals.recoverable_bytes));
                        ui.end_row();
                    });
                ui.add_space(6.0);
                egui::ScrollArea::vertical()
                    .id_salt("salvage_entries")
                    .max_height(220.0)
                    .show(ui, |ui| {
                        egui::Grid::new("salvage_entries_grid")
                            .num_columns(3)
                            .striped(true)
                            .spacing([14.0, 3.0])
                            .show(ui, |ui| {
                                for header in ["STATE", "SIZE", "PATH"] {
                                    ui.label(RichText::new(header).small().strong().color(MUTED));
                                }
                                ui.end_row();
                                for entry in plan.entries.iter().take(400) {
                                    let color = match entry.state {
                                        EntryState::Ready => GREEN,
                                        EntryState::Partial => YELLOW,
                                        EntryState::Overwritten => RED,
                                        EntryState::Empty => MUTED,
                                    };
                                    ui.label(
                                        RichText::new(format!("{} · {}", entry.state.label(), entry.kind.label()))
                                            .small()
                                            .color(color),
                                    );
                                    ui.label(util::human_bytes(entry.size));
                                    ui.label(entry.path.clone());
                                    ui.end_row();
                                }
                            });
                    });
                if plan.entries.len() > 400 {
                    ui.label(
                        RichText::new(format!("… {} more", plan.entries.len() - 400))
                            .small()
                            .color(MUTED),
                    );
                }
                for warning in plan.warnings.iter().take(6) {
                    ui.label(RichText::new(format!("warning: {warning}")).small().color(YELLOW));
                }
            });
        }

        if let Some(report) = &self.salvage.report {
            card(ui, "Export result", |ui| {
                ui.label(format!(
                    "{} written in {} file(s); {} verified, {} failure(s), {} skipped.",
                    util::human_bytes(report.bytes_written),
                    report.files.iter().filter(|file| !file.skipped).count(),
                    report.verified,
                    report.failures,
                    report.skipped
                ));
                ui.label(
                    RichText::new(format!("Tree: {}", report.tree_path.display()))
                        .small()
                        .color(MUTED),
                );
                ui.label(
                    RichText::new(format!("Manifest: {}", report.manifest_path.display()))
                        .small()
                        .color(MUTED),
                );
                if report.failures > 0 {
                    ui.label(
                        RichText::new("Some files failed. Inspect the manifest before trusting the export.")
                            .color(RED),
                    );
                }
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            !self.forensics.verify_running,
                            egui::Button::new("Re-verify export"),
                        )
                        .clicked()
                    {
                        verify = true;
                    }
                    if self.forensics.verify_running {
                        ui.spinner();
                    }
                });
                if let Some(error) = &self.forensics.verify_error {
                    ui.label(RichText::new(error).color(RED));
                }
            });
        }

        if let Some(report) = &self.forensics.verify_report {
            card(ui, "Verification result", |ui| {
                let color = if report.healthy() { GREEN } else { RED };
                ui.label(
                    RichText::new(format!(
                        "{} ok, {} mismatch, {} missing, {} failed, {} skipped",
                        report.ok,
                        report.mismatched,
                        report.missing,
                        report.failed,
                        report.skipped
                    ))
                    .color(color)
                    .strong(),
                );
                ui.label(format!(
                    "Checked {} file(s), {}.",
                    report.checked,
                    util::human_bytes(report.total_bytes)
                ));
                if report.files.iter().any(|file| file.status != fat::VerifyStatus::Ok) {
                    egui::ScrollArea::vertical()
                        .id_salt("verify_files_list")
                        .max_height(220.0)
                        .show(ui, |ui| {
                            egui::Grid::new("verify_files")
                                .num_columns(4)
                                .striped(true)
                                .show(ui, |ui| {
                                    ui.label(RichText::new("STATUS").small().strong());
                                    ui.label(RichText::new("SIZE").small().strong());
                                    ui.label(RichText::new("CRC32").small().strong());
                                    ui.label(RichText::new("PATH").small().strong());
                                    ui.end_row();
                                    for file in &report.files {
                                        let bad = file.status != fat::VerifyStatus::Ok;
                                        ui.label(
                                            RichText::new(file.status.label())
                                                .color(if bad { RED } else { GREEN })
                                                .strong(),
                                        );
                                        ui.label(util::human_bytes(file.expected_size));
                                        ui.label(
                                            RichText::new(format!("{:08x}", file.expected_crc32))
                                                .monospace(),
                                        );
                                        ui.label(&file.path);
                                        ui.end_row();
                                    }
                                });
                        });
                }
                for note in &report.notes {
                    ui.label(RichText::new(note).small().color(MUTED));
                }
            });
        }

        if let Some(export) = self.salvage.report.clone() {
            if export.failures == 0 && export.verified > 0 {
                card(ui, "Re-link in place (dangerous)", |ui| {
                    ui.label(
                        "Opt-in alternative to restoring onto another disk: put a deleted entry from the \
                         verified export back into its original filesystem. Only directory entries, \
                         allocation metadata and (for fragmented files) chain links are written; file \
                         data is never touched. Preview first, keep a separate backup, then type the \
                         exact confirmation. Undo restores the recorded sectors byte for byte.",
                    );
                    for blocker in &export.notes {
                        ui.label(RichText::new(blocker).small().color(MUTED));
                    }
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if ui
                            .add_enabled(
                                !self.salvage.running,
                                egui::Button::new("Preview re-link (read-only)"),
                            )
                            .clicked()
                        {
                            prepare_relink = true;
                        }
                        if let Some(prepared) = &self.salvage.relink_prepared {
                            ui.label(
                                RichText::new(format!(
                                    "{} file(s) · {} write(s) · {}",
                                    prepared.plan.entries.len(),
                                    prepared.plan.writes.len(),
                                    util::human_bytes(
                                        prepared.plan.writes.iter().map(|w| w.length).sum()
                                    )
                                ))
                                .small()
                                .color(MUTED),
                            );
                        }
                    });

                    if let Some(prepared) = self.salvage.relink_prepared.clone() {
                        ui.add_space(6.0);
                        egui::Grid::new("relink_entries")
                            .num_columns(4)
                            .striped(true)
                            .spacing([14.0, 3.0])
                            .show(ui, |ui| {
                                for header in ["STATE", "SIZE", "NEW NAME", "ORIGINAL"] {
                                    ui.label(RichText::new(header).small().strong().color(MUTED));
                                }
                                ui.end_row();
                                for entry in &prepared.plan.entries {
                                    let color = match entry.state {
                                        EntryState::Ready => GREEN,
                                        EntryState::Partial => YELLOW,
                                        _ => RED,
                                    };
                                    ui.label(RichText::new(entry.state.label()).small().color(color));
                                    ui.label(util::human_bytes(entry.size));
                                    ui.label(&entry.new_name);
                                    ui.label(
                                        RichText::new(&entry.original_path).small().color(MUTED),
                                    );
                                    ui.end_row();
                                }
                            });
                        ui.label(
                            RichText::new(format!(
                                "Journal: {}",
                                prepared.plan.journal_path.display()
                            ))
                            .small()
                            .color(MUTED),
                        );
                        for warning in &prepared.plan.warnings {
                            ui.label(
                                RichText::new(format!("warning: {warning}"))
                                    .small()
                                    .color(YELLOW),
                            );
                        }
                        for blocker in &prepared.plan.blockers {
                            ui.label(
                                RichText::new(format!("blocker: {blocker}"))
                                    .small()
                                    .color(RED),
                            );
                        }
                        ui.add_space(6.0);
                        ui.checkbox(
                            &mut self.salvage.relink_backup,
                            "I have a separate backup of this device",
                        );
                        let expected = format!("REPAIR {}", target.path.display());
                        ui.horizontal(|ui| {
                            ui.label("Type");
                            ui.label(RichText::new(&expected).monospace().small());
                            ui.add(
                                egui::TextEdit::singleline(&mut self.salvage.relink_confirm)
                                    .desired_width(220.0)
                                    .hint_text(&expected),
                            );
                        });
                        let ready = prepared.plan.blockers.is_empty()
                            && self.salvage.relink_backup
                            && self.salvage.relink_confirm.trim() == expected;
                        ui.horizontal(|ui| {
                            if ui
                                .add_enabled(
                                    ready,
                                    egui::Button::new(
                                        RichText::new("Re-link in place")
                                            .strong()
                                            .color(Color32::BLACK),
                                    )
                                    .fill(RED),
                                )
                                .clicked()
                            {
                                apply_relink = true;
                            }
                            if !prepared.plan.blockers.is_empty() {
                                ui.label(
                                    RichText::new("Resolve the blockers above first.")
                                        .small()
                                        .color(RED),
                                );
                            }
                        });
                    }

                    if let Some(report) = &self.salvage.relink_report {
                        ui.label(
                            RichText::new(format!(
                                "Applied: {} file(s) re-linked; {} byte(s) written and verified.",
                                report.files_relinked, report.bytes_written
                            ))
                            .color(GREEN)
                            .strong(),
                        );
                    }
                    ui.horizontal(|ui| {
                        let journal_ready = self
                            .salvage
                            .relink_journal
                            .as_ref()
                            .map(|path| path.exists())
                            .unwrap_or(false);
                        if ui
                            .add_enabled(journal_ready, egui::Button::new("Undo last re-link"))
                            .clicked()
                        {
                            undo_relink = true;
                        }
                        if journal_ready {
                            ui.label(
                                RichText::new(
                                    "Undo requires the same unmounted target and restores every \
                                     journaled sector.",
                                )
                                .small()
                                .color(MUTED),
                            );
                        }
                    });
                    if let Some(error) = &self.salvage.relink_error {
                        ui.label(RichText::new(error).color(RED));
                    }
                });
            }
        }

            });

        if verify {
            self.start_verify();
        }
        if prepare_relink {
            self.preview_relink();
        }
        if apply_relink {
            self.apply_relink();
        }
        if undo_relink {
            self.undo_relink();
        }
        if build {
            self.start_salvage_plan();
        }
        if export {
            self.start_salvage_export();
        }
    }

    fn recovery_tab(&mut self, ui: &mut egui::Ui) {
        let Some(_target) = self.target.clone() else {
            self.welcome(ui);
            return;
        };
        let mut start_survey = false;
        let mut start_extract = false;
        let mut load_contact = false;

        egui::ScrollArea::vertical()
            .id_salt("recovery_tab")
            .auto_shrink([false, false])
            .show(ui, |ui| {
        card(ui, "Recovery survey & extraction", |ui| {
            ui.label(
                "Survey scans raw media for file signatures and estimates the destination space \
                 needed. Extraction writes only to the destination, never to the source.",
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label("Destination");
                ui.add(
                    egui::TextEdit::singleline(&mut self.recovery.destination)
                        .desired_width(ui.available_width() - 8.0),
                );
            });
            ui.horizontal_wrapped(|ui| {
                ui.label("File types:");
                for kind in FileKind::ALL {
                    let mut enabled = self.recovery.kinds.contains(&kind);
                    if ui.checkbox(&mut enabled, kind.label()).changed() {
                        if enabled {
                            self.recovery.kinds.push(kind);
                        } else {
                            self.recovery.kinds.retain(|selected| *selected != kind);
                        }
                    }
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.label("Minimum file size");
                ui.add(
                    egui::DragValue::new(&mut self.recovery.min_size)
                        .range(0..=1_000_000_000)
                        .speed(512.0)
                        .suffix(" B"),
                );
                ui.checkbox(
                    &mut self.recovery.salvage,
                    "Include truncated/unclosed candidates (salvage)",
                );
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(
                        !self.recovery.running,
                        egui::Button::new(
                            RichText::new("Survey recoverable files").strong().color(Color32::BLACK),
                        )
                        .fill(ACCENT),
                    )
                    .clicked()
                {
                    start_survey = true;
                }
                let can_extract = !self.recovery.running
                    && self.recovery.survey.is_some()
                    && !self.recovery.kinds.is_empty();
                if ui
                    .add_enabled(
                        can_extract,
                        egui::Button::new("Extract selected files"),
                    )
                    .clicked()
                {
                    start_extract = true;
                }
                if self.recovery.running && ui.button("Stop").clicked() {
                    self.recovery.cancel.store(true, Ordering::SeqCst);
                    self.log("Stop requested for recovery operation.");
                }
            });
            if let Some(error) = &self.recovery.error {
                ui.label(RichText::new(error).color(RED));
            }
        });

        if let Some(snapshot) = &self.recovery.snapshot {
            card(ui, "Progress", |ui| {
                ui.add(
                    egui::ProgressBar::new((snapshot.percent / 100.0).clamp(0.0, 1.0))
                        .show_percentage()
                        .animate(self.recovery.running)
                        .desired_width(ui.available_width())
                        .fill(ACCENT)
                        .text(format!("{} • {:.2}%", snapshot.phase, snapshot.percent)),
                );
                ui.horizontal_wrapped(|ui| {
                    ui.label(format!("{} scanned", util::human_bytes(snapshot.bytes_done)));
                    ui.separator();
                    ui.label(format!("{} candidate(s)", snapshot.candidates_found));
                    ui.separator();
                    ui.label(format!("{} file(s) written", snapshot.files_written));
                    ui.separator();
                    ui.label(util::human_rate(snapshot.speed_bps));
                });
            });
        }

        if let Some(survey) = &self.recovery.survey {
            let report = &survey.report;
            card(ui, "Possible recovery by file type", |ui| {
                egui::Grid::new("recovery_grid")
                    .num_columns(6)
                    .striped(true)
                    .spacing([14.0, 4.0])
                    .show(ui, |ui| {
                        for header in ["TYPE", "FOUND", "COMPLETE", "UNCLOSED", "SIZE", "UNCLOSED SIZE"] {
                            ui.label(RichText::new(header).small().strong().color(MUTED));
                        }
                        ui.end_row();
                        for stat in &report.per_type {
                            ui.label(stat.kind.label());
                            ui.label(stat.candidates.to_string());
                            ui.label(stat.complete.to_string());
                            ui.label(stat.unclosed.to_string());
                            ui.label(util::human_bytes(stat.complete_bytes));
                            ui.label(util::human_bytes(stat.unclosed_bytes));
                            ui.end_row();
                        }
                    });
                ui.add_space(6.0);
                let selected_payload: u64 = report
                    .per_type
                    .iter()
                    .filter(|stat| self.recovery.kinds.contains(&stat.kind))
                    .map(|stat| {
                        stat.complete_bytes
                            + if self.recovery.salvage {
                                stat.unclosed_bytes
                            } else {
                                0
                            }
                    })
                    .sum();
                let required = carve::estimate_required(selected_payload);
                ui.label(format!(
                    "Selected payload: {} • Required destination space (+5% + 1 MiB): {}",
                    util::human_bytes(selected_payload),
                    util::human_bytes(required)
                ));
                let free = report.free_bytes;
                if let Some(free) = free {
                    if free < required {
                        ui.label(
                            RichText::new(format!(
                                "Insufficient space at destination: {} free, {} short.",
                                util::human_bytes(free),
                                util::human_bytes(required.saturating_sub(free))
                            ))
                            .color(RED)
                            .strong(),
                        );
                    } else {
                        ui.label(
                            RichText::new(format!("Destination free: {}", util::human_bytes(free)))
                                .color(GREEN),
                        );
                    }
                }
                if report.unclosed_candidates > 0 {
                    ui.label(
                        RichText::new(
                            "Unclosed candidates are excluded unless salvage mode is enabled. \
                             Fragmented files may be truncated.",
                        )
                        .small()
                        .color(YELLOW),
                    );
                }
                if let Some(path) = self.recovery.report.as_ref().map(|report| &report.manifest_path) {
                    ui.label(
                        RichText::new(format!("Last manifest: {}", path.display()))
                            .small()
                            .color(MUTED),
                    );
                }
            });
        }

        if let Some(recovery) = &self.recovery.report {
            card(ui, "Recovered files", |ui| {
                ui.label(format!(
                    "{} file(s), {} written, {} failure(s).",
                    recovery.files.len(),
                    util::human_bytes(recovery.bytes_written),
                    recovery.failures.len()
                ));
                egui::ScrollArea::vertical()
                    .id_salt("recovery_files")
                    .max_height(240.0)
                    .show(ui, |ui| {
                        for file in &recovery.files {
                            ui.label(
                                RichText::new(format!(
                                    "{}  ({}{})",
                                    file.path.display(),
                                    util::human_bytes(file.size),
                                    if file.complete { "" } else { ", truncated" }
                                ))
                                .small(),
                            );
                        }
                        for failure in &recovery.failures {
                            ui.label(
                                RichText::new(format!(
                                    "FAILED {} at {}: {}",
                                    failure.candidate.kind.slug(),
                                    util::human_bytes(failure.candidate.offset),
                                    failure.error
                                ))
                                .small()
                                .color(RED),
                            );
                        }
                    });
                ui.label(
                    RichText::new(format!("Manifest: {}", recovery.manifest_path.display()))
                        .small()
                        .color(MUTED),
                );
            });
        }

        if self.recovery.report.is_some() {
            card(ui, "Contact sheet", |ui| {
                ui.label(
                    "Decodes the recovered JPEG, PNG and GIF copies into thumbnails. The source \
                     is not read again.",
                );
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            !self.recovery.contact.loading,
                            egui::Button::new("Load thumbnails"),
                        )
                        .clicked()
                    {
                        load_contact = true;
                    }
                    if self.recovery.contact.loading {
                        ui.spinner();
                    }
                    if !self.recovery.contact.items.is_empty() {
                        ui.label(
                            RichText::new(format!(
                                "{} thumbnail(s)",
                                self.recovery.contact.items.len()
                            ))
                            .small()
                            .color(MUTED),
                        );
                    }
                });
                if let Some(error) = &self.recovery.contact.error {
                    ui.label(RichText::new(error).color(RED));
                }
                if !self.recovery.contact.items.is_empty() {
                    egui::ScrollArea::vertical()
                        .id_salt("contact_sheet")
                        .max_height(430.0)
                        .show(ui, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                for item in &self.recovery.contact.items {
                                    ui.vertical(|ui| {
                                        ui.add(egui::Image::new((
                                            item.texture.id(),
                                            item.display,
                                        )));
                                        ui.label(
                                            RichText::new(&item.name).small().color(MUTED),
                                        );
                                        ui.label(
                                            RichText::new(util::human_bytes(item.size))
                                                .small()
                                                .color(MUTED),
                                        );
                                        ui.label(
                                            RichText::new(item.path.display().to_string())
                                                .small()
                                                .color(MUTED),
                                        );
                                    });
                                }
                            });
                        });
                }
            });
        }

            });

        if load_contact {
            self.start_contact_sheet();
        }
        if start_survey {
            self.start_survey();
        } else if start_extract {
            self.start_extract();
        }
    }

    fn check_tab(&mut self, ui: &mut egui::Ui) {
        let Some(target) = self.target.clone() else {
            self.welcome(ui);
            return;
        };
        let Some(fs_info) = self.fs_info.clone() else {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Loading filesystem information...");
            });
            return;
        };
        let mut start_check = false;
        let mut repair = false;
        let expected = format!("REPAIR {}", target.path.display());

        egui::ScrollArea::vertical()
            .id_salt("check_tab")
            .auto_shrink([false, false])
            .show(ui, |ui| {
        card(ui, "Filesystem check / repair", |ui| {
            ui.label(
                "Read-only checks are safe and never write metadata. Repair changes the \
                 filesystem, requires the target to be unmounted, and requires root for raw \
                 devices. Make a clone/backup first.",
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.selectable_value(&mut self.check.use_repair, false, "Read-only check");
                ui.selectable_value(&mut self.check.use_repair, true, "Repair plan");
            });
            let view = check_view(
                &fs_info,
                self.check.use_repair,
                self.check.running,
                self.check.acknowledge_backup,
                &self.check.confirmation,
                &expected,
            );
            ui.label(format!(
                "Filesystem: {}   •   mounted: {}",
                fs_info.fstype.as_deref().unwrap_or("unknown"),
                yes_no(view.mounted)
            ));
            let plan = view.plan;
            match plan {
                Some(plan) => {
                    ui.add_space(4.0);
                    ui.label(RichText::new("Planned command").small().color(MUTED));
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(plan.command_preview.clone()).monospace());
                        if ui.small_button("Copy").clicked() {
                            ui.ctx().copy_text(plan.command_preview.clone());
                        }
                    });
                    if let Some(warning) = &plan.warning {
                        ui.label(RichText::new(warning.clone()).color(YELLOW));
                    }
                    for blocker in &view.blockers {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("☐").color(ORANGE));
                            ui.vertical(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "{} ({})",
                                        blocker.reason, blocker.context
                                    ))
                                    .color(ORANGE),
                                );
                                ui.label(RichText::new(blocker.fix.as_str()).small().color(MUTED));
                            });
                        });
                    }
                    ui.add_space(4.0);
                    if self.check.use_repair {
                        ui.label(
                            RichText::new(
                                "DESTRUCTIVE: repair can erase data if the filesystem is damaged \
                                 or the wrong device is selected.",
                            )
                            .strong()
                            .color(RED),
                        );
                        ui.checkbox(
                            &mut self.check.acknowledge_backup,
                            "I have a backup or acceptable copy of the data",
                        );
                        ui.horizontal(|ui| {
                            ui.label("Type to confirm:");
                            ui.add(
                                egui::TextEdit::singleline(&mut self.check.confirmation)
                                    .hint_text(expected.clone())
                                    .desired_width(340.0),
                            );
                        });
                        if ui
                            .add_enabled(view.can_repair, egui::Button::new("Run repair").fill(RED))
                            .clicked()
                        {
                            start_check = true;
                            repair = true;
                        }
                    } else if ui
                        .add_enabled(
                            view.can_run,
                            egui::Button::new("Run read-only check").fill(ACCENT),
                        )
                        .clicked()
                    {
                        start_check = true;
                    }
                }
                None => {
                    ui.label(
                        RichText::new(
                            "No safe automated check/repair plan exists for this filesystem. \
                             Raw scanning and carving still work.",
                        )
                        .color(ORANGE),
                    );
                }
            }

            if let Some(error) = &self.check.error {
                ui.label(RichText::new(error).color(RED));
            }
            if self.check.running {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Check tool is running; this can take several minutes...");
                });
            }
        });

        if let Some(outcome) = &self.check.outcome {
            card(ui, "Check result", |ui| {
                ui.label(
                    RichText::new(format!(
                        "{} • {} ms • exit {:?}",
                        if outcome.success { "SUCCESS" } else { "ATTENTION" },
                        outcome.duration_ms,
                        outcome.exit_code
                    ))
                    .strong()
                    .color(if outcome.success { GREEN } else { RED }),
                );
                ui.label(format!("Command: {}", outcome.command));
                ui.label(format!("Interpretation: {}", outcome.interpretation));
                if !outcome.stdout.trim().is_empty() {
                    ui.label(RichText::new("stdout").strong());
                    egui::ScrollArea::vertical()
                        .id_salt("check_stdout")
                        .max_height(220.0)
                        .show(ui, |ui| {
                            ui.label(RichText::new(outcome.stdout.clone()).monospace());
                        });
                }
                if !outcome.stderr.trim().is_empty() {
                    ui.label(RichText::new("stderr").strong());
                    egui::ScrollArea::vertical()
                        .id_salt("check_stderr")
                        .max_height(160.0)
                        .show(ui, |ui| {
                            ui.label(RichText::new(outcome.stderr.clone()).monospace());
                        });
                }
            });
        }

            });

        if start_check {
            self.start_check(repair);
        }
    }

    fn log_tab(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Activity log");
            if ui.button("Clear").clicked() {
                self.logs.clear();
            }
        });
        ui.separator();
        egui::ScrollArea::vertical()
            .id_salt("log_list")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for line in &self.logs {
                    ui.label(RichText::new(line).monospace().small());
                }
            });
    }
}

impl eframe::App for SectorScopeApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_background(ctx);
        self.top_bar(ctx);
        self.progress_strip(ctx);
        self.bottom_bar(ctx);
        self.left_panel(ctx);

        egui::CentralPanel::default().show(ctx, |ui| {
            if self.target.is_none() {
                self.welcome(ui);
                return;
            }
            match self.tab {
                Tab::Overview => self.overview(ui),
                Tab::Health => self.health_tab(ui),
                Tab::Triage => self.triage_tab(ui),
                Tab::Scan => self.scan_tab(ui),
                Tab::Hex => self.hex_tab(ui),
                Tab::Forensics => self.forensics_tab(ui),
                Tab::Salvage => self.salvage_tab(ui),
                Tab::Recover => self.recovery_tab(ui),
                Tab::Check => self.check_tab(ui),
                Tab::Log => self.log_tab(ui),
            }
        });
    }
}

fn configure_style(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = Color32::from_rgb(16, 19, 25);
    visuals.window_fill = Color32::from_rgb(22, 26, 34);
    visuals.extreme_bg_color = Color32::from_rgb(10, 12, 17);
    visuals.faint_bg_color = Color32::from_rgb(30, 35, 45);
    visuals.code_bg_color = Color32::from_rgb(12, 15, 20);
    visuals.selection.bg_fill = Color32::from_rgb(0, 122, 140);
    visuals.hyperlink_color = ACCENT;
    visuals.widgets.noninteractive.fg_stroke =
        Stroke::new(1.0_f32, Color32::from_rgb(190, 198, 210));
    ctx.set_visuals(visuals);
    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = Vec2::new(8.0, 6.0);
    style.spacing.button_padding = Vec2::new(10.0, 6.0);
    ctx.set_style(style);
}

fn card<R>(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let response = ui.group(|ui| {
        ui.heading(RichText::new(title).size(16.0).color(ACCENT));
        ui.add_space(4.0);
        add(ui)
    });
    ui.add_space(8.0);
    response.inner
}

fn kv(ui: &mut egui::Ui, label: &str, value: impl Into<String>) {
    ui.label(RichText::new(label).color(MUTED));
    ui.label(value.into());
    ui.end_row();
}

/// One reason a check/repair cannot start, with the action that clears it and
/// the detected filesystem/mount context.
struct CheckBlocker {
    reason: String,
    fix: String,
    context: String,
}

impl CheckBlocker {
    fn new(reason: impl Into<String>, fix: impl Into<String>, context: &str) -> Self {
        Self {
            reason: reason.into(),
            fix: fix.into(),
            context: context.to_string(),
        }
    }
}

/// Whether the check/repair buttons may run, separated from egui so mounted
/// and unmounted platform plans can be tested without a display.
struct CheckView<'a> {
    mounted: bool,
    plan: Option<&'a fs::CheckPlan>,
    can_run: bool,
    can_repair: bool,
    blockers: Vec<CheckBlocker>,
}

fn check_view<'a>(
    fs_info: &'a FsInfo,
    repair: bool,
    running: bool,
    acknowledge_backup: bool,
    confirmation: &str,
    expected: &str,
) -> CheckView<'a> {
    let plan = if repair {
        fs_info.repair.as_ref()
    } else {
        fs_info.check.as_ref()
    };
    let context = match (fs_info.fstype.as_deref(), fs_info.mountpoints.first()) {
        (Some(fstype), Some(mountpoint)) => format!("{fstype} at {mountpoint}"),
        (Some(fstype), None) => fstype.to_string(),
        (None, Some(mountpoint)) => mountpoint.clone(),
        (None, None) => "unknown filesystem".to_string(),
    };
    let mut blockers = Vec::new();
    match plan {
        None => blockers.push(CheckBlocker::new(
            "No automated check/repair plan exists.",
            "Use raw scan or carving instead.",
            &context,
        )),
        Some(plan) => {
            if !plan.available {
                blockers.push(CheckBlocker::new(
                    "The required check tool is not installed.",
                    format!(
                        "Install {}.",
                        plan.install_hint.as_deref().unwrap_or("the required tool")
                    ),
                    &context,
                ));
            }
            if fs_info.mounted {
                blockers.push(CheckBlocker::new(
                    "The filesystem is mounted.",
                    format!(
                        "Unmount {} and rescan.",
                        fs_info
                            .mountpoints
                            .first()
                            .map(String::as_str)
                            .unwrap_or("the volume")
                    ),
                    &context,
                ));
            }
            if running {
                blockers.push(CheckBlocker::new(
                    "A check is already running.",
                    "Wait for it to finish.",
                    &context,
                ));
            }
            if repair {
                if plan.read_only {
                    blockers.push(CheckBlocker::new(
                        "This filesystem only has a read-only plan.",
                        "Use raw recovery; there is no safe automated repair.",
                        &context,
                    ));
                }
                if !acknowledge_backup {
                    blockers.push(CheckBlocker::new(
                        "The backup acknowledgement is unticked.",
                        "Tick the backup checkbox below.",
                        &context,
                    ));
                }
                if confirmation.trim() != expected {
                    blockers.push(CheckBlocker::new(
                        "The confirmation does not match.",
                        format!("Type {expected} exactly."),
                        &context,
                    ));
                }
            }
        }
    }
    CheckView {
        mounted: fs_info.mounted,
        plan,
        can_run: !repair && blockers.is_empty(),
        can_repair: repair && blockers.is_empty(),
        blockers,
    }
}

/// The Health-tab flash rows, separated from egui so they can be tested with
/// synthetic SD/eMMC reports on a build host with no display.
fn flash_detail_rows(flash: &FlashHealth) -> Vec<(String, String)> {
    let mut rows = vec![
        ("Transport".to_string(), flash.transport.clone()),
        (
            "Capacity".to_string(),
            util::human_bytes(flash.capacity_bytes),
        ),
    ];
    if let Some(card) = &flash.sd {
        rows.push((
            "SD card".to_string(),
            format!("{} {}", card.oem_id, card.product),
        ));
        if let Some(date) = &card.manufacture_date {
            rows.push(("Manufactured".to_string(), date.clone()));
        }
        if let Some(age) = card.age_years {
            rows.push(("Card age".to_string(), format!("{age:.1} years")));
        }
        if let Some(status) = &card.status {
            if let Some(class) = &status.speed_class {
                rows.push(("Speed class".to_string(), class.clone()));
            }
            if let Some(grade) = &status.uhs_speed_grade {
                rows.push(("UHS grade".to_string(), grade.clone()));
            }
        }
        if let Some(capacity) = card.capacity_bytes {
            rows.push((
                "CSD capacity".to_string(),
                util::human_bytes(capacity),
            ));
        }
    }
    if let Some(mmc) = &flash.mmc {
        if let Some(name) = &mmc.name {
            rows.push(("eMMC".to_string(), name.clone()));
        }
        if let Some(date) = &mmc.manufacture_date {
            rows.push(("Manufactured".to_string(), date.clone()));
        }
        if let Some(percent) = mmc.life_used_percent {
            rows.push(("Life used".to_string(), format!("about {percent}%")));
        }
        if let Some(eol) = &mmc.pre_eol {
            rows.push(("Pre-EOL".to_string(), eol.clone()));
        }
    }
    if let Some(bridge) = &flash.usb {
        rows.push((
            "USB bridge".to_string(),
            format!(
                "{}:{} {}",
                bridge.vid,
                bridge.pid,
                bridge.product.as_deref().unwrap_or("unknown")
            ),
        ));
    }
    if let Some(used) = flash.smart.nvme_percentage_used {
        rows.push(("Endurance used".to_string(), format!("{used}%")));
    }
    if let Some(errors) = flash.smart.nvme_media_errors {
        rows.push(("Media errors".to_string(), errors.to_string()));
    }
    rows
}

fn badge(ui: &mut egui::Ui, text: &str, color: Color32) {
    ui.label(RichText::new(format!(" {text} ")).small().strong().color(color));
}

fn yes_no(value: bool) -> String {
    if value {
        "yes".to_string()
    } else {
        "no".to_string()
    }
}

fn truncate(value: &str, max_chars: usize) -> String {
    if value.chars().count() <= max_chars {
        value.to_string()
    } else {
        let mut result: String = value.chars().take(max_chars.saturating_sub(1)).collect();
        result.push('…');
        result
    }
}

fn grade_color(grade: HealthGrade) -> Color32 {
    match grade {
        HealthGrade::Good => GREEN,
        HealthGrade::Aging => YELLOW,
        HealthGrade::Warning => ORANGE,
        HealthGrade::Critical => RED,
        HealthGrade::Unknown => MUTED,
    }
}

fn impact_color(state: sectorscope_core::impact::ImpactState) -> Color32 {
    use sectorscope_core::impact::ImpactState;
    match state {
        ImpactState::Intact => GREEN,
        ImpactState::Slow => YELLOW,
        ImpactState::Damaged => ORANGE,
        ImpactState::Destroyed => RED,
    }
}

fn draw_hex_view(ui: &mut egui::Ui, dump: &HexDump, show_ascii: bool) {
    let width = dump.width.clamp(1, hex::MAX_WIDTH);
    let digits = hex_offset_digits(dump.offset + dump.bytes_read);
    hex_header(ui, width, digits, show_ascii);
    ui.separator();
    if dump.rows.is_empty() {
        ui.label(RichText::new("No bytes at this offset.").color(MUTED));
        return;
    }

    let row_height = ui.text_style_height(&egui::TextStyle::Monospace);
    ui.spacing_mut().item_spacing.y = 1.0;
    egui::ScrollArea::both()
        .id_salt("hex_rows")
        .auto_shrink([false, false])
        .show_rows(ui, row_height, dump.rows.len(), |ui, range| {
            for row in &dump.rows[range] {
                draw_hex_row(ui, row, width, digits, show_ascii);
            }
        });
}

fn hex_header(ui: &mut egui::Ui, width: usize, digits: usize, show_ascii: bool) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.label(
            RichText::new(format!("{:>digits$}", "offset"))
                .monospace()
                .color(MUTED),
        );
        ui.label(RichText::new("  ").monospace());
        for index in 0..width {
            if width >= 8 && index == width / 2 {
                ui.label(RichText::new(" ").monospace());
            }
            ui.label(
                RichText::new(format!("{:02x}", index & 0xff))
                    .monospace()
                    .color(MUTED),
            );
            ui.label(RichText::new(" ").monospace());
        }
        if show_ascii {
            ui.label(RichText::new(" ").monospace());
            ui.label(RichText::new("ascii").monospace().color(MUTED));
        }
    });
}

fn draw_hex_row(
    ui: &mut egui::Ui,
    row: &sectorscope_core::hex::HexRow,
    width: usize,
    digits: usize,
    show_ascii: bool,
) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.label(
            RichText::new(format!("{:0digits$x}", row.offset))
                .monospace()
                .color(MUTED),
        );
        ui.label(RichText::new("  ").monospace());
        for index in 0..width {
            if width >= 8 && index == width / 2 {
                ui.label(RichText::new(" ").monospace());
            }
            match row.bytes.get(index) {
                Some(byte) => {
                    ui.label(
                        RichText::new(format!("{byte:02x}"))
                            .monospace()
                            .color(hex_byte_color(*byte)),
                    );
                    ui.label(RichText::new(" ").monospace());
                }
                None => {
                    ui.label(RichText::new("   ").monospace());
                }
            }
        }
        if show_ascii {
            ui.label(RichText::new(" ").monospace());
            for byte in &row.bytes {
                ui.label(
                    RichText::new(hex::ascii_byte(*byte).to_string())
                        .monospace()
                        .color(hex_ascii_color(*byte)),
                );
            }
        }
    });
}

fn hex_byte_color(byte: u8) -> Color32 {
    if byte == 0 {
        Color32::from_gray(80)
    } else if hex::is_printable_ascii(byte) {
        Color32::from_rgb(205, 214, 226)
    } else if byte < 0x20 || byte == 0x7f {
        YELLOW
    } else {
        ACCENT
    }
}

fn hex_ascii_color(byte: u8) -> Color32 {
    if hex::is_printable_ascii(byte) {
        Color32::from_rgb(160, 220, 210)
    } else {
        Color32::from_gray(95)
    }
}

fn hex_offset_digits(max_offset: u64) -> usize {
    let mut needed = 1;
    let mut value = max_offset;
    while value >= 16 {
        value >>= 4;
        needed += 1;
    }
    needed.max(8)
}

fn default_recovery_destination() -> String {
    if let Some(home) = std::env::var_os("HOME") {
        PathBuf::from(home)
            .join("sectorscope-recovery")
            .display()
            .to_string()
    } else {
        "sectorscope-recovery".to_string()
    }
}

fn default_salvage_destination() -> String {
    if let Some(home) = std::env::var_os("HOME") {
        PathBuf::from(home)
            .join("sectorscope-salvage")
            .display()
            .to_string()
    } else {
        "sectorscope-salvage".to_string()
    }
}

fn default_evidence_destination() -> String {
    if let Some(home) = std::env::var_os("HOME") {
        PathBuf::from(home)
            .join("sectorscope-evidence")
            .display()
            .to_string()
    } else {
        "sectorscope-evidence".to_string()
    }
}

fn evidence_stamp() -> String {
    util::now_rfc3339()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch
            } else {
                '-'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use sectorscope_core::flash::{MmcInfo, SdCardInfo, SdStatus, UsbBridge};

    fn target() -> TargetInfo {
        TargetInfo {
            path: PathBuf::from("/dev/mmcblk0"),
            name: "mmcblk0".to_string(),
            kind: TargetKind::Disk,
            size_bytes: 8_000_000_000,
            logical_sector_size: 512,
            physical_sector_size: None,
            model: None,
            vendor: None,
            serial: None,
            firmware: None,
            transport: Some("mmc".to_string()),
            removable: false,
            rotational: Some(false),
            read_only: false,
            filesystem: None,
            label: None,
            uuid: None,
            mountpoints: Vec::new(),
            parent: None,
            partition_table: None,
            partuuid: None,
            sysfs: None,
        }
    }

    fn flash(sd: Option<SdCardInfo>, mmc: Option<MmcInfo>) -> FlashHealth {
        FlashHealth {
            schema: 1,
            tool_version: "test".to_string(),
            generated_at: "2026-11-29T00:00:00Z".to_string(),
            target: target(),
            block_device: "mmcblk0".to_string(),
            transport: "SD/MMC".to_string(),
            is_flash: true,
            capacity_bytes: 8_000_000_000,
            sd,
            mmc,
            usb: Some(UsbBridge {
                vid: "0bda".to_string(),
                pid: "0129".to_string(),
                manufacturer: Some("Generic".to_string()),
                product: Some("USB2.0-CRW".to_string()),
                serial: None,
                speed_mbps: Some(480),
            }),
            smart: SmartInfo::default(),
            health: HealthAssessment {
                grade: HealthGrade::Aging,
                score: Some(80),
                summary: "Old flash".to_string(),
                reasons: Vec::new(),
                usage_age_days: None,
                calendar_age_note: String::new(),
                media_kind: "SD card (SE08G)".to_string(),
            },
            notes: Vec::new(),
        }
    }

    fn row<'a>(rows: &'a [(String, String)], label: &str) -> Option<&'a str> {
        rows.iter()
            .find(|(key, _)| key == label)
            .map(|(_, value)| value.as_str())
    }

    #[test]
    fn synthetic_sd_card_renders_identity_age_and_speed_rows() {
        let card = SdCardInfo {
            cid: "02544d534530384780123456780146aa".to_string(),
            csd: None,
            manufacturer_id: 0x02,
            oem_id: "TM".to_string(),
            product: "SE08G".to_string(),
            serial: 0x1234_5678,
            manufacture_year: Some(2014),
            manufacture_month: Some(9),
            manufacture_date: Some("2014-09".to_string()),
            age_years: Some(12.2),
            csd_structure: Some(1),
            capacity_bytes: Some(7_751_073_792),
            read_block_bytes: Some(512),
            write_protected: Some(false),
            status: Some(SdStatus {
                speed_class: Some("Class 10".to_string()),
                uhs_speed_grade: Some("U1 (10 MB/s)".to_string()),
                video_speed_class: None,
                allocation_unit_bytes: Some(8 * 1024 * 1024),
                discard_supported: Some(false),
            }),
        };
        let rows = flash_detail_rows(&flash(Some(card), None));
        assert_eq!(row(&rows, "SD card"), Some("TM SE08G"));
        assert_eq!(row(&rows, "Manufactured"), Some("2014-09"));
        assert_eq!(row(&rows, "Card age"), Some("12.2 years"));
        assert_eq!(row(&rows, "Speed class"), Some("Class 10"));
        assert_eq!(row(&rows, "UHS grade"), Some("U1 (10 MB/s)"));
        assert_eq!(row(&rows, "CSD capacity"), Some("7.75 GB"));
        assert_eq!(row(&rows, "USB bridge"), Some("0bda:0129 USB2.0-CRW"));
    }

    #[test]
    fn synthetic_emmc_card_renders_lifetime_and_pre_eol_rows() {
        let mmc = MmcInfo {
            name: Some("MMC04G".to_string()),
            manufacture_date: Some("2020-06".to_string()),
            life_used_percent: Some(85),
            pre_eol: Some("warning (80% of reserved blocks used)".to_string()),
            ..Default::default()
        };
        let rows = flash_detail_rows(&flash(None, Some(mmc)));
        assert_eq!(row(&rows, "eMMC"), Some("MMC04G"));
        assert_eq!(row(&rows, "Manufactured"), Some("2020-06"));
        assert_eq!(row(&rows, "Life used"), Some("about 85%"));
        assert!(row(&rows, "Pre-EOL").unwrap().contains("80%"));
    }

    fn plan(preview: &str, read_only: bool) -> fs::CheckPlan {
        fs::CheckPlan {
            tool: Some(PathBuf::from(preview.split_whitespace().next().unwrap())),
            args: Vec::new(),
            read_only,
            available: true,
            needs_root: true,
            command_preview: preview.to_string(),
            install_hint: None,
            warning: None,
            notes: Vec::new(),
        }
    }

    fn fs_info(
        fstype: &str,
        mounted: bool,
        check: fs::CheckPlan,
        repair: fs::CheckPlan,
    ) -> FsInfo {
        FsInfo {
            fstype: Some(fstype.to_string()),
            label: None,
            uuid: None,
            mountpoints: if mounted {
                vec!["C:\\".to_string()]
            } else {
                Vec::new()
            },
            mounted,
            mounted_read_write: mounted,
            check: Some(check),
            repair: Some(repair),
            metadata: fs::FsMetadata::default(),
            notes: Vec::new(),
        }
    }

    #[test]
    fn unmounted_windows_plan_allows_check_and_gated_repair() {
        let fs = fs_info(
            "ntfs",
            false,
            plan("chkdsk.exe C:", true),
            plan("chkdsk.exe C: /f", false),
        );
        let check = check_view(&fs, false, false, false, "", "REPAIR C:");
        assert!(!check.mounted);
        assert_eq!(check.plan.unwrap().command_preview, "chkdsk.exe C:");
        assert!(check.can_run);
        assert!(!check.can_repair);

        let pending = check_view(&fs, true, false, false, "", "REPAIR C:");
        assert!(!pending.can_repair);
        assert!(pending.blockers.iter().any(|b| b.reason.contains("backup")));
        assert!(pending
            .blockers
            .iter()
            .any(|b| b.fix.contains("Type REPAIR C:")));
        assert!(pending
            .blockers
            .iter()
            .all(|b| b.context.contains("ntfs")));
        let confirmed = check_view(
            &fs,
            true,
            false,
            true,
            "REPAIR C:",
            "REPAIR C:",
        );
        assert!(confirmed.can_repair);
        assert!(confirmed.blockers.is_empty());
    }

    #[test]
    fn mounted_plan_blocks_check_and_repair() {
        let fs = fs_info(
            "ntfs",
            true,
            plan("chkdsk.exe C:", true),
            plan("chkdsk.exe C: /f", false),
        );
        let check = check_view(&fs, false, false, false, "", "REPAIR C:");
        assert!(check.mounted);
        assert!(!check.can_run);
        assert!(check
            .blockers
            .iter()
            .any(|b| b.fix.contains("Unmount C:\\")));
        assert!(check
            .blockers
            .iter()
            .all(|b| b.context.contains("ntfs at")));
        let repair = check_view(
            &fs,
            true,
            false,
            true,
            "REPAIR C:",
            "REPAIR C:",
        );
        assert!(!repair.can_repair);
    }

    #[test]
    fn macos_plan_is_shown_and_respects_the_running_state() {
        let fs = fs_info(
            "hfsplus",
            false,
            plan("fsck_hfs -n /dev/disk2s1", true),
            plan("fsck_hfs -f -y /dev/disk2s1", false),
        );
        let view = check_view(&fs, false, false, false, "", "REPAIR /dev/rdisk2s1");
        assert_eq!(
            view.plan.unwrap().command_preview,
            "fsck_hfs -n /dev/disk2s1"
        );
        assert!(view.can_run);

        let running = check_view(&fs, false, true, false, "", "REPAIR /dev/rdisk2s1");
        assert!(!running.can_run);
        assert!(running
            .blockers
            .iter()
            .any(|b| b.reason.contains("already running")));
    }
}

