//! Conservative EVO sector learning from the game log and projected telemetry.
//!
//! File access, parsing, correlation and persistence live on the worker thread. The adapter only
//! sends bounded samples and receives small session-start results without waiting for I/O.

use super::logs::{LogTailer, LoggedLap, SplitParser, completion_time_ms};
use crate::adapters::outline::{CandidateHistory, OutlineCandidate, RouteTopology, SamplingDomain};
use crate::model::Track;
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(super) const FALLBACK_SECTORS: [f64; 3] = [0.0, 1.0 / 3.0, 2.0 / 3.0];

const MIN_CONFIRM_LAPS: usize = 3;
const MAX_OBSERVATIONS: usize = 64;
const MAX_PENDING_LOG_LAPS: usize = 8;
const MATCH_TOLERANCE_MS: u32 = 500;
const MAX_CONFIRMED_DEVIATION: f64 = 0.005;
const MAX_PROMOTION_MAD: f64 = 0.002;
const MIN_SECTOR_WIDTH: f64 = 0.002;
const CHANNEL_CAPACITY: usize = 64;
const MAX_DIAGNOSTIC_BYTES: u64 = 128 * 1024;
const MAX_LEARNED_BYTES: u64 = 2 * 1024 * 1024;
const LEARNED_SCHEMA_VERSION: u32 = 3;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(super) struct EvoTrackKey {
    track: String,
    configuration: String,
    length_m: u32,
    hash: u64,
}

impl EvoTrackKey {
    pub fn new(track: &str, configuration: &str, length_m: f64) -> Option<Self> {
        if track.trim().is_empty()
            || configuration.trim().is_empty()
            || !length_m.is_finite()
            || !(100.0..=100_000.0).contains(&length_m)
        {
            return None;
        }
        let track = canonical(track);
        let configuration = canonical(configuration);
        let length_m = length_m.round() as u32;
        let material = format!("evo\0{track}\0{configuration}\0{length_m}");
        let hash = stable_hash(material.as_bytes());
        Some(Self {
            track,
            configuration,
            length_m,
            hash,
        })
    }

    fn is_valid(&self) -> bool {
        Self::new(&self.track, &self.configuration, f64::from(self.length_m))
            .is_some_and(|recomputed| recomputed == *self)
    }

    pub fn hash(&self) -> u64 {
        self.hash
    }

    fn topology(&self) -> RouteTopology {
        if self.configuration.contains("touristenfahrten") || self.configuration.contains("tourist")
        {
            RouteTopology::Open
        } else {
            RouteTopology::Closed
        }
    }

    fn outline_key(&self) -> String {
        format!("{:016x}", self.hash)
    }
}

fn canonical(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn stable_hash(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[derive(Debug, Clone)]
pub(super) struct TelemetrySample {
    pub epoch: u64,
    pub native_npos: f64,
    pub closed: bool,
    pub seconds: f64,
    pub lap_counter: u32,
    pub lap_clock_ms: u32,
    pub last_lap_ms: u32,
    pub lap_valid: bool,
    pub in_pit: bool,
    pub active_cars: u8,
    pub speed_mps: f32,
    pub track_length_m: f32,
    pub position: Option<(f32, f32)>,
}

#[derive(Debug, Clone)]
pub(super) struct SessionRequest {
    pub epoch: u64,
    pub key: EvoTrackKey,
    pub track_name: String,
    pub track_length_m: f64,
}

#[derive(Debug, Clone)]
pub(super) enum WorkerResult {
    SessionLoaded {
        epoch: u64,
        outline: Option<(Track, bool)>,
        native_to_outline: Option<NativeToOutlineMap>,
        /// The confirmed native timing model read from the cache, so the polling thread
        /// never reads it from disk itself.
        native_model: Option<NativeSectorModel>,
    },
    NativeModel {
        epoch: u64,
        model: NativeSectorModel,
    },
    MappingUpdated {
        epoch: u64,
        revision: u32,
        map: NativeToOutlineMap,
    },
    OfficialLap(crate::input::OfficialLapResult),
    OpenBootstrap {
        epoch: u64,
        source_revision: u32,
        track: Track,
        valid: bool,
    },
}

#[derive(Debug, Clone)]
pub(super) struct PendingOpenRun {
    pub epoch: u64,
    pub source_revision: u32,
    pub track: Track,
    pub valid: bool,
    pub lap_ms: u32,
}

enum WorkerMessage {
    Session(SessionRequest),
    Sample(TelemetrySample),
    InvalidateLap {
        epoch: u64,
    },
    OutlineCandidate {
        epoch: u64,
        source_revision: u32,
        candidate: OutlineCandidate,
    },
    OpenRun(PendingOpenRun),
    SaveOutline {
        key: EvoTrackKey,
        track: Track,
        valid: bool,
    },
    Stop,
}

/// One background reader/learner. `try_send` keeps all adapter calls nonblocking.
pub(super) struct EvoLearningWorker {
    tx: SyncSender<WorkerMessage>,
    rx: Receiver<WorkerResult>,
    overflow: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl EvoLearningWorker {
    pub fn spawn(log_dir: PathBuf, track_cache: Option<PathBuf>) -> Self {
        let (tx, rx) = mpsc::sync_channel(CHANNEL_CAPACITY);
        let (result_tx, result_rx) = mpsc::sync_channel(8);
        let overflow = Arc::new(AtomicBool::new(false));
        let running = Arc::new(AtomicBool::new(true));
        let thread_overflow = Arc::clone(&overflow);
        let thread_running = Arc::clone(&running);
        let join = thread::Builder::new()
            .name("evo-sector-learning".into())
            .spawn(move || {
                worker_loop(
                    rx,
                    result_tx,
                    thread_overflow,
                    thread_running,
                    log_dir,
                    track_cache,
                )
            })
            .ok();
        Self {
            tx,
            rx: result_rx,
            overflow,
            running,
            join,
        }
    }

    pub fn start_session(&self, request: SessionRequest) {
        self.try_send(WorkerMessage::Session(request));
    }

    pub fn sample(&self, sample: TelemetrySample) {
        self.try_send(WorkerMessage::Sample(sample));
    }

    pub fn invalidate_lap(&self, epoch: u64) {
        self.try_send(WorkerMessage::InvalidateLap { epoch });
    }

    pub fn outline_candidate(
        &self,
        epoch: u64,
        source_revision: u32,
        candidate: OutlineCandidate,
    ) -> Result<(), OutlineCandidate> {
        match self.tx.try_send(WorkerMessage::OutlineCandidate {
            epoch,
            source_revision,
            candidate,
        }) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(WorkerMessage::OutlineCandidate { candidate, .. }))
            | Err(TrySendError::Disconnected(WorkerMessage::OutlineCandidate {
                candidate, ..
            })) => Err(candidate),
            Err(_) => unreachable!("only an outline message was sent"),
        }
    }

    pub fn open_run(&self, run: PendingOpenRun) -> Result<(), Box<PendingOpenRun>> {
        match self.tx.try_send(WorkerMessage::OpenRun(run)) {
            Ok(()) => Ok(()),
            Err(
                TrySendError::Full(WorkerMessage::OpenRun(run))
                | TrySendError::Disconnected(WorkerMessage::OpenRun(run)),
            ) => Err(Box::new(run)),
            Err(_) => unreachable!("only an open run was sent"),
        }
    }

    pub fn save_outline(
        &self,
        key: EvoTrackKey,
        track: Track,
        valid: bool,
    ) -> Result<(), Box<(EvoTrackKey, Track, bool)>> {
        match self
            .tx
            .try_send(WorkerMessage::SaveOutline { key, track, valid })
        {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(WorkerMessage::SaveOutline { key, track, valid }))
            | Err(TrySendError::Disconnected(WorkerMessage::SaveOutline { key, track, valid })) => {
                Err(Box::new((key, track, valid)))
            }
            Err(_) => unreachable!("only an outline message was sent"),
        }
    }

    fn try_send(&self, message: WorkerMessage) {
        match self.tx.try_send(message) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => self.overflow.store(true, Ordering::Release),
            Err(TrySendError::Disconnected(_)) => {}
        }
    }

    pub fn try_result(&self) -> Result<WorkerResult, TryRecvError> {
        self.rx.try_recv()
    }

    pub fn stop(&mut self) {
        self.running.store(false, Ordering::Release);
        let _ = self.tx.try_send(WorkerMessage::Stop);
    }

    pub fn is_finished(&self) -> bool {
        self.join.as_ref().is_some_and(JoinHandle::is_finished)
    }

    pub fn join(&mut self) {
        self.stop();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for EvoLearningWorker {
    fn drop(&mut self) {
        self.stop();
        if self.is_finished()
            && let Some(join) = self.join.take()
        {
            let _ = join.join();
        }
        // If a local filesystem call is in progress, dropping the handle detaches the thread;
        // `running` is already false and the worker exits immediately after that call returns.
    }
}

fn project_directed_on_outline(
    x: f32,
    y: f32,
    dir_x: f32,
    dir_y: f32,
    reference_pct: f64,
    outline: &Track,
) -> Option<f64> {
    let n = outline.x.len();
    if n < 2 || outline.y.len() != n || !reference_pct.is_finite() {
        return None;
    }
    let count = if outline.closed { n } else { n - 1 };
    let mut matches = Vec::new();
    for index in 0..count {
        let next = (index + 1) % n;
        let (ax, ay) = (outline.x[index], outline.y[index]);
        let (dx, dy) = (outline.x[next] - ax, outline.y[next] - ay);
        let length_squared = dx * dx + dy * dy;
        if !length_squared.is_finite() || length_squared <= f32::EPSILON {
            continue;
        }
        let length = length_squared.sqrt();
        if (dx * dir_x + dy * dir_y) / length < 0.35 {
            continue;
        }
        let along = (((x - ax) * dx + (y - ay) * dy) / length_squared).clamp(0.0, 1.0);
        let pct = (index as f64 + f64::from(along)) / count as f64;
        let progress_distance = if outline.closed {
            cyclic_progress_distance(reference_pct, pct)
        } else {
            (reference_pct - pct).abs()
        };
        if progress_distance > 0.05 {
            continue;
        }
        let lateral = (x - (ax + along * dx)).hypot(y - (ay + along * dy));
        if lateral.is_finite() && lateral <= 30.0 {
            matches.push((pct, lateral));
        }
    }
    matches.sort_unstable_by(|a, b| a.1.total_cmp(&b.1));
    let &(best_pct, best_distance) = matches.first()?;
    if matches.iter().skip(1).any(|&(pct, distance)| {
        let difference = if outline.closed {
            cyclic_progress_distance(best_pct, pct)
        } else {
            (best_pct - pct).abs()
        };
        difference > 0.015 && distance - best_distance <= 2.0
    }) {
        return None;
    }
    Some(if outline.closed {
        best_pct.rem_euclid(1.0)
    } else {
        best_pct.clamp(0.0, 1.0)
    })
}

fn cyclic_progress_distance(a: f64, b: f64) -> f64 {
    let difference = (a - b).abs().rem_euclid(1.0);
    difference.min(1.0 - difference)
}

fn candidates_project_continuously(history: &CandidateHistory, outline: &Track) -> bool {
    history.representatives().all(|candidate| {
        let count = candidate.points.len();
        if count != 1000 {
            return false;
        }
        let closed = candidate.topology == RouteTopology::Closed;
        let segments = if closed { count } else { count - 1 };
        let mut previous: Option<f64> = None;
        for sample in 0..128 {
            let index = if closed {
                sample * count / 128
            } else {
                sample * (count - 1) / 127
            };
            let next = if index + 1 < count {
                index + 1
            } else if closed {
                0
            } else {
                index
            };
            let prior = if next == index { index - 1 } else { index };
            let a = candidate.points[prior];
            let b = candidate.points[next];
            let dx = b.0 - a.0;
            let dy = b.1 - a.1;
            let length = dx.hypot(dy);
            if !length.is_finite() || length <= f32::EPSILON {
                return false;
            }
            let point = candidate.points[index];
            let Some(pct) = project_directed_on_outline(
                point.0,
                point.1,
                dx / length,
                dy / length,
                index as f64 / segments as f64,
                outline,
            ) else {
                return false;
            };
            if let Some(previous) = previous {
                let delta = if closed {
                    (pct - previous + 0.5_f64).rem_euclid(1.0) - 0.5
                } else {
                    pct - previous
                };
                if !(-0.005..=0.05).contains(&delta) {
                    return false;
                }
            }
            previous = Some(pct);
        }
        true
    })
}

fn geometry_path(root: &Path, key: &EvoTrackKey) -> PathBuf {
    root.join("geometry")
        .join(format!("{:016x}.json", key.hash()))
}

fn learned_path(root: &Path, key: &EvoTrackKey) -> PathBuf {
    root.join("learned")
        .join(format!("{:016x}.json", key.hash()))
}

const NATIVE_DOMAIN: &str = "evo.graphics.npos@1244.v1";

fn native_sector_path(root: &Path, key: &EvoTrackKey) -> PathBuf {
    root.join("sectors")
        .join(format!("{:016x}.json", key.hash()))
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OriginObservation {
    start_finish_npos: f64,
    event_fingerprint: u64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NativeSectorObservation {
    start_finish_npos: f64,
    split_end_npos: Vec<f64>,
    fingerprint: u64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NativeSectorFileV1 {
    schema_version: u32,
    coordinate_domain: String,
    shared_memory_version: String,
    key: EvoTrackKey,
    track_length_m: f64,
    topology: RouteTopology,
    origin_observations: Vec<OriginObservation>,
    sector_observations: Vec<NativeSectorObservation>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct NativeSectorModel {
    pub origin: f64,
    pub raw_boundaries: Vec<f64>,
    pub starts: Vec<f64>,
    pub sector_model_confirmed: bool,
}

pub(super) fn load_native_model(
    root: &Path,
    request: &SessionRequest,
) -> Option<NativeSectorModel> {
    NativeSectorFileV1::load(root, request)?.confirmed_model()
}

fn circular_center(values: &[f64]) -> Option<f64> {
    let reference = *values.first()?;
    let lifted: Vec<f64> = values
        .iter()
        .map(|v| reference + (v - reference + 0.5).rem_euclid(1.0) - 0.5)
        .collect();
    let center = median(lifted.clone());
    let deviations: Vec<_> = lifted.iter().map(|v| (v - center).abs()).collect();
    if deviations.iter().any(|d| *d > MAX_CONFIRMED_DEVIATION)
        || median(deviations) > MAX_PROMOTION_MAD
    {
        return None;
    }
    Some(center.rem_euclid(1.0))
}

impl NativeSectorFileV1 {
    fn load_or_initialize(root: &Path, request: &SessionRequest) -> io::Result<Self> {
        let path = native_sector_path(root, &request.key);
        if read_schema_version(&path, MAX_LEARNED_BYTES) == Some(2) {
            archive_v2_sector_file(&path)?;
        }
        if let Some(file) = Self::load(root, request) {
            return Ok(file);
        }
        let file = Self::blank(request);
        file.save(root, request)?;
        Ok(file)
    }

    fn confirmed_model(&self) -> Option<NativeSectorModel> {
        if self.topology != RouteTopology::Closed {
            return None;
        }
        let mut best: Option<(&NativeSectorObservation, Vec<&NativeSectorObservation>)> = None;
        let mut tied = false;
        for reference in &self.sector_observations {
            let group: Vec<_> = self
                .sector_observations
                .iter()
                .filter(|candidate| {
                    candidate.split_end_npos.len() == reference.split_end_npos.len()
                        && cyclic_progress_distance(
                            candidate.start_finish_npos,
                            reference.start_finish_npos,
                        ) <= 2.0 * MAX_CONFIRMED_DEVIATION
                        && candidate
                            .split_end_npos
                            .iter()
                            .zip(&reference.split_end_npos)
                            .all(|(a, b)| {
                                cyclic_progress_distance(*a, *b) <= 2.0 * MAX_CONFIRMED_DEVIATION
                            })
                })
                .collect();
            if group.len() < MIN_CONFIRM_LAPS {
                continue;
            }
            let origin = circular_center(
                &group
                    .iter()
                    .map(|o| o.start_finish_npos)
                    .collect::<Vec<_>>(),
            );
            let splits_valid = (0..reference.split_end_npos.len()).all(|i| {
                circular_center(
                    &group
                        .iter()
                        .map(|o| o.split_end_npos[i])
                        .collect::<Vec<_>>(),
                )
                .is_some()
            });
            if origin.is_none() || !splits_valid {
                continue;
            }
            if best
                .as_ref()
                .is_none_or(|(_, prior)| group.len() > prior.len())
            {
                best = Some((reference, group));
                tied = false;
            } else if let Some((_, prior)) = best.as_ref()
                && group.len() == prior.len()
                && group.iter().any(|candidate| {
                    !prior
                        .iter()
                        .any(|old| old.fingerprint == candidate.fingerprint)
                })
            {
                tied = true;
            }
        }
        if tied {
            best = None;
        }
        let Some((reference, group)) = best else {
            let mut origin_group: Option<Vec<&OriginObservation>> = None;
            let mut ambiguous = false;
            for reference in &self.origin_observations {
                let group: Vec<_> = self
                    .origin_observations
                    .iter()
                    .filter(|candidate| {
                        cyclic_progress_distance(
                            reference.start_finish_npos,
                            candidate.start_finish_npos,
                        ) <= 2.0 * MAX_CONFIRMED_DEVIATION
                    })
                    .collect();
                if group.len() < MIN_CONFIRM_LAPS
                    || circular_center(
                        &group
                            .iter()
                            .map(|o| o.start_finish_npos)
                            .collect::<Vec<_>>(),
                    )
                    .is_none()
                {
                    continue;
                }
                if origin_group
                    .as_ref()
                    .is_none_or(|old| group.len() > old.len())
                {
                    origin_group = Some(group);
                    ambiguous = false;
                } else if let Some(old) = origin_group.as_ref()
                    && group.len() == old.len()
                    && group.iter().any(|candidate| {
                        !old.iter()
                            .any(|prior| prior.event_fingerprint == candidate.event_fingerprint)
                    })
                {
                    ambiguous = true;
                }
            }
            if ambiguous {
                return None;
            }
            let group = origin_group?;
            let origin = circular_center(
                &group
                    .iter()
                    .map(|o| o.start_finish_npos)
                    .collect::<Vec<_>>(),
            )?;
            return Some(NativeSectorModel {
                origin,
                raw_boundaries: Vec::new(),
                starts: FALLBACK_SECTORS.to_vec(),
                sector_model_confirmed: false,
            });
        };
        let origin = circular_center(
            &group
                .iter()
                .map(|o| o.start_finish_npos)
                .collect::<Vec<_>>(),
        )?;
        let raw_boundaries: Vec<_> = (0..reference.split_end_npos.len())
            .map(|i| {
                circular_center(
                    &group
                        .iter()
                        .map(|o| o.split_end_npos[i])
                        .collect::<Vec<_>>(),
                )
            })
            .collect::<Option<_>>()?;
        let phases: Vec<_> = raw_boundaries
            .iter()
            .map(|v| (v - origin).rem_euclid(1.0))
            .collect();
        if !valid_sector_boundaries_for_length(&phases, self.track_length_m) {
            return None;
        }
        let mut starts = vec![0.0];
        starts.extend(phases);
        Some(NativeSectorModel {
            origin,
            raw_boundaries,
            starts,
            sector_model_confirmed: true,
        })
    }

    fn blank(request: &SessionRequest) -> Self {
        Self {
            schema_version: 1,
            coordinate_domain: NATIVE_DOMAIN.into(),
            shared_memory_version: "1.0".into(),
            key: request.key.clone(),
            track_length_m: request.track_length_m,
            topology: request.key.topology(),
            origin_observations: Vec::new(),
            sector_observations: Vec::new(),
        }
    }

    fn valid(&self, request: &SessionRequest) -> bool {
        if self.schema_version != 1
            || self.coordinate_domain != NATIVE_DOMAIN
            || self.shared_memory_version != "1.0"
            || self.key != request.key
            || !self.key.is_valid()
            || self.topology != self.key.topology()
            || !self.track_length_m.is_finite()
            || (self.track_length_m - request.track_length_m).abs() > 1.0
            || self.origin_observations.len() > MAX_OBSERVATIONS
            || self.sector_observations.len() > MAX_OBSERVATIONS
        {
            return false;
        }
        let valid_position = |n: f64| n.is_finite() && (0.0..=1.0).contains(&n);
        let mut origins = HashSet::new();
        if self
            .origin_observations
            .iter()
            .any(|o| !valid_position(o.start_finish_npos) || !origins.insert(o.event_fingerprint))
        {
            return false;
        }
        let mut sectors = HashSet::new();
        self.sector_observations.iter().all(|o| {
            let phases: Vec<_> = o
                .split_end_npos
                .iter()
                .map(|n| (n - o.start_finish_npos).rem_euclid(1.0))
                .collect();
            valid_position(o.start_finish_npos)
                && o.split_end_npos.iter().all(|n| valid_position(*n))
                && sectors.insert(o.fingerprint)
                && valid_sector_boundaries_for_length(&phases, self.track_length_m)
        })
    }

    fn read(path: &Path, request: &SessionRequest) -> Option<Self> {
        if fs::metadata(path).ok()?.len() > MAX_LEARNED_BYTES {
            return None;
        }
        let file: Self = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
        file.valid(request).then_some(file)
    }

    fn load(root: &Path, request: &SessionRequest) -> Option<Self> {
        let path = native_sector_path(root, &request.key);
        Self::read(&path, request).or_else(|| Self::read(&backup_path(&path), request))
    }

    fn save(&self, root: &Path, request: &SessionRequest) -> io::Result<()> {
        if !self.valid(request) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid EVO native sector cache",
            ));
        }
        let path = native_sector_path(root, &request.key);
        let backup = backup_path(&path);
        fs::create_dir_all(path.parent().unwrap_or(root))?;
        if fs::metadata(&backup).is_ok_and(|m| m.len() > MAX_LEARNED_BYTES)
            || read_schema_version(&backup, MAX_LEARNED_BYTES).is_some_and(|v| v != 1)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "incompatible EVO sector backup",
            ));
        }
        if let Ok(bytes) = fs::read(&backup)
            && let Ok(other) = serde_json::from_slice::<Self>(&bytes)
            && other.key != self.key
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "EVO sector cache key collision",
            ));
        }
        if let Some(version) = read_schema_version(&path, MAX_LEARNED_BYTES) {
            if version == 2 {
                archive_v2_sector_file(&path)?;
            } else if version != 1 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "incompatible EVO sector schema",
                ));
            }
        }
        if fs::metadata(&path).is_ok_and(|m| m.len() > MAX_LEARNED_BYTES) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversized EVO sector cache",
            ));
        }
        if let Ok(bytes) = fs::read(&path)
            && let Ok(other) = serde_json::from_slice::<Self>(&bytes)
            && other.key != self.key
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "EVO sector cache key collision",
            ));
        }
        if path.exists()
            && Self::read(&path, request).is_none()
            && Self::read(&backup, request).is_some()
        {
            fs::remove_file(&path)?;
        }
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        if bytes.len() as u64 > MAX_LEARNED_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "EVO sector cache too large",
            ));
        }
        atomic_replace(&path, &bytes)
    }
}

fn archive_v2_sector_file(path: &Path) -> io::Result<()> {
    let bytes = fs::read(path)?;
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid sector cache path"))?;
    for index in 0..10_000 {
        let suffix = if index == 0 {
            String::new()
        } else {
            format!(".{index}")
        };
        let archive = path.with_file_name(format!("{stem}.legacy-v2{suffix}.json"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&archive)
        {
            Ok(mut file) => {
                if let Err(error) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
                    let _ = fs::remove_file(&archive);
                    return Err(error);
                }
                return fs::remove_file(path);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "no free legacy sector archive name",
    ))
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GeometryOutline {
    pub name: String,
    pub length: f64,
    pub x: Vec<f32>,
    pub y: Vec<f32>,
    pub closed: bool,
    pub geometry_revision: u32,
}

impl From<&Track> for GeometryOutline {
    fn from(track: &Track) -> Self {
        Self {
            name: track.name.clone(),
            length: track.length,
            x: track.x.clone(),
            y: track.y.clone(),
            closed: track.closed,
            geometry_revision: track.geometry_revision,
        }
    }
}

impl GeometryOutline {
    fn track(&self) -> Track {
        Track {
            name: self.name.clone(),
            length: self.length,
            x: self.x.clone(),
            y: self.y.clone(),
            closed: self.closed,
            geometry_revision: self.geometry_revision,
            sectors: FALLBACK_SECTORS.to_vec(),
            ..Track::default()
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CalibrationPair {
    pub raw_npos: f64,
    pub x_m: f32,
    pub y_m: f32,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct GeometryCalibrationRun {
    pub fingerprint: u64,
    pub points: Vec<CalibrationPair>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct NativeToOutlineMap {
    pub coordinate_domain: String,
    pub geometry_revision: u32,
    pub raw_npos_knots: Vec<f64>,
    pub source_fingerprints: Vec<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeometryFileV1 {
    schema_version: u32,
    key: EvoTrackKey,
    track_length_m: f64,
    topology: RouteTopology,
    sampling_domain: SamplingDomain,
    active_outline: Option<GeometryOutline>,
    outline_valid: bool,
    next_session_id: u64,
    candidate_pool: CandidateHistory,
    #[serde(default)]
    calibration_runs: Vec<GeometryCalibrationRun>,
    #[serde(default)]
    native_to_outline: Option<NativeToOutlineMap>,
}

/// Geometry-only view of production v3 files; obsolete sector fields are ignored.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LegacyGeometryV3 {
    schema_version: u32,
    key: EvoTrackKey,
    track_length_m: f64,
    topology: RouteTopology,
    sampling_domain: SamplingDomain,
    active_outline: Option<GeometryOutline>,
    outline_valid: bool,
    next_session_id: u64,
    candidate_pool: CandidateHistory,
}

impl LegacyGeometryV3 {
    fn into_geometry(self) -> Option<GeometryFileV1> {
        (self.schema_version == LEARNED_SCHEMA_VERSION).then_some(GeometryFileV1 {
            schema_version: 1,
            key: self.key,
            track_length_m: self.track_length_m,
            topology: self.topology,
            sampling_domain: self.sampling_domain,
            active_outline: self.active_outline,
            outline_valid: self.outline_valid,
            next_session_id: self.next_session_id,
            candidate_pool: self.candidate_pool,
            calibration_runs: Vec::new(),
            native_to_outline: None,
        })
    }
}

impl GeometryFileV1 {
    fn refit_mapping(&mut self) -> bool {
        if !self.outline_valid {
            return false;
        }
        let Some(outline) = self.active_outline.as_ref() else {
            return false;
        };
        let Some(map) = super::geometry_mapping::fit(outline, &self.calibration_runs) else {
            return false;
        };
        if !self.valid_map(&map) || super::geometry_mapping::query(&map, 0.0).is_none() {
            return false;
        }
        self.native_to_outline = Some(map);
        true
    }

    fn blank(request: &SessionRequest) -> Self {
        Self {
            schema_version: 1,
            key: request.key.clone(),
            track_length_m: request.track_length_m,
            topology: request.key.topology(),
            sampling_domain: SamplingDomain::MeasuredDistance,
            active_outline: None,
            outline_valid: false,
            next_session_id: 1,
            candidate_pool: CandidateHistory::default(),
            calibration_runs: Vec::new(),
            native_to_outline: None,
        }
    }
    fn valid_run(run: &GeometryCalibrationRun) -> bool {
        if !(128..=256).contains(&run.points.len())
            || !run.points.iter().all(|p| {
                p.raw_npos.is_finite()
                    && (0.0..=1.0).contains(&p.raw_npos)
                    && p.x_m.is_finite()
                    && p.y_m.is_finite()
                    && p.x_m.abs() <= 100_000.0
                    && p.y_m.abs() <= 100_000.0
            })
        {
            return false;
        }
        let mut coverage = 0.0;
        for pair in run.points.windows(2) {
            let step = (pair[1].raw_npos - pair[0].raw_npos + 0.5).rem_euclid(1.0) - 0.5;
            if step <= 0.0 || step > 0.025 {
                return false;
            }
            coverage += step;
        }
        (0.95..=1.025).contains(&coverage)
    }
    fn read(source: &Path, request: &SessionRequest) -> Option<Self> {
        if fs::metadata(source).ok()?.len() > MAX_LEARNED_BYTES {
            return None;
        }
        let mut value: serde_json::Value = serde_json::from_slice(&fs::read(source).ok()?).ok()?;
        let object = value.as_object_mut()?;
        let runs = object
            .remove("calibrationRuns")
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        let map = object.remove("nativeToOutline");
        let mut file: Self = serde_json::from_value(value).ok()?;
        if !file.valid_geometry(request) {
            return None;
        }
        let mut fingerprints = HashSet::new();
        file.calibration_runs = runs
            .into_iter()
            .filter_map(|v| serde_json::from_value::<GeometryCalibrationRun>(v).ok())
            .filter(|run| Self::valid_run(run) && fingerprints.insert(run.fingerprint))
            .rev()
            .take(4)
            .collect();
        file.calibration_runs.reverse();
        file.native_to_outline = map
            .and_then(|v| serde_json::from_value::<NativeToOutlineMap>(v).ok())
            .filter(|map| file.valid_map(map));
        Some(file)
    }

    fn valid_map(&self, map: &NativeToOutlineMap) -> bool {
        if map.coordinate_domain != "evo.graphics.npos@1244.v1"
            || self.active_outline.as_ref().is_none_or(|outline| {
                !outline.closed || outline.geometry_revision != map.geometry_revision
            })
            || !self.outline_valid
            || map.raw_npos_knots.len() != 256
            || map.source_fingerprints.is_empty()
            || map.source_fingerprints.len() > 4
            || map
                .raw_npos_knots
                .iter()
                .any(|v| !v.is_finite() || !(0.0..1.0).contains(v))
        {
            return false;
        }
        let mut sources = HashSet::new();
        if map.source_fingerprints.iter().any(|id| {
            !sources.insert(*id)
                || !self
                    .calibration_runs
                    .iter()
                    .any(|run| run.fingerprint == *id)
        }) {
            return false;
        }
        let mut sum = 0.0;
        for i in 0..256 {
            let step = (map.raw_npos_knots[(i + 1) % 256] - map.raw_npos_knots[i]).rem_euclid(1.0);
            if step <= 0.0 || step > 0.04 {
                return false;
            }
            sum += step;
        }
        (sum - 1.0).abs() <= 1e-6
    }

    fn valid_geometry(&self, request: &SessionRequest) -> bool {
        if (self.outline_valid && self.active_outline.is_none())
            || self.schema_version != 1
            || self.key != request.key
            || !self.key.is_valid()
            || !self.track_length_m.is_finite()
            || (self.track_length_m - request.track_length_m).abs() > 1.0
            || self.topology != self.key.topology()
            || self.sampling_domain != SamplingDomain::MeasuredDistance
            || self.next_session_id == 0
            || !self.candidate_pool.is_valid(
                &self.key.outline_key(),
                self.topology,
                self.sampling_domain,
            )
            || self.next_session_id <= self.candidate_pool.last_session_id()
            || self.candidate_pool.candidates().any(|c| {
                c.measured_length().is_none_or(|length| {
                    !(request.track_length_m * 0.7..=request.track_length_m * 1.3).contains(&length)
                })
            })
        {
            return false;
        }
        let Some(outline) = &self.active_outline else {
            return true;
        };
        if outline.name != request.track_name
            || !outline.length.is_finite()
            || (outline.length - request.track_length_m).abs() > 1.0
            || outline.geometry_revision == 0
            || outline.geometry_revision == u32::MAX
            || outline.closed != (self.topology == RouteTopology::Closed)
            || outline.x.len() != 1000
            || outline.y.len() != 1000
            || outline
                .x
                .iter()
                .chain(&outline.y)
                .any(|v| !v.is_finite() || v.abs() > 100_000.0)
        {
            return false;
        }
        let count = if outline.closed { 1000 } else { 999 };
        let mut length = 0.0;
        for i in 0..count {
            let next = (i + 1) % 1000;
            let segment =
                f64::from((outline.x[next] - outline.x[i]).hypot(outline.y[next] - outline.y[i]));
            if !segment.is_finite() || segment > 100.0 {
                return false;
            }
            length += segment;
        }
        (request.track_length_m * 0.7..=request.track_length_m * 1.3).contains(&length)
    }

    fn load_or_migrate(root: &Path, request: &SessionRequest) -> Option<Self> {
        let path = geometry_path(root, &request.key);
        let protected = read_schema_version(&path, MAX_LEARNED_BYTES).is_some_and(|v| v != 1);
        for source in [&path, &backup_path(&path)] {
            if let Some(file) = Self::read(source, request) {
                return Some(file);
            }
        }
        if protected {
            return None;
        }
        let old = learned_path(root, &request.key);
        for source in [&old, &backup_path(&old)] {
            if !fs::metadata(source).is_ok_and(|m| m.len() <= MAX_LEARNED_BYTES) {
                continue;
            }
            let Ok(bytes) = fs::read(source) else {
                continue;
            };
            let Ok(legacy) = serde_json::from_slice::<LegacyGeometryV3>(&bytes) else {
                continue;
            };
            let Some(file) = legacy.into_geometry() else {
                continue;
            };
            if !file.valid_geometry(request) {
                continue;
            }
            if let Err(error) = file.save(root, request) {
                eprintln!("EVO geometry migration failed: {error}");
            }
            return Some(file);
        }
        None
    }

    fn save(&self, root: &Path, request: &SessionRequest) -> io::Result<()> {
        if !self.valid_geometry(request) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid EVO geometry",
            ));
        }
        let mut fingerprints = HashSet::new();
        if self.calibration_runs.len() > 4
            || self
                .calibration_runs
                .iter()
                .any(|run| !Self::valid_run(run) || !fingerprints.insert(run.fingerprint))
            || self
                .native_to_outline
                .as_ref()
                .is_some_and(|map| !self.valid_map(map))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid EVO geometry calibration",
            ));
        }
        let path = geometry_path(root, &request.key);
        let backup = backup_path(&path);
        for existing in [&path, &backup] {
            if fs::metadata(existing).is_ok_and(|m| m.len() > MAX_LEARNED_BYTES)
                || read_schema_version(existing, MAX_LEARNED_BYTES).is_some_and(|v| v != 1)
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "incompatible EVO geometry schema or size",
                ));
            }
            if let Ok(bytes) = fs::read(existing)
                && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes)
                && let Some(key) = value
                    .get("key")
                    .and_then(|v| serde_json::from_value::<EvoTrackKey>(v.clone()).ok())
                && key != self.key
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "EVO geometry cache key collision",
                ));
            }
        }
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        if bytes.len() as u64 > MAX_LEARNED_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "EVO geometry too large",
            ));
        }
        fs::create_dir_all(path.parent().unwrap_or(root))?;
        if path.exists()
            && Self::read(&path, request).is_none()
            && Self::read(&backup, request).is_some()
        {
            fs::remove_file(&path)?;
        }
        atomic_replace(&path, &bytes)
    }
}

fn valid_sector_boundaries(boundaries: &[f64], width: f64) -> bool {
    if boundaries.len() > 9 {
        return false;
    }
    let mut previous = 0.0;
    for &boundary in boundaries {
        if !boundary.is_finite() || boundary - previous < width {
            return false;
        }
        previous = boundary;
    }
    1.0 - previous >= width
}

fn valid_sector_boundaries_for_length(boundaries: &[f64], length_m: f64) -> bool {
    if !length_m.is_finite() || !(100.0..=100_000.0).contains(&length_m) {
        return false;
    }
    let width = (20.0 / length_m).max(MIN_SECTOR_WIDTH);
    valid_sector_boundaries(boundaries, width)
}

fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    if values.len().is_multiple_of(2) {
        (values[mid - 1] + values[mid]) * 0.5
    } else {
        values[mid]
    }
}

fn read_schema_version(path: &Path, max_bytes: u64) -> Option<u64> {
    if fs::metadata(path).ok()?.len() > max_bytes {
        return None;
    }
    serde_json::from_slice::<serde_json::Value>(&fs::read(path).ok()?)
        .ok()?
        .get("schemaVersion")?
        .as_u64()
}

fn backup_path(path: &Path) -> PathBuf {
    path.with_extension("json.bak")
}

fn atomic_replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path.file_name().and_then(|v| v.to_str()).unwrap_or("cache");
    let temp = parent.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
    ));
    let backup = backup_path(path);
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp)?;
    if let Err(error) = file.write_all(bytes).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    drop(file);

    let had_original = path.exists();
    if had_original {
        // The destination remains recoverable if the second rename fails or the process exits.
        if backup.exists()
            && let Err(error) = fs::remove_file(&backup)
        {
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
        if let Err(error) = fs::rename(path, &backup) {
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
    }
    if let Err(error) = fs::rename(&temp, path) {
        if had_original {
            let _ = fs::rename(&backup, path);
        }
        let _ = fs::remove_file(&temp);
        return Err(error);
    }
    Ok(())
}

struct PendingLog {
    epoch: u64,
    received_at: f64,
    lap: LoggedLap,
}

struct DiagnosticLog {
    reported: HashSet<&'static str>,
    file: Option<fs::File>,
    path: Option<PathBuf>,
    bytes: u64,
}

impl DiagnosticLog {
    fn new(root: Option<&Path>) -> Self {
        let mut diagnostic = Self {
            reported: HashSet::new(),
            file: None,
            path: None,
            bytes: 0,
        };
        let Some(root) = root else {
            return diagnostic;
        };
        let path = root.join("sector-learning.log");
        let opened = fs::create_dir_all(root)
            .and_then(|()| OpenOptions::new().create(true).append(true).open(&path));
        let file = match opened {
            Ok(file) => file,
            Err(error) => {
                eprintln!(
                    "EVO sector learner diagnostics unavailable ({:?})",
                    error.kind()
                );
                return diagnostic;
            }
        };
        let bytes = match file.metadata() {
            Ok(metadata) => metadata.len(),
            Err(error) => {
                eprintln!(
                    "EVO sector learner diagnostics unavailable ({:?})",
                    error.kind()
                );
                return diagnostic;
            }
        };
        let file = if bytes > MAX_DIAGNOSTIC_BYTES {
            drop(file);
            match OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&path)
            {
                Ok(file) => file,
                Err(error) => {
                    eprintln!(
                        "EVO sector learner diagnostics unavailable ({:?})",
                        error.kind()
                    );
                    return diagnostic;
                }
            }
        } else {
            file
        };
        diagnostic.bytes = if bytes > MAX_DIAGNOSTIC_BYTES {
            0
        } else {
            bytes
        };
        diagnostic.file = Some(file);
        diagnostic.path = Some(path);
        diagnostic
    }

    fn log(&mut self, message: String) {
        #[cfg(not(test))]
        eprintln!("{message}");
        let message = if message.len() as u64 > MAX_DIAGNOSTIC_BYTES - 64 {
            "EVO sector learner diagnostic event omitted (too large)".to_owned()
        } else {
            message
        };
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();
        let line = format!("{stamp} {message}\n");
        if self.file.is_none() {
            return;
        }
        let truncate = self.bytes.saturating_add(line.len() as u64) > MAX_DIAGNOSTIC_BYTES;
        if truncate {
            self.file = None;
            let Some(path) = self.path.as_ref() else {
                return;
            };
            match OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(path)
            {
                Ok(file) => self.file = Some(file),
                Err(error) => {
                    eprintln!(
                        "EVO sector learner diagnostics unavailable ({:?})",
                        error.kind()
                    );
                    return;
                }
            }
            self.bytes = 0;
        }
        let result = {
            let file = self.file.as_mut().unwrap();
            file.write_all(line.as_bytes()).and_then(|()| file.flush())
        };
        match result {
            Ok(()) => self.bytes = self.bytes.saturating_add(line.len() as u64),
            Err(error) => {
                self.file = None;
                eprintln!(
                    "EVO sector learner diagnostics unavailable ({:?})",
                    error.kind()
                );
            }
        }
    }

    fn report_once(&mut self, category: &'static str, message: String) {
        if self.reported.insert(category) {
            self.log(message);
        }
    }
}

fn worker_loop(
    rx: Receiver<WorkerMessage>,
    results: SyncSender<WorkerResult>,
    overflow: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    log_dir: PathBuf,
    track_cache: Option<PathBuf>,
) {
    let mut tailer = LogTailer::new(log_dir);
    let mut parser = SplitParser::default();
    let mut active: Option<SessionRequest> = None;
    let mut geometry: Option<GeometryFileV1> = None;
    let mut native_cache: Option<NativeSectorFileV1> = None;
    let mut native_tracker = super::native_timing::Tracker::default();
    let mut native_laps = VecDeque::<super::native_timing::CompletedLap>::new();
    let mut contributing_session: Option<u64> = None;
    let mut pending_logs = VecDeque::<PendingLog>::new();
    let mut pending_open = VecDeque::<(Instant, PendingOpenRun)>::new();
    let mut open_completions = VecDeque::<(Instant, u32)>::new();
    let mut pending_results = VecDeque::<WorkerResult>::new();
    let mut diagnostics = DiagnosticLog::new(track_cache.as_deref());
    let mut current_seconds = 0.0;
    let mut last_log_poll = Instant::now() - Duration::from_secs(1);
    let mut last_reported_error = None::<io::ErrorKind>;
    let mut tail_generation = tailer.generation();

    while running.load(Ordering::Acquire) {
        while let Some(result) = pending_results.pop_front() {
            match results.try_send(result) {
                Ok(()) => {}
                Err(TrySendError::Full(result)) => {
                    pending_results.push_front(result);
                    break;
                }
                Err(TrySendError::Disconnected(_)) => return,
            }
        }
        if pending_results.len() >= 16 {
            thread::sleep(Duration::from_millis(10));
            continue;
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(WorkerMessage::Stop) => break,
            Ok(WorkerMessage::Session(request)) => {
                if !pending_logs.is_empty() {
                    diagnostics.log(format!(
                        "EVO sector learner: session reset discarded {} pending parsed log laps",
                        pending_logs.len()
                    ));
                }
                current_seconds = 0.0;
                native_tracker.invalidate();
                native_laps.clear();
                pending_logs.clear();
                pending_open.clear();
                open_completions.clear();
                parser.reset();
                tailer.seek_to_latest_end();
                tail_generation = tailer.generation();
                let same_track = active.as_ref().is_some_and(|old| old.key == request.key);
                let mut state = if same_track {
                    geometry
                        .take()
                        .unwrap_or_else(|| GeometryFileV1::blank(&request))
                } else {
                    track_cache
                        .as_ref()
                        .and_then(|root| GeometryFileV1::load_or_migrate(root, &request))
                        .unwrap_or_else(|| GeometryFileV1::blank(&request))
                };
                if let Some(root) = track_cache.as_ref()
                    && state.active_outline.is_some()
                    && !geometry_path(root, &request.key).exists()
                    && let Err(error) = state.save(root, &request)
                {
                    diagnostics.log(format!(
                        "EVO geometry cache retry failed ({:?})",
                        error.kind()
                    ));
                }
                if state.native_to_outline.is_none()
                    && state.refit_mapping()
                    && let Some(root) = track_cache.as_ref()
                    && let Err(error) = state.save(root, &request)
                {
                    diagnostics.log(format!(
                        "EVO geometry mapping save failed ({:?})",
                        error.kind()
                    ));
                }
                if state.outline_valid
                    && let Some(track) = &state.active_outline
                    && track.geometry_revision < u32::MAX - 1
                {
                    let reference = OutlineCandidate {
                        track_key: request.key.outline_key(),
                        topology: state.topology,
                        domain: SamplingDomain::MeasuredDistance,
                        valid: true,
                        session_id: 0,
                        points: track
                            .x
                            .iter()
                            .copied()
                            .zip(track.y.iter().copied())
                            .collect(),
                    };
                    if let Some(candidate) = state
                        .candidate_pool
                        .select(&reference, state.candidate_pool.session_count() == 1)
                    {
                        let mut proposed_track = track.clone();
                        proposed_track.x = candidate.points.iter().map(|p| p.0).collect();
                        proposed_track.y = candidate.points.iter().map(|p| p.1).collect();
                        proposed_track.geometry_revision =
                            track.geometry_revision.saturating_add(1);
                        if candidates_project_continuously(
                            &state.candidate_pool,
                            &proposed_track.track(),
                        ) {
                            let mut proposed = state.clone();
                            proposed.active_outline = Some(proposed_track);
                            proposed.native_to_outline = None;
                            proposed.refit_mapping();
                            if proposed.valid_geometry(&request)
                                && track_cache
                                    .as_ref()
                                    .is_none_or(|root| proposed.save(root, &request).is_ok())
                            {
                                state = proposed;
                                diagnostics.log(format!(
                                    "EVO learner {:016x}: promoted outline",
                                    request.key.hash()
                                ));
                            } else {
                                diagnostics.log(format!(
                                    "EVO learner {:016x}: promotion validation or write failed",
                                    request.key.hash()
                                ));
                            }
                        } else {
                            diagnostics.log(format!(
                                "EVO learner {:016x}: geometric continuity rejected promotion",
                                request.key.hash()
                            ));
                        }
                    }
                }
                let outline = state
                    .active_outline
                    .as_ref()
                    .map(|outline| (outline.track(), state.outline_valid));
                contributing_session = None;
                geometry = Some(state);
                native_cache = Some(
                    track_cache
                        .as_ref()
                        .and_then(|root| {
                            NativeSectorFileV1::load_or_initialize(root, &request).ok()
                        })
                        .unwrap_or_else(|| NativeSectorFileV1::blank(&request)),
                );
                active = Some(request.clone());
                let result = WorkerResult::SessionLoaded {
                    epoch: request.epoch,
                    outline,
                    native_to_outline: geometry
                        .as_ref()
                        .and_then(|file| file.native_to_outline.clone()),
                    native_model: native_cache
                        .as_ref()
                        .and_then(NativeSectorFileV1::confirmed_model),
                };
                pending_results.push_back(result);
            }
            Ok(WorkerMessage::InvalidateLap { epoch }) => {
                if active
                    .as_ref()
                    .is_some_and(|session| session.epoch == epoch)
                {
                    native_tracker.invalidate();
                }
            }
            Ok(WorkerMessage::Sample(sample)) => {
                if active
                    .as_ref()
                    .is_some_and(|session| session.epoch == sample.epoch)
                {
                    current_seconds = sample.seconds;
                    if overflow.swap(false, Ordering::AcqRel) {
                        native_tracker.invalidate();
                        diagnostics.log(
                            "EVO timing sample queue overflow; no timing data retained".into(),
                        );
                    }
                    if let Some((origin, completed)) = native_tracker.sample(&sample)
                        && let (Some(request), Some(cache)) =
                            (active.as_ref(), native_cache.as_mut())
                    {
                        let fingerprint = stable_hash(
                            format!(
                                "{}:{}:{}",
                                request.epoch,
                                sample.lap_counter,
                                sample.seconds.to_bits()
                            )
                            .as_bytes(),
                        );
                        cache.origin_observations.push(OriginObservation {
                            start_finish_npos: origin,
                            event_fingerprint: fingerprint,
                        });
                        if cache.origin_observations.len() > MAX_OBSERVATIONS {
                            cache.origin_observations.remove(0);
                        }
                        if let Some(lap) = completed {
                            if let Some(points) =
                                super::geometry_mapping::downsample(&lap.calibration)
                                && let Some(state) = geometry.as_mut()
                            {
                                let run = GeometryCalibrationRun {
                                    fingerprint,
                                    points,
                                };
                                let proposal = state.active_outline.as_ref().and_then(|outline| {
                                    super::geometry_mapping::fit(
                                        outline,
                                        std::slice::from_ref(&run),
                                    )
                                });
                                let compatible = match (&state.native_to_outline, &proposal) {
                                    (Some(old), Some(new)) => old
                                        .raw_npos_knots
                                        .iter()
                                        .zip(&new.raw_npos_knots)
                                        .all(|(a, b)| cyclic_progress_distance(*a, *b) <= 0.015),
                                    (Some(_), None) => false,
                                    _ => true,
                                };
                                if compatible
                                    && !state
                                        .calibration_runs
                                        .iter()
                                        .any(|old| old.fingerprint == fingerprint)
                                {
                                    state.calibration_runs.push(run);
                                    if state.calibration_runs.len() > 4 {
                                        state.calibration_runs.remove(0);
                                    }
                                    let previous = state.native_to_outline.clone();
                                    state.native_to_outline = None;
                                    if !state.refit_mapping()
                                        && previous.as_ref().is_some_and(|map| state.valid_map(map))
                                    {
                                        state.native_to_outline = previous;
                                    }
                                    if let Some(root) = track_cache.as_ref()
                                        && let Err(error) = state.save(root, request)
                                    {
                                        diagnostics.log(format!(
                                            "EVO calibration save failed ({:?})",
                                            error.kind()
                                        ));
                                    }
                                    if let Some(map) = state.native_to_outline.clone() {
                                        pending_results.push_back(WorkerResult::MappingUpdated {
                                            epoch: request.epoch,
                                            revision: map.geometry_revision,
                                            map,
                                        });
                                    }
                                }
                            }
                            native_laps.push_back(lap);
                            while native_laps.len() > 8 {
                                native_laps.pop_front();
                            }
                        } else {
                            diagnostics.log(
                                "EVO native learner: boundary without a clean completed lap".into(),
                            );
                        }
                        if let Some(root) = track_cache.as_ref()
                            && let Err(error) = cache.save(root, request)
                        {
                            diagnostics
                                .log(format!("EVO native cache save failed ({:?})", error.kind()));
                        }
                        if let Some(model) = cache.confirmed_model() {
                            pending_results.push_back(WorkerResult::NativeModel {
                                epoch: request.epoch,
                                model,
                            });
                        }
                    }
                }
            }
            Ok(WorkerMessage::SaveOutline { key, track, valid }) => {
                if let (Some(request), Some(state)) = (active.as_ref(), geometry.as_mut())
                    && request.key == key
                {
                    if state.outline_valid && state.active_outline.is_some() {
                        continue;
                    }
                    if state
                        .active_outline
                        .as_ref()
                        .map(|old| old.geometry_revision)
                        != Some(track.geometry_revision)
                    {
                        state.native_to_outline = None;
                    }
                    state.active_outline = Some(GeometryOutline::from(&track));
                    state.outline_valid = valid;
                    if state.native_to_outline.is_none() {
                        state.refit_mapping();
                    }
                    if let Some(map) = state.native_to_outline.clone() {
                        pending_results.push_back(WorkerResult::MappingUpdated {
                            epoch: request.epoch,
                            revision: map.geometry_revision,
                            map,
                        });
                    }
                    if let Some(root) = track_cache.as_ref()
                        && let Err(error) = state.save(root, request)
                    {
                        diagnostics.log(format!(
                            "EVO learner {:016x}: outline save failed ({:?})",
                            key.hash(),
                            error.kind()
                        ));
                    }
                }
            }
            Ok(WorkerMessage::OutlineCandidate {
                epoch,
                source_revision,
                mut candidate,
            }) => {
                if let (Some(request), Some(state)) = (active.as_ref(), geometry.as_mut())
                    && request.epoch == epoch
                    && candidate.domain == SamplingDomain::MeasuredDistance
                    && candidate.topology == request.key.topology()
                    && state
                        .active_outline
                        .as_ref()
                        .is_some_and(|track| track.geometry_revision == source_revision)
                {
                    let session_id = contributing_session.unwrap_or(state.next_session_id);
                    candidate.session_id = session_id;
                    candidate.track_key = request.key.outline_key();
                    let length_ratio =
                        candidate.measured_length().unwrap_or(0.0) / request.track_length_m;
                    if state.candidate_pool.observe(candidate) {
                        diagnostics.log(format!("EVO learner {:016x}: accepted outline candidate, length ratio {length_ratio:.3}", request.key.hash()));
                        if contributing_session.is_none() {
                            contributing_session = Some(session_id);
                            state.next_session_id = session_id.saturating_add(1);
                        }
                        if let Some(root) = track_cache.as_ref()
                            && let Err(error) = state.save(root, request)
                        {
                            diagnostics.log(format!(
                                "EVO learner {:016x}: candidate save failed ({:?})",
                                request.key.hash(),
                                error.kind()
                            ));
                        }
                    } else {
                        diagnostics.log(format!(
                            "EVO learner {:016x}: rejected invalid outline candidate",
                            request.key.hash()
                        ));
                    }
                } else {
                    diagnostics.log(
                        "EVO learner: rejected stale or incompatible outline candidate".into(),
                    );
                }
            }
            Ok(WorkerMessage::OpenRun(run)) => {
                if active.as_ref().is_some_and(|session| {
                    session.epoch == run.epoch && session.key.topology() == RouteTopology::Open
                }) {
                    pending_open.push_back((Instant::now(), run));
                    while pending_open.len() > 8 {
                        pending_open.pop_front();
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }

        if !running.load(Ordering::Acquire) {
            break;
        }
        if last_log_poll.elapsed() >= Duration::from_secs(1) {
            last_log_poll = Instant::now();
            match tailer.read_appended() {
                Ok(lines) => {
                    last_reported_error = None;
                    if tailer.generation() != tail_generation {
                        parser.reset();
                        pending_open.clear();
                        open_completions.clear();
                        if !pending_logs.is_empty() {
                            diagnostics.log(format!(
                                "EVO sector learner: log rotation discarded {} pending parsed log laps",
                                pending_logs.len()
                            ));
                        }
                        pending_logs.clear();
                        tail_generation = tailer.generation();
                        diagnostics.report_once(
                            "log-rotation",
                            "EVO sector learner: log rotated or was truncated; split parser reset"
                                .into(),
                        );
                    }
                    if let Some(session) = active.as_ref() {
                        for line in lines {
                            if session.key.topology() == RouteTopology::Open
                                && let Some(ms) = completion_time_ms(&line)
                            {
                                open_completions.push_back((Instant::now(), ms));
                                while open_completions.len() > 8 {
                                    open_completions.pop_front();
                                }
                            }
                            if SplitParser::is_unsupported_split_line(&line) {
                                diagnostics.report_once(
                                    "unsupported-splits",
                                    "EVO sector learner: unsupported split grammar/count; using thirds"
                                        .into(),
                                );
                            }
                            if let Some(lap) = parser.push_line(&line) {
                                diagnostics.log(format!(
                                    "EVO sector learner: parsed complete log lap {} ms",
                                    lap.lap_ms
                                ));
                                pending_logs.push_back(PendingLog {
                                    epoch: session.epoch,
                                    received_at: current_seconds,
                                    lap,
                                });
                                while pending_logs.len() > MAX_PENDING_LOG_LAPS {
                                    if let Some(dropped) = pending_logs.pop_front() {
                                        diagnostics.log(format!(
                                            "EVO sector learner: pending log queue overflow dropped lap {} ms",
                                            dropped.lap.lap_ms
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
                Err(error) => {
                    if last_reported_error != Some(error.kind()) {
                        // Never include the log line or a car/player identifier in diagnostics.
                        diagnostics.log(format!("EVO log tail unavailable ({:?})", error.kind()));
                        last_reported_error = Some(error.kind());
                    }
                }
            }
        }
        if let (Some(request), Some(cache)) = (active.as_ref(), native_cache.as_mut()) {
            let pending_count = pending_logs.len();
            for _ in 0..pending_count {
                let Some(pending) = pending_logs.pop_front() else {
                    break;
                };
                if pending.epoch != request.epoch
                    || current_seconds - pending.received_at > 40.0 * 60.0
                {
                    continue;
                }
                let candidates: Vec<_> = native_laps
                    .iter()
                    .enumerate()
                    .filter(|(_, lap)| {
                        lap.lap_ms.abs_diff(pending.lap.lap_ms) <= MATCH_TOLERANCE_MS
                    })
                    .map(|(index, _)| index)
                    .collect();
                if candidates.is_empty() {
                    pending_logs.push_back(pending);
                    continue;
                }
                if candidates.len() != 1 {
                    continue;
                }
                let lap = native_laps.remove(candidates[0]).unwrap();
                if pending_logs
                    .iter()
                    .any(|other| other.lap.lap_ms.abs_diff(lap.lap_ms) <= MATCH_TOLERANCE_MS)
                {
                    pending_logs
                        .retain(|other| other.lap.lap_ms.abs_diff(lap.lap_ms) > MATCH_TOLERANCE_MS);
                    diagnostics
                        .log("EVO native learner: ambiguous log candidates discarded".into());
                    continue;
                }
                if !lap.solo
                    || cache
                        .sector_observations
                        .iter()
                        .any(|item| item.fingerprint == pending.lap.fingerprint)
                {
                    continue;
                }
                diagnostics.log(format!(
                    "EVO native learner: matched player lap {}",
                    lap.counter
                ));
                let sector_sum: u64 = pending
                    .lap
                    .split_ms
                    .iter()
                    .map(|&value| u64::from(value))
                    .sum();
                if pending.lap.lap_ms == lap.lap_ms && sector_sum == u64::from(lap.lap_ms) {
                    pending_results.push_back(WorkerResult::OfficialLap(
                        crate::input::OfficialLapResult {
                            epoch: request.epoch,
                            completed_laps: lap.counter,
                            lap_ms: pending.lap.lap_ms,
                            sector_ms: pending.lap.split_ms.clone(),
                            fingerprint: pending.lap.fingerprint,
                        },
                    ));
                }
                if let Some(boundaries) = super::native_timing::split_positions(
                    &lap.samples,
                    lap.origin,
                    &pending.lap.split_ms,
                    request.track_length_m,
                ) {
                    cache.sector_observations.push(NativeSectorObservation {
                        start_finish_npos: lap.origin,
                        split_end_npos: boundaries,
                        fingerprint: pending.lap.fingerprint,
                    });
                    if cache.sector_observations.len() > MAX_OBSERVATIONS {
                        cache.sector_observations.remove(0);
                    }
                    if let Some(root) = track_cache.as_ref()
                        && let Err(error) = cache.save(root, request)
                    {
                        diagnostics.log(format!(
                            "EVO native sector save failed ({:?})",
                            error.kind()
                        ));
                    }
                    if let Some(model) = cache.confirmed_model() {
                        pending_results.push_back(WorkerResult::NativeModel {
                            epoch: request.epoch,
                            model,
                        });
                    }
                }
            }
        }
        while pending_open
            .front()
            .is_some_and(|(at, _)| at.elapsed() > Duration::from_secs(10))
        {
            pending_open.pop_front();
        }
        while open_completions
            .front()
            .is_some_and(|(at, _)| at.elapsed() > Duration::from_secs(10))
        {
            open_completions.pop_front();
        }
        if let (Some(request), Some(state)) = (active.as_ref(), geometry.as_mut())
            && let Some((_, run)) = pending_open.front()
            && let Some((index, _)) = open_completions
                .iter()
                .enumerate()
                .filter(|(_, (_, ms))| ms.abs_diff(run.lap_ms) <= MATCH_TOLERANCE_MS)
                .min_by_key(|(index, (_, ms))| (ms.abs_diff(run.lap_ms), *index))
        {
            open_completions.remove(index);
            let (_, run) = pending_open.pop_front().expect("pending run exists");
            let current_revision = state
                .active_outline
                .as_ref()
                .map_or(0, |track| track.geometry_revision);
            if run.source_revision == current_revision {
                let mut proposed = state.clone();
                let mut new_contributing_session = None;
                let bootstrap =
                    proposed.active_outline.is_none() || (!proposed.outline_valid && run.valid);
                if bootstrap {
                    let mut track = run.track.clone();
                    track.geometry_revision = current_revision.saturating_add(1);
                    track.sectors = FALLBACK_SECTORS.to_vec();
                    proposed.active_outline = Some(GeometryOutline::from(&track));
                    proposed.native_to_outline = None;
                    proposed.outline_valid = run.valid;
                    proposed.refit_mapping();
                }
                if run.valid {
                    let session_id = contributing_session.unwrap_or(proposed.next_session_id);
                    let candidate = OutlineCandidate {
                        track_key: request.key.outline_key(),
                        topology: RouteTopology::Open,
                        domain: SamplingDomain::MeasuredDistance,
                        valid: true,
                        session_id,
                        points: run
                            .track
                            .x
                            .iter()
                            .copied()
                            .zip(run.track.y.iter().copied())
                            .collect(),
                    };
                    if proposed.candidate_pool.observe(candidate) && contributing_session.is_none()
                    {
                        new_contributing_session = Some(session_id);
                        proposed.next_session_id = session_id.saturating_add(1);
                    }
                }
                if proposed.valid_geometry(request)
                    && track_cache
                        .as_ref()
                        .is_none_or(|root| proposed.save(root, request).is_ok())
                {
                    *state = proposed;
                    if new_contributing_session.is_some() {
                        contributing_session = new_contributing_session;
                    }
                    if bootstrap && let Some(outline) = state.active_outline.as_ref() {
                        pending_logs.clear();
                        let result = WorkerResult::OpenBootstrap {
                            epoch: run.epoch,
                            source_revision: run.source_revision,
                            track: outline.track(),
                            valid: run.valid,
                        };
                        pending_results.push_back(result);
                    }
                    diagnostics.log(format!(
                        "EVO learner {:016x}: matched open timing event",
                        request.key.hash()
                    ));
                }
            }
        }
    }
    if !pending_logs.is_empty() {
        diagnostics.log(format!(
            "EVO sector learner: worker stopped with {} pending parsed log laps",
            pending_logs.len()
        ));
    }
}

pub(super) fn default_log_dir() -> PathBuf {
    if let Some(path) = std::env::var_os("OPENSIMHUD_EVO_LOG_DIR") {
        return PathBuf::from(path);
    }
    let profile = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."));
    profile.join("Saved Games").join("ACE").join("Logs")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn key() -> EvoTrackKey {
        EvoTrackKey::new("Red Bull Ring", "GP", 4318.0).unwrap()
    }

    #[test]
    fn geometry_migration_ignores_corrupt_legacy_sector_data() {
        let dir = temporary_dir();
        let request = SessionRequest {
            epoch: 1,
            key: key(),
            track_name: "Red Bull Ring".into(),
            track_length_m: 4318.0,
        };
        let radius = request.track_length_m / std::f64::consts::TAU;
        let outline = Track {
            name: request.track_name.clone(),
            length: request.track_length_m,
            x: (0..1000)
                .map(|i| (i as f64 * std::f64::consts::TAU / 1000.0).cos() as f32 * radius as f32)
                .collect(),
            y: (0..1000)
                .map(|i| (i as f64 * std::f64::consts::TAU / 1000.0).sin() as f32 * radius as f32)
                .collect(),
            sectors: FALLBACK_SECTORS.to_vec(),
            geometry_revision: 7,
            ..Track::default()
        };
        let mut candidate_pool = CandidateHistory::default();
        assert!(
            candidate_pool.observe(OutlineCandidate {
                track_key: request.key.outline_key(),
                topology: RouteTopology::Closed,
                domain: SamplingDomain::MeasuredDistance,
                valid: true,
                session_id: 1,
                points: outline
                    .x
                    .iter()
                    .copied()
                    .zip(outline.y.iter().copied())
                    .collect(),
            })
        );
        let mut value = serde_json::json!({
            "schemaVersion": LEARNED_SCHEMA_VERSION,
            "key": request.key.clone(),
            "trackLengthM": request.track_length_m,
            "topology": request.key.topology(),
            "samplingDomain": SamplingDomain::MeasuredDistance,
            "activeOutline": outline,
            "outlineValid": true,
            "nextSessionId": 2,
            "candidatePool": candidate_pool,
        });
        value["observations"] = serde_json::json!([{ "anchors": "corrupt" }]);
        value["activeOutline"]["sectors"] = serde_json::json!("obsolete and corrupt");
        let bytes = serde_json::to_vec(&value).unwrap();
        let path = learned_path(&dir, &request.key);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, &bytes).unwrap();
        fs::write(backup_path(&path), &bytes).unwrap();

        let geometry = GeometryFileV1::load_or_migrate(&dir, &request).unwrap();
        assert_eq!(
            geometry.active_outline.as_ref().unwrap().geometry_revision,
            7
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(fs::read(backup_path(&path)).unwrap(), bytes);
        assert!(geometry_path(&dir, &request.key).exists());
        let new_geometry: serde_json::Value =
            serde_json::from_slice(&fs::read(geometry_path(&dir, &request.key)).unwrap()).unwrap();
        assert!(new_geometry.get("observations").is_none());
        assert!(new_geometry["activeOutline"].get("sectors").is_none());
        assert!(geometry.calibration_runs.is_empty());
        assert!(geometry.native_to_outline.is_none());
        assert_eq!(geometry.candidate_pool.session_count(), 1);
        assert_eq!(geometry.next_session_id, 2);
        let sectors = native_sector_path(&dir, &request.key);
        fs::create_dir_all(sectors.parent().unwrap()).unwrap();
        fs::write(&sectors, b"broken").unwrap();
        fs::write(backup_path(&sectors), b"also broken").unwrap();
        let mut worker = EvoLearningWorker::spawn(dir.join("logs"), Some(dir.clone()));
        worker.start_session(request.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        let result = loop {
            if let Ok(result) = worker.try_result() {
                break result;
            }
            assert!(Instant::now() < deadline, "worker selection timed out");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(
            matches!(result, WorkerResult::SessionLoaded { outline: Some((track, true)), .. } if track.geometry_revision == 7)
        );
        worker.join();
        let mut existing = GeometryFileV1::load_or_migrate(&dir, &request).unwrap();
        existing.active_outline.as_mut().unwrap().geometry_revision = 6;
        existing.save(&dir, &request).unwrap();
        assert_eq!(
            GeometryFileV1::load_or_migrate(&dir, &request)
                .unwrap()
                .active_outline
                .unwrap()
                .geometry_revision,
            6
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
        let failure_root = dir.join("write-failure");
        let old_path = learned_path(&failure_root, &request.key);
        fs::create_dir_all(old_path.parent().unwrap()).unwrap();
        fs::write(&old_path, &bytes).unwrap();
        fs::write(failure_root.join("geometry"), b"not a directory").unwrap();
        let in_memory = GeometryFileV1::load_or_migrate(&failure_root, &request).unwrap();
        assert_eq!(in_memory.active_outline.unwrap().geometry_revision, 7);
        assert_eq!(fs::read(old_path).unwrap(), bytes);
        let mut worker =
            EvoLearningWorker::spawn(failure_root.join("logs"), Some(failure_root.clone()));
        worker.start_session(request.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        while worker.try_result().is_err() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        fs::remove_file(failure_root.join("geometry")).unwrap();
        let mut next_request = request.clone();
        next_request.epoch += 1;
        worker.start_session(next_request);
        while worker.try_result().is_err() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        worker.join();
        assert!(geometry_path(&failure_root, &request.key).exists());
        let protected_root = dir.join("future-schema");
        let old_path = learned_path(&protected_root, &request.key);
        fs::create_dir_all(old_path.parent().unwrap()).unwrap();
        fs::write(&old_path, &bytes).unwrap();
        let future_path = geometry_path(&protected_root, &request.key);
        fs::create_dir_all(future_path.parent().unwrap()).unwrap();
        let future = br#"{"schemaVersion":99}"#;
        fs::write(&future_path, future).unwrap();
        assert!(GeometryFileV1::load_or_migrate(&protected_root, &request).is_none());
        assert_eq!(fs::read(&future_path).unwrap(), future);
        assert_eq!(fs::read(old_path).unwrap(), bytes);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn geometry_cache_drops_bad_calibration_without_losing_outline() {
        let dir = temporary_dir();
        let request = SessionRequest {
            epoch: 1,
            key: key(),
            track_name: "Red Bull Ring".into(),
            track_length_m: 4318.0,
        };
        let radius = request.track_length_m / std::f64::consts::TAU;
        let mut file = GeometryFileV1::blank(&request);
        file.active_outline = Some(GeometryOutline::from(&Track {
            name: request.track_name.clone(),
            length: request.track_length_m,
            x: (0..1000)
                .map(|i| (i as f64 * std::f64::consts::TAU / 1000.0).cos() as f32 * radius as f32)
                .collect(),
            y: (0..1000)
                .map(|i| (i as f64 * std::f64::consts::TAU / 1000.0).sin() as f32 * radius as f32)
                .collect(),
            sectors: FALLBACK_SECTORS.to_vec(),
            geometry_revision: 2,
            ..Track::default()
        }));
        file.outline_valid = true;
        file.calibration_runs.push(GeometryCalibrationRun {
            fingerprint: 10,
            points: (0..256)
                .map(|i| CalibrationPair {
                    raw_npos: i as f64 / 256.0,
                    x_m: (radius * ((0.19 + i as f64 / 256.0) * std::f64::consts::TAU).cos())
                        as f32,
                    y_m: (radius * ((0.19 + i as f64 / 256.0) * std::f64::consts::TAU).sin())
                        as f32,
                })
                .collect(),
        });
        file.native_to_outline = Some(NativeToOutlineMap {
            coordinate_domain: NATIVE_DOMAIN.into(),
            geometry_revision: 2,
            raw_npos_knots: (0..256)
                .map(|i| (0.19 + i as f64 / 256.0).rem_euclid(1.0))
                .collect(),
            source_fingerprints: vec![10],
        });
        file.save(&dir, &request).unwrap();
        let path = geometry_path(&dir, &request.key);
        assert!(
            GeometryFileV1::load_or_migrate(&dir, &request)
                .unwrap()
                .native_to_outline
                .is_some()
        );
        let mut worker = EvoLearningWorker::spawn(dir.join("logs"), Some(dir.clone()));
        worker.start_session(request.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        let result = loop {
            if let Ok(result) = worker.try_result() {
                break result;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(matches!(
            result,
            WorkerResult::SessionLoaded {
                native_to_outline: Some(_),
                ..
            }
        ));
        worker.join();
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let mut bad_run = value["calibrationRuns"][0].clone();
        bad_run["points"][0]["rawNpos"] = serde_json::json!(2.0);
        value["calibrationRuns"]
            .as_array_mut()
            .unwrap()
            .push(bad_run);
        value["nativeToOutline"]["geometryRevision"] = serde_json::json!(3);
        fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        let stale = GeometryFileV1::load_or_migrate(&dir, &request).unwrap();
        assert!(stale.native_to_outline.is_none());
        assert_eq!(stale.calibration_runs.len(), 1);
        let mut worker = EvoLearningWorker::spawn(dir.join("logs"), Some(dir.clone()));
        worker.start_session(request.clone());
        let deadline = Instant::now() + Duration::from_secs(5);
        let result = loop {
            if let Ok(result) = worker.try_result() {
                break result;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        };
        match result {
            WorkerResult::SessionLoaded {
                native_to_outline: Some(map),
                outline: Some((track, true)),
                ..
            } => {
                assert_eq!(track.geometry_revision, 2);
                assert!((map.raw_npos_knots[0] - 0.19).abs() < 0.002);
            }
            _ => panic!("expected refitted mapper and intact outline"),
        }
        worker.join();
        value["calibrationRuns"] = serde_json::json!([{ "points": "bad" }]);
        value["nativeToOutline"] = serde_json::json!({ "rawNposKnots": "bad" });
        fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        let recovered = GeometryFileV1::load_or_migrate(&dir, &request).unwrap();
        assert_eq!(recovered.active_outline.unwrap().geometry_revision, 2);
        assert!(recovered.calibration_runs.is_empty());
        assert!(recovered.native_to_outline.is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn native_cache_is_independent_and_protects_future_schema() {
        let dir = temporary_dir();
        let request = SessionRequest {
            epoch: 1,
            key: key(),
            track_name: "Red Bull Ring".into(),
            track_length_m: 4318.0,
        };
        let mut file = NativeSectorFileV1::blank(&request);
        file.origin_observations.push(OriginObservation {
            start_finish_npos: 0.023,
            event_fingerprint: 1,
        });
        file.sector_observations.push(NativeSectorObservation {
            start_finish_npos: 0.023,
            split_end_npos: vec![0.35, 0.68],
            fingerprint: 2,
        });
        file.save(&dir, &request).unwrap();
        let loaded = NativeSectorFileV1::load(&dir, &request).unwrap();
        assert_eq!(loaded.sector_observations.len(), 1);
        assert!(!geometry_path(&dir, &request.key).exists());
        let path = native_sector_path(&dir, &request.key);
        let newer = br#"{"schemaVersion":99}"#;
        fs::write(&path, newer).unwrap();
        assert!(file.save(&dir, &request).is_err());
        assert_eq!(fs::read(&path).unwrap(), newer);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn native_cache_recovers_backup_without_replacing_a_future_primary() {
        let dir = temporary_dir();
        let request = SessionRequest {
            epoch: 1,
            key: key(),
            track_name: "Red Bull Ring".into(),
            track_length_m: 4318.0,
        };
        let mut file = NativeSectorFileV1::blank(&request);
        file.origin_observations.push(OriginObservation {
            start_finish_npos: 0.023,
            event_fingerprint: 1,
        });
        file.save(&dir, &request).unwrap();
        file.save(&dir, &request).unwrap();
        let path = native_sector_path(&dir, &request.key);
        let backup = backup_path(&path);
        let backup_bytes = fs::read(&backup).unwrap();
        fs::write(&path, b"corrupt").unwrap();
        assert_eq!(
            NativeSectorFileV1::load(&dir, &request)
                .unwrap()
                .origin_observations
                .len(),
            1
        );
        file.save(&dir, &request).unwrap();
        assert_eq!(fs::read(&backup).unwrap(), backup_bytes);
        let future = br#"{"schemaVersion":99}"#;
        fs::write(&path, future).unwrap();
        assert_eq!(
            NativeSectorFileV1::load_or_initialize(&dir, &request)
                .unwrap()
                .origin_observations
                .len(),
            1
        );
        assert!(file.save(&dir, &request).is_err());
        assert_eq!(fs::read(&path).unwrap(), future);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn native_cache_archives_v2_without_overwriting_existing_archive() {
        let dir = temporary_dir();
        let request = SessionRequest {
            epoch: 1,
            key: key(),
            track_name: "Red Bull Ring".into(),
            track_length_m: 4318.0,
        };
        let file = NativeSectorFileV1::blank(&request);
        let path = native_sector_path(&dir, &request.key);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let previous = path.with_file_name(format!("{:016x}.legacy-v2.json", request.key.hash()));
        fs::write(&previous, b"existing").unwrap();
        let legacy = br#"{"schemaVersion":2,"old":true}"#;
        fs::write(&path, legacy).unwrap();
        file.save(&dir, &request).unwrap();
        assert_eq!(fs::read(&previous).unwrap(), b"existing");
        let second = path.with_file_name(format!("{:016x}.legacy-v2.1.json", request.key.hash()));
        assert_eq!(fs::read(second).unwrap(), legacy);
        assert!(NativeSectorFileV1::load(&dir, &request).is_some());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn independent_cache_key_collisions_are_rejected_without_overwriting_data() {
        let dir = temporary_dir();
        let wanted = SessionRequest {
            epoch: 1,
            key: key(),
            track_name: "Red Bull Ring".into(),
            track_length_m: 4318.0,
        };
        let other = SessionRequest {
            epoch: 1,
            key: EvoTrackKey::new("Other", "GP", 4318.0).unwrap(),
            track_name: "Other".into(),
            track_length_m: 4318.0,
        };
        let geometry_path = geometry_path(&dir, &wanted.key);
        let sector_path = native_sector_path(&dir, &wanted.key);
        fs::create_dir_all(geometry_path.parent().unwrap()).unwrap();
        fs::create_dir_all(sector_path.parent().unwrap()).unwrap();
        let geometry_bytes = serde_json::to_vec(&GeometryFileV1::blank(&other)).unwrap();
        let sector_bytes = serde_json::to_vec(&NativeSectorFileV1::blank(&other)).unwrap();
        fs::write(&geometry_path, &geometry_bytes).unwrap();
        fs::write(&sector_path, &sector_bytes).unwrap();
        assert!(GeometryFileV1::load_or_migrate(&dir, &wanted).is_none());
        assert!(NativeSectorFileV1::load(&dir, &wanted).is_none());
        assert!(GeometryFileV1::blank(&wanted).save(&dir, &wanted).is_err());
        assert!(
            NativeSectorFileV1::blank(&wanted)
                .save(&dir, &wanted)
                .is_err()
        );
        assert_eq!(fs::read(geometry_path).unwrap(), geometry_bytes);
        assert_eq!(fs::read(sector_path).unwrap(), sector_bytes);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn geometry_backup_recovers_and_unknown_primary_is_never_overwritten() {
        let dir = temporary_dir();
        let request = SessionRequest {
            epoch: 1,
            key: key(),
            track_name: "Red Bull Ring".into(),
            track_length_m: 4318.0,
        };
        let file = GeometryFileV1::blank(&request);
        file.save(&dir, &request).unwrap();
        file.save(&dir, &request).unwrap();
        let path = geometry_path(&dir, &request.key);
        let backup = backup_path(&path);
        let backup_bytes = fs::read(&backup).unwrap();
        fs::write(&path, b"broken").unwrap();
        assert!(GeometryFileV1::load_or_migrate(&dir, &request).is_some());
        file.save(&dir, &request).unwrap();
        assert_eq!(fs::read(&backup).unwrap(), backup_bytes);
        let future = br#"{"schemaVersion":99}"#;
        fs::write(&path, future).unwrap();
        assert!(GeometryFileV1::load_or_migrate(&dir, &request).is_some());
        assert!(file.save(&dir, &request).is_err());
        assert_eq!(fs::read(&path).unwrap(), future);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn native_cache_reconstructs_model_without_geometry_and_rejects_outliers() {
        let request = SessionRequest {
            epoch: 1,
            key: key(),
            track_name: "Red Bull Ring".into(),
            track_length_m: 4318.0,
        };
        let mut file = NativeSectorFileV1::blank(&request);
        for (id, origin) in [0.999, 0.001, 0.0].into_iter().enumerate() {
            file.origin_observations.push(OriginObservation {
                start_finish_npos: origin,
                event_fingerprint: id as u64,
            });
            file.sector_observations.push(NativeSectorObservation {
                start_finish_npos: origin,
                split_end_npos: vec![(origin + 0.32) % 1.0, (origin + 0.68) % 1.0],
                fingerprint: id as u64,
            });
        }
        file.sector_observations.push(NativeSectorObservation {
            start_finish_npos: 0.2,
            split_end_npos: vec![0.5, 0.8],
            fingerprint: 9,
        });
        let model = file.confirmed_model().unwrap();
        assert!(cyclic_progress_distance(model.origin, 0.0) < 0.001);
        assert!((model.starts[1] - 0.32).abs() < 0.002);
        assert!((model.starts[2] - 0.68).abs() < 0.002);
        assert_eq!(model.raw_boundaries.len(), 2);
        let dir = temporary_dir();
        file.save(&dir, &request).unwrap();
        let mut worker = EvoLearningWorker::spawn(dir.join("logs"), Some(dir.clone()));
        worker.start_session(request);
        let deadline = Instant::now() + Duration::from_secs(5);
        let result = loop {
            if let Ok(result) = worker.try_result() {
                break result;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(matches!(
            result,
            WorkerResult::SessionLoaded { outline: None, .. }
        ));
        worker.join();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cached_origin_confirms_independently_without_sector_observations() {
        let request = SessionRequest {
            epoch: 1,
            key: key(),
            track_name: "Red Bull Ring".into(),
            track_length_m: 4318.0,
        };
        let mut file = NativeSectorFileV1::blank(&request);
        for (fingerprint, origin) in [0.999, 0.0, 0.001].into_iter().enumerate() {
            file.origin_observations.push(OriginObservation {
                start_finish_npos: origin,
                event_fingerprint: fingerprint as u64,
            });
        }
        let model = file.confirmed_model().unwrap();
        assert!(cyclic_progress_distance(model.origin, 0.0) < 0.001);
        assert!(!model.sector_model_confirmed);
        assert!(model.raw_boundaries.is_empty());
    }

    #[test]
    fn worker_retains_session_results_when_result_channel_is_full() {
        let dir = temporary_dir();
        fs::create_dir_all(&dir).unwrap();
        let mut worker = EvoLearningWorker::spawn(dir.join("logs"), None);
        for epoch in 1..=12 {
            worker.start_session(SessionRequest {
                epoch,
                key: key(),
                track_name: "Red Bull Ring".into(),
                track_length_m: 4318.0,
            });
        }
        std::thread::sleep(Duration::from_millis(300));
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut seen = Vec::new();
        while seen.len() < 12 && Instant::now() < deadline {
            if let Ok(WorkerResult::SessionLoaded { epoch, .. }) = worker.try_result() {
                seen.push(epoch);
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        assert_eq!(seen, (1..=12).collect::<Vec<_>>());
        worker.join();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn worker_learns_solo_native_splits_without_an_outline() {
        let dir = temporary_dir();
        let logs = dir.join("logs");
        fs::create_dir_all(&logs).unwrap();
        let log = logs.join("log-native.txt");
        fs::write(&log, b"start\n").unwrap();
        let request = SessionRequest {
            epoch: 1,
            key: EvoTrackKey::new("Test", "GP", 4000.0).unwrap(),
            track_name: "Test".into(),
            track_length_m: 4000.0,
        };
        let mut worker = EvoLearningWorker::spawn(logs, Some(dir.join("cache")));
        worker.start_session(request.clone());
        let deadline = Instant::now() + Duration::from_secs(15);
        while worker.try_result().is_err() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        let send = |seconds: f64, clock: u32, counter: u32, raw: f64| {
            let mut sample = telemetry_sample(seconds, clock, raw, 100.0);
            sample.epoch = 1;
            sample.closed = true;
            sample.native_npos = raw;
            sample.lap_counter = counter;
            sample.last_lap_ms = 40_000;
            sample.track_length_m = 4000.0;
            sample.position = None;
            sample.active_cars = 1;
            sample.in_pit = false;
            sample.lap_valid = true;
            worker.sample(sample);
            std::thread::sleep(Duration::from_millis(1));
        };
        send(0.0, 39_900, 0, 0.0205);
        send(0.1, 0, 1, 0.023);
        for lap in 1..=3u32 {
            for step in 1..400u32 {
                send(
                    0.1 + f64::from(lap - 1) * 40.0 + f64::from(step) * 0.1,
                    step * 100,
                    lap,
                    (0.023 + f64::from(step) / 400.0).rem_euclid(1.0),
                );
            }
            send(0.1 + f64::from(lap) * 40.0, 0, lap + 1, 0.023);
            if lap == 3 {
                worker.invalidate_lap(request.epoch);
            }
            let mut file = OpenOptions::new().append(true).open(&log).unwrap();
            if lap == 1 {
                writeln!(
                    file,
                    "[14:00:01.000] On Split start false end false id 0 splittime 16000"
                )
                .unwrap();
                writeln!(
                    file,
                    "[14:00:02.000] On Split start false end false id 1 splittime 17000"
                )
                .unwrap();
                writeln!(
                    file,
                    "[14:00:03.000] On Split start true end true id 2 splittime 17000"
                )
                .unwrap();
                writeln!(file, "[14:00:03.000] On Split end with all splits, id 2").unwrap();
                writeln!(file, "[14:00:03.000] New lap carId test: 00:50.000").unwrap();
            }
            writeln!(
                file,
                "[{lap:02}:00] On Split start false end false id 0 splittime 12000"
            )
            .unwrap();
            writeln!(
                file,
                "[{lap:02}:01] On Split start false end false id 1 splittime 14000"
            )
            .unwrap();
            writeln!(
                file,
                "[{lap:02}:02] On Split start true end true id 2 splittime 14000"
            )
            .unwrap();
            writeln!(file, "[{lap:02}:02] On Split end with all splits, id 2").unwrap();
            writeln!(file, "[14:{lap:02}:02.000] New lap carId test: 00:40.000").unwrap();
            drop(file);
            loop {
                let saved = NativeSectorFileV1::load(&dir.join("cache"), &request);
                if saved
                    .as_ref()
                    .is_some_and(|f| f.sector_observations.len() >= lap as usize)
                {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "native observation was not stored"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        let file = NativeSectorFileV1::load(&dir.join("cache"), &request).unwrap();
        let model = file
            .confirmed_model()
            .expect("three solo observations confirm");
        assert!(model.sector_model_confirmed);
        assert!((model.starts[1] - 0.3).abs() < 0.002);
        assert!((model.starts[2] - 0.65).abs() < 0.002);
        assert!(!geometry_path(&dir.join("cache"), &request.key).exists());
        let mut official = Vec::new();
        while official.len() < 3 && Instant::now() < deadline {
            match worker.try_result() {
                Ok(WorkerResult::OfficialLap(result)) => official.push(result),
                Ok(_) => {}
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        assert_eq!(
            official
                .iter()
                .map(|result| result.completed_laps)
                .collect::<Vec<_>>(),
            [2, 3, 4]
        );
        worker.join();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn worker_calibrates_a_complete_lap_without_a_sector_log() {
        let dir = temporary_dir();
        let request = SessionRequest {
            epoch: 1,
            key: EvoTrackKey::new("Test", "GP", 4000.0).unwrap(),
            track_name: "Test".into(),
            track_length_m: 4000.0,
        };
        let radius = 4000.0 / std::f64::consts::TAU;
        let mut geometry = GeometryFileV1::blank(&request);
        geometry.active_outline = Some(GeometryOutline {
            name: "Test".into(),
            length: 4000.0,
            x: (0..1000)
                .map(|i| (radius * (i as f64 * std::f64::consts::TAU / 1000.0).cos()) as f32)
                .collect(),
            y: (0..1000)
                .map(|i| (radius * (i as f64 * std::f64::consts::TAU / 1000.0).sin()) as f32)
                .collect(),
            closed: true,
            geometry_revision: 1,
        });
        geometry.outline_valid = true;
        geometry.save(&dir, &request).unwrap();
        let mut worker = EvoLearningWorker::spawn(dir.join("no-logs"), Some(dir.clone()));
        worker.start_session(request.clone());
        let deadline = Instant::now() + Duration::from_secs(10);
        while worker.try_result().is_err() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
        let send = |seconds: f64, clock: u32, counter: u32, raw: f64| {
            let mut sample = telemetry_sample(seconds, clock, raw, 100.0);
            sample.epoch = 1;
            sample.closed = true;
            sample.native_npos = raw;
            sample.lap_counter = counter;
            sample.last_lap_ms = 40_000;
            sample.track_length_m = 4000.0;
            sample.active_cars = 1;
            sample.in_pit = false;
            sample.lap_valid = true;
            let angle = (raw + 0.19) * std::f64::consts::TAU;
            sample.position = Some(((radius * angle.cos()) as f32, (radius * angle.sin()) as f32));
            worker.sample(sample);
            std::thread::sleep(Duration::from_millis(1));
        };
        send(0.0, 39_900, 0, 0.0205);
        send(0.1, 0, 1, 0.023);
        for step in 1..400u32 {
            send(
                0.1 + f64::from(step) * 0.1,
                step * 100,
                1,
                (0.023 + f64::from(step) / 400.0).rem_euclid(1.0),
            );
        }
        send(40.1, 0, 2, 0.023);
        let map = loop {
            match worker.try_result() {
                Ok(WorkerResult::MappingUpdated { map, .. }) => break map,
                _ => {
                    assert!(Instant::now() < deadline, "calibration result timed out");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        };
        assert!((map.raw_npos_knots[0] - 0.19).abs() < 0.002);
        let saved = GeometryFileV1::load_or_migrate(&dir, &request).unwrap();
        assert_eq!(saved.calibration_runs.len(), 1);
        assert!(saved.native_to_outline.is_some());
        worker.join();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn track_key_is_stable_and_layout_specific() {
        let a = key();
        assert_eq!(
            a.hash(),
            EvoTrackKey::new(" red  bull ring ", "gp", 4318.2)
                .unwrap()
                .hash()
        );
        assert_ne!(
            a.hash(),
            EvoTrackKey::new("Red Bull Ring", "National", 4318.0)
                .unwrap()
                .hash()
        );
        assert_ne!(
            a.hash(),
            EvoTrackKey::new("Red Bull Ring", "GP", 4324.0)
                .unwrap()
                .hash()
        );
    }

    #[test]
    fn open_clock_reset_requires_matching_log_completion() {
        let dir = temporary_dir();
        let logs = dir.join("logs");
        fs::create_dir_all(&logs).unwrap();
        let log = logs.join("log-open.txt");
        fs::write(&log, b"start\n").unwrap();
        let key = EvoTrackKey::new("Nordschleife", "Touristenfahrten", 1000.0).unwrap();
        let request = SessionRequest {
            epoch: 1,
            key,
            track_name: "Nordschleife".into(),
            track_length_m: 1000.0,
        };
        let mut worker = EvoLearningWorker::spawn(logs, Some(dir.join("cache")));
        worker.start_session(request);
        let wait_result = |worker: &EvoLearningWorker| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Ok(result) = worker.try_result() {
                    return Some(result);
                }
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        assert!(matches!(
            wait_result(&worker),
            Some(WorkerResult::SessionLoaded { .. })
        ));
        let track = Track {
            name: "Nordschleife".into(),
            length: 1000.0,
            closed: false,
            x: (0..1000).map(|i| i as f32 * 1000.0 / 999.0).collect(),
            y: vec![0.0; 1000],
            sectors: FALLBACK_SECTORS.to_vec(),
            ..Track::default()
        };
        worker
            .open_run(PendingOpenRun {
                epoch: 1,
                source_revision: 0,
                track,
                valid: true,
                lap_ms: 60_000,
            })
            .unwrap();
        std::thread::sleep(Duration::from_millis(1200));
        assert!(matches!(worker.try_result(), Err(TryRecvError::Empty)));
        let mut file = OpenOptions::new().append(true).open(log).unwrap();
        writeln!(file, "12:00:00.000 New lap carId 1: 01:00.000").unwrap();
        assert!(
            matches!(wait_result(&worker), Some(WorkerResult::OpenBootstrap { track, .. }) if !track.closed && track.geometry_revision == 1)
        );
        worker.join();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn diagnostics_file_is_bounded_and_keeps_recent_events() {
        let dir = temporary_dir();
        let mut diagnostics = DiagnosticLog::new(Some(&dir));
        for index in 0..2_000 {
            diagnostics.log(format!("safe event {index:04} {}", "x".repeat(96)));
        }
        let path = dir.join("sector-learning.log");
        let contents = fs::read_to_string(&path).unwrap();
        assert!(fs::metadata(&path).unwrap().len() <= MAX_DIAGNOSTIC_BYTES);
        assert!(contents.contains("safe event 1999"));
        assert!(!contents.contains("safe event 0000"));
        fs::remove_dir_all(dir).unwrap();
    }

    fn temporary_dir() -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("opensimhud-evo-sector-test-{nonce}"))
    }

    fn telemetry_sample(
        seconds: f64,
        lap_clock_ms: u32,
        pct: f64,
        speed_mps: f32,
    ) -> TelemetrySample {
        TelemetrySample {
            epoch: 1,
            native_npos: pct,
            closed: true,
            seconds,
            lap_counter: 1,
            lap_clock_ms,
            last_lap_ms: 0,
            lap_valid: true,
            in_pit: false,
            active_cars: 1,
            speed_mps,
            track_length_m: 4_318.0,
            position: Some(((pct * 4_318.0) as f32, 0.0)),
        }
    }
}
