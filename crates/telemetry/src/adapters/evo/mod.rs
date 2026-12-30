//! Assetto Corsa EVO shared-memory decoding.
//!
//! The physics and graphics page layouts follow the EVO shared-memory guide. Inputs,
//! lap timing, player data, and world positions were checked against 0.9.1 driving captures.

mod geometry_mapping;
pub mod live;
mod logs;
mod native_timing;
pub(crate) mod outline;
pub mod recording;
mod sector_learning;

use crate::adapter::{AdapterEvent, GameAdapter};
use crate::adapters::outline::{CandidateHistory, OutlineCandidate, RouteTopology, SamplingDomain};
use crate::input::{CarInput, EvoTiming, Input, PlayerInput, SessionInput};
use crate::model::{Capabilities, Connection, Flag, Game, SessionKind, Track, Weather};
use outline::ObservedLearner;
use sector_learning::{
    EvoLearningWorker, EvoTrackKey, FALLBACK_SECTORS as EVO_FALLBACK_SECTORS, NativeSectorModel,
    NativeToOutlineMap, PendingOpenRun, SessionRequest, TelemetrySample, WorkerResult,
    default_log_dir, load_native_model,
};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::mpsc::TryRecvError;
use std::time::Instant;

const SLIP_ANGLE_OFFSET: usize = 656;
const NPOS_OFFSET: usize = 1244;

fn session_kind(name: &str) -> SessionKind {
    let name = name.to_ascii_lowercase();
    if name.contains("qualif") {
        SessionKind::Qualifying
    } else if name.contains("race") {
        SessionKind::Race
    } else if name.contains("hotlap") || name.contains("time attack") || name.contains("hot stint")
    {
        SessionKind::Hotlap
    } else {
        SessionKind::Practice
    }
}

fn decode_flag(value: i32) -> Flag {
    // The capture and the published enum ordering agree on green=2 and checkered=8.
    match value {
        1 => Flag::White,
        2 => Flag::Green,
        4 => Flag::Blue,
        5 => Flag::Yellow,
        6 => Flag::Black,
        7 => Flag::Blackwhite,
        8 => Flag::Chequered,
        _ => Flag::None,
    }
}

fn project_to_track(track: &Track, x: f32, y: f32) -> Option<f64> {
    let (index, distance_squared) = track
        .x
        .iter()
        .zip(&track.y)
        .enumerate()
        .map(|(index, (&tx, &ty))| {
            let dx = x - tx;
            let dy = y - ty;
            (index, dx * dx + dy * dy)
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))?;
    // Keep the display projection behavior unchanged; the learner uses the segment projection
    // below for sub-bin boundary interpolation and a tighter distance threshold.
    let divisor = if track.closed {
        track.x.len()
    } else {
        track.x.len().saturating_sub(1)
    };
    (distance_squared < 100.0 * 100.0 && divisor > 0).then_some(index as f64 / divisor as f64)
}

fn signed_progress_delta(from: f64, to: f64) -> f64 {
    (to - from + 0.5).rem_euclid(1.0) - 0.5
}

#[cfg(test)]
fn project_to_track_quality(
    track: &Track,
    x: f32,
    y: f32,
    previous_pct: Option<f64>,
    maximum_progress_delta: f64,
) -> Option<(f64, f64)> {
    if track.x.len() < 3 || track.x.len() != track.y.len() {
        return None;
    }
    let n = track.x.len();
    let count = if track.closed { n } else { n - 1 };
    let mut best: Option<(f64, f64)> = None;
    for index in 0..count {
        let next = (index + 1) % n;
        let (ax, ay) = (track.x[index], track.y[index]);
        let (bx, by) = (track.x[next], track.y[next]);
        let (dx, dy) = (bx - ax, by - ay);
        let length_squared = dx * dx + dy * dy;
        if !length_squared.is_finite() || length_squared <= f32::EPSILON {
            continue;
        }
        let along = (((x - ax) * dx + (y - ay) * dy) / length_squared).clamp(0.0, 1.0);
        let px = ax + along * dx;
        let py = ay + along * dy;
        let distance_squared = (x - px).powi(2) + (y - py).powi(2);
        let pct = (index as f64 + f64::from(along)) / count as f64;
        if previous_pct.is_some_and(|previous| {
            (if track.closed {
                signed_progress_delta(previous, pct)
            } else {
                pct - previous
            })
            .abs()
                > maximum_progress_delta
        }) {
            continue;
        }
        if best.is_none_or(|(_, distance)| (distance_squared as f64) < distance) {
            best = Some((pct, f64::from(distance_squared)));
        }
    }
    let (pct, distance_squared) = best?;
    (distance_squared < 100.0 * 100.0).then_some((pct, distance_squared.sqrt()))
}

fn sector_at(pct: f64, starts: &[f64]) -> usize {
    if !pct.is_finite() {
        return 0;
    }
    let pct = pct.clamp(0.0, 1.0);
    starts
        .partition_point(|start| *start <= pct)
        .saturating_sub(1)
        .min(starts.len() - 1)
}

/// Live EVO integration. Unpublished per-car timing and identity are intentionally not inferred.
pub struct Evo {
    pages: Option<live::Pages>,
    input: Input,
    started: Instant,
    last_packet: Option<i32>,
    last_change: f64,
    last_open: f64,
    connected: bool,
    /// Wall-clock start of the current pause, and the total paused time before it. The
    /// adapter's clock excludes paused time so a pause does not look like a telemetry gap.
    pause_started: Option<f64>,
    paused_total: f64,
    learner: ObservedLearner,
    outline_history: CandidateHistory,
    pending_outline: Option<(EvoTrackKey, Track, bool)>,
    pending_candidate: Option<(u64, u32, OutlineCandidate)>,
    pending_open: Option<PendingOpenRun>,
    track_cache: Option<PathBuf>,
    live_learning: bool,
    selected_active: bool,
    track_key: Option<EvoTrackKey>,
    track_name: String,
    track_configuration: String,
    session_name: String,
    session_kind: SessionKind,
    session_epoch: u64,
    session_started: bool,
    selection_open: bool,
    active_sectors: Vec<f64>,
    native_model: Option<NativeSectorModel>,
    pending_native_model: Option<NativeSectorModel>,
    pending_official_laps: VecDeque<crate::input::OfficialLapResult>,
    native_map: Option<NativeToOutlineMap>,
    reverse_progress: f64,
    outline_sample_at: f64,
    outline_started: bool,
    outline_outlap: bool,
    outline_uncounted_reset: Option<f64>,
    outline_last_pit: bool,
    outline_all_solo: bool,
    open_route: bool,
    last_open_clock: i32,
    last_open_completed: i32,
    outline_previous_sample: Option<(f64, i32, f32, f32)>,
    outline_previous_packet: Option<i32>,
    outline_stalled_seconds: f64,
    outline_stationary_seconds: f64,
    worker: Option<EvoLearningWorker>,
    retired_workers: Vec<EvoLearningWorker>,
    last_worker_sample: f64,
    last_laps: Option<u32>,
    last_native_npos: Option<f64>,
    last_native_time: Option<f64>,
    last_native_world: Option<(f32, f32)>,
    native_basis_epoch: u64,
    native_interrupted: bool,
}

impl Default for Evo {
    fn default() -> Self {
        Self::new(None)
    }
}

impl Evo {
    pub fn new(track_cache: Option<PathBuf>) -> Self {
        Self::build(track_cache, false, false)
    }

    /// Create the live-only adapter. Replay and preview paths use `new` and never inspect EVO
    /// logs or touch the user's persistent cache.
    pub fn new_live(track_cache: Option<PathBuf>) -> Self {
        Self::build(track_cache, cfg!(windows), true)
    }

    /// A live source used for auto-detection; it must be selected before it starts background I/O.
    pub fn new_monitor(track_cache: Option<PathBuf>) -> Self {
        Self::build(track_cache, cfg!(windows), false)
    }

    fn build(track_cache: Option<PathBuf>, live_learning: bool, selected_active: bool) -> Self {
        Self {
            pages: None,
            input: Input {
                t: 0.0,
                track: Track {
                    sectors: EVO_FALLBACK_SECTORS.to_vec(),
                    ..Track::default()
                },
                session: SessionInput {
                    generation: 0,
                    kind: SessionKind::Practice,
                    name: String::new(),
                    duration: 0.0,
                    elapsed: 0.0,
                    time_remaining: None,
                    lap_remaining: None,
                    current_lap: None,
                    fixed_total_laps: None,
                    flag: Flag::None,
                    yellow_sector: 0,
                    pit_window: None,
                    mandatory_stops_left: None,
                    time_of_day: 0.0,
                },
                weather: Weather::default(),
                player: PlayerInput::default(),
                cars: vec![CarInput {
                    is_player: true,
                    ..Default::default()
                }],
                classes: vec![],
            },
            started: Instant::now(),
            last_packet: None,
            last_change: 0.0,
            last_open: -1.0,
            connected: false,
            pause_started: None,
            paused_total: 0.0,
            learner: ObservedLearner::new(),
            outline_history: CandidateHistory::default(),
            pending_outline: None,
            pending_candidate: None,
            pending_open: None,
            track_cache,
            live_learning,
            selected_active,
            track_key: None,
            track_name: String::new(),
            track_configuration: String::new(),
            session_name: String::new(),
            session_kind: SessionKind::Practice,
            session_epoch: 0,
            session_started: false,
            selection_open: false,
            active_sectors: EVO_FALLBACK_SECTORS.to_vec(),
            native_model: None,
            pending_native_model: None,
            pending_official_laps: VecDeque::new(),
            native_map: None,
            reverse_progress: 0.0,
            outline_sample_at: -1.0,
            outline_started: false,
            outline_outlap: false,
            outline_uncounted_reset: None,
            outline_last_pit: false,
            outline_all_solo: true,
            open_route: false,
            last_open_clock: 0,
            last_open_completed: 0,
            outline_previous_sample: None,
            outline_previous_packet: None,
            outline_stalled_seconds: 0.0,
            outline_stationary_seconds: 0.0,
            worker: None,
            retired_workers: Vec::new(),
            last_worker_sample: -1.0,
            last_laps: None,
            last_native_npos: None,
            last_native_time: None,
            last_native_world: None,
            native_basis_epoch: 0,
            native_interrupted: false,
        }
    }

    fn ensure_worker(&mut self) -> bool {
        self.reap_retired_workers();
        if self
            .worker
            .as_ref()
            .is_some_and(EvoLearningWorker::is_finished)
            && let Some(mut worker) = self.worker.take()
        {
            worker.join();
            self.retired_workers.push(worker);
            self.pending_outline = None;
            self.pending_candidate = None;
            self.pending_open = None;
            self.learner.reject_current_lap();
        }
        if self.worker.is_some() {
            return false;
        }
        self.worker = Some(EvoLearningWorker::spawn(
            default_log_dir(),
            self.track_cache.clone(),
        ));
        self.last_worker_sample = -1.0;
        true
    }

    fn stop_worker(&mut self) {
        self.pending_outline = None;
        self.pending_candidate = None;
        self.pending_open = None;
        self.learner.reject_current_lap();
        if let Some(mut worker) = self.worker.take() {
            worker.stop();
            self.retired_workers.push(worker);
        }
        self.reap_retired_workers();
    }

    fn reap_retired_workers(&mut self) {
        let mut index = 0;
        while index < self.retired_workers.len() {
            if self.retired_workers[index].is_finished() {
                let mut worker = self.retired_workers.remove(index);
                worker.join();
            } else {
                index += 1;
            }
        }
    }

    fn start_worker_session(&self, key: EvoTrackKey, track_length_m: f64) {
        if let Some(worker) = &self.worker {
            worker.start_session(SessionRequest {
                epoch: self.session_epoch,
                key,
                track_name: self.track_name.clone(),
                track_length_m,
            });
        }
    }

    fn apply_worker_results(&mut self) {
        loop {
            let result = self.worker.as_ref().map(EvoLearningWorker::try_result);
            match result {
                Some(Ok(WorkerResult::SessionLoaded {
                    epoch,
                    outline,
                    native_to_outline,
                    native_model,
                })) if epoch == self.session_epoch => {
                    if !self.open_route {
                        self.native_map = native_to_outline;
                    }
                    if !self.open_route
                        && self.native_model.is_none()
                        && let Some(model) = native_model
                    {
                        self.adopt_native_model(model);
                    }
                    if (self.selection_open || self.input.track.x.is_empty())
                        && let Some((track, valid)) = outline
                        && (self.input.track.x.is_empty()
                            || track.geometry_revision > self.input.track.geometry_revision
                            || (track.geometry_revision == self.input.track.geometry_revision
                                && track.x == self.input.track.x
                                && track.y == self.input.track.y))
                    {
                        self.learner.adopt(&track, valid);
                        self.input.track.geometry_revision = track.geometry_revision.max(1);
                        self.input.track.x = track.x;
                        self.input.track.y = track.y;
                        self.input.track.sectors = self.active_sectors.to_vec();
                    }
                    self.refresh_geometry_markers();
                }
                Some(Ok(WorkerResult::SessionLoaded { .. })) => {}
                Some(Ok(WorkerResult::NativeModel { epoch, model }))
                    if epoch == self.session_epoch && !self.open_route =>
                {
                    self.pending_native_model =
                        (self.native_model.as_ref() != Some(&model)).then_some(model);
                }
                Some(Ok(WorkerResult::NativeModel { .. })) => {}
                Some(Ok(WorkerResult::MappingUpdated {
                    epoch,
                    revision,
                    map,
                })) if epoch == self.session_epoch
                    && revision == self.input.track.geometry_revision =>
                {
                    self.native_map = Some(map);
                    self.refresh_geometry_markers();
                }
                Some(Ok(WorkerResult::MappingUpdated { .. })) => {}
                Some(Ok(WorkerResult::OfficialLap(result)))
                    if result.epoch == self.session_epoch =>
                {
                    if self.pending_official_laps.len() < 16 {
                        self.pending_official_laps.push_back(result);
                    } else {
                        eprintln!("EVO official lap result queue overflow");
                    }
                }
                Some(Ok(WorkerResult::OfficialLap(_))) => {}
                Some(Ok(WorkerResult::OpenBootstrap {
                    epoch,
                    source_revision,
                    track,
                    valid,
                })) if epoch == self.session_epoch
                    && source_revision == self.input.track.geometry_revision
                    && (self.input.track.x.is_empty()
                        || (!self.learner.outline_valid && valid)) =>
                {
                    self.learner.adopt(&track, valid);
                    self.input.track = track;
                    self.active_sectors = if self.open_route {
                        vec![0.0]
                    } else {
                        EVO_FALLBACK_SECTORS.to_vec()
                    };
                    self.input.track.sectors.clone_from(&self.active_sectors);
                }
                Some(Ok(WorkerResult::OpenBootstrap { .. })) => {}
                Some(Err(TryRecvError::Empty | TryRecvError::Disconnected)) | None => break,
            }
        }
    }

    fn refresh_geometry_markers(&mut self) {
        if self.open_route {
            self.input.track.geometry_sector_starts = None;
            return;
        }
        let markers = self
            .native_model
            .as_ref()
            .filter(|model| model.sector_model_confirmed)
            .zip(
                self.native_map
                    .as_ref()
                    .filter(|map| map.geometry_revision == self.input.track.geometry_revision),
            )
            .and_then(|(model, map)| {
                std::iter::once(model.origin)
                    .chain(model.raw_boundaries.iter().copied())
                    .map(|raw| geometry_mapping::query(map, raw))
                    .collect::<Option<Vec<_>>>()
            })
            .unwrap_or_default();
        self.input.track.geometry_sector_starts = Some(markers);
    }

    fn publish_pending_official(&mut self, now: f64) -> bool {
        let Some(result) = self.pending_official_laps.pop_front() else {
            return false;
        };
        self.input.t = now.max(self.input.t + 0.000_001);
        self.input.player.correction_only = true;
        self.input.player.official_lap = Some(result);
        true
    }

    fn flush_outline_messages(&mut self) {
        let Some(worker) = &self.worker else {
            return;
        };
        if let Some((key, track, valid)) = self.pending_outline.take()
            && let Err(pending) = worker.save_outline(key, track, valid)
        {
            self.pending_outline = Some(*pending);
            return;
        }
        if let Some((epoch, revision, candidate)) = self.pending_candidate.take()
            && let Err(candidate) = worker.outline_candidate(epoch, revision, candidate)
        {
            self.pending_candidate = Some((epoch, revision, candidate));
        }
        if let Some(run) = self.pending_open.take()
            && let Err(run) = worker.open_run(run)
        {
            self.pending_open = Some(*run);
        }
    }

    /// Adopt a cached model that arrived after the session started. The timing basis changes,
    /// so core discards the partial lap measured without it.
    fn adopt_native_model(&mut self, model: NativeSectorModel) {
        if model.sector_model_confirmed {
            self.active_sectors.clone_from(&model.starts);
            self.input.track.sectors.clone_from(&self.active_sectors);
        }
        self.native_model = Some(model);
        self.native_basis_epoch = self.native_basis_epoch.wrapping_add(1);
    }

    /// The player's timing phase: native progress measured from the confirmed start line.
    fn player_phase(&self, native_npos: f64) -> f64 {
        if self.open_route {
            return native_npos;
        }
        self.native_model.as_ref().map_or(native_npos, |model| {
            if native_npos == 1.0 && model.origin == 0.0 {
                1.0
            } else {
                (native_npos - model.origin).rem_euclid(1.0)
            }
        })
    }

    /// Opponents are only known by world position, which projects onto the measured outline.
    /// The player's `pct` is the timing phase, so convert outline fractions into that phase
    /// to keep every car in one coordinate for ranking, gaps and the flat map. The fitted
    /// native-to-outline map does this exactly; without it, the player's own projection gives
    /// the local offset between the two.
    fn outline_to_phase(
        &self,
        player_phase: f64,
        player_world: Option<(f32, f32)>,
    ) -> impl Fn(f64) -> f64 + use<> {
        let exact = self
            .native_map
            .as_ref()
            .filter(|map| {
                !self.open_route && map.geometry_revision == self.input.track.geometry_revision
            })
            .cloned();
        let origin = self.native_model.as_ref().map_or(0.0, |model| model.origin);
        let offset = player_world
            .and_then(|(x, z)| project_to_track(&self.input.track, x, z))
            .map(|outline| {
                if self.open_route {
                    player_phase - outline
                } else {
                    signed_progress_delta(outline, player_phase)
                }
            });
        let open = self.open_route;
        move |outline_pct| {
            if let Some(raw) = exact
                .as_ref()
                .and_then(|map| geometry_mapping::inverse_query(map, outline_pct))
            {
                return (raw - origin).rem_euclid(1.0);
            }
            match offset {
                Some(offset) if open => (outline_pct + offset).clamp(0.0, 1.0),
                Some(offset) => (outline_pct + offset).rem_euclid(1.0),
                None => outline_pct,
            }
        }
    }

    fn break_native_continuity(&mut self) {
        if !self.native_interrupted {
            self.learner.reject_current_lap();
            if let Some(worker) = &self.worker {
                worker.invalidate_lap(self.session_epoch);
            }
            self.native_interrupted = true;
        }
        self.last_native_npos = None;
        self.last_native_time = None;
        self.last_native_world = None;
        self.outline_previous_sample = None;
        self.outline_previous_packet = None;
        self.reverse_progress = 0.0;
    }

    fn apply(&mut self, now: f64, p: Physics, g: Graphics, s: Static) -> bool {
        let Some(native_npos) = g.normalized_lap_position.map(f64::from) else {
            self.break_native_continuity();
            return false;
        };
        self.native_interrupted = false;
        self.input.player.correction_only = false;
        self.input.player.official_lap = None;
        self.input.t = now;
        let laps = g.total_lap_count.max(0) as u32;
        let kind = session_kind(&s.session_name);
        let key = EvoTrackKey::new(&s.track, &s.configuration, f64::from(s.track_length));
        let track_changed = self.track_name != s.track
            || self.track_configuration != s.configuration
            || self.track_key != key;
        let lap_counter_reset = self.last_laps.is_some_and(|previous| laps < previous);
        let new_session = !self.session_started
            || track_changed
            || self.session_name != s.session_name
            || self.session_kind != kind
            || lap_counter_reset;

        if new_session {
            let next_model = if track_changed {
                None
            } else {
                self.pending_native_model.take()
            };
            self.pending_outline = None;
            self.pending_candidate = None;
            self.pending_open = None;
            let mut previous_outline = (!track_changed && !self.input.track.x.is_empty())
                .then(|| (self.input.track.clone(), self.learner.outline_valid));
            if !self.live_learning
                && let Some((track, true)) = previous_outline.as_mut()
                && let Some(key) = &self.track_key
            {
                let reference = OutlineCandidate {
                    track_key: format!("{:016x}", key.hash()),
                    topology: if track.closed {
                        RouteTopology::Closed
                    } else {
                        RouteTopology::Open
                    },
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
                if track.geometry_revision < u32::MAX - 1
                    && let Some(selected) = self
                        .outline_history
                        .select(&reference, self.outline_history.session_count() == 1)
                {
                    track.x = selected.points.iter().map(|point| point.0).collect();
                    track.y = selected.points.iter().map(|point| point.1).collect();
                    track.geometry_revision = track.geometry_revision.saturating_add(1);
                }
            }
            if track_changed {
                self.outline_history = CandidateHistory::default();
            }
            self.session_epoch = self.session_epoch.wrapping_add(1);
            self.native_model = None;
            self.native_basis_epoch = self.native_basis_epoch.wrapping_add(1);
            self.last_native_time = None;
            self.last_native_world = None;
            self.pending_native_model = None;
            self.pending_official_laps.clear();
            self.native_map = None;
            self.session_started = true;
            self.track_key.clone_from(&key);
            self.track_name.clone_from(&s.track);
            self.track_configuration.clone_from(&s.configuration);
            self.session_name.clone_from(&s.session_name);
            self.session_kind = kind;
            let configuration = s.configuration.to_ascii_lowercase();
            self.open_route =
                configuration.contains("touristenfahrten") || configuration.contains("tourist");
            // A live session's worker reads the cached model off this thread and reports it
            // with `SessionLoaded`; only worker-less sources read it here.
            let worker_loads = self.live_learning && self.selected_active && key.is_some();
            self.native_model = if self.open_route {
                None
            } else {
                next_model.or_else(|| {
                    if worker_loads {
                        return None;
                    }
                    let root = self.track_cache.as_ref()?;
                    let request = SessionRequest {
                        epoch: self.session_epoch,
                        key: key.clone()?,
                        track_name: s.track.clone(),
                        track_length_m: f64::from(s.track_length),
                    };
                    load_native_model(root, &request)
                })
            };
            self.active_sectors = if self.open_route {
                vec![0.0]
            } else {
                self.native_model
                    .as_ref()
                    .filter(|model| model.sector_model_confirmed)
                    .map_or_else(
                        || EVO_FALLBACK_SECTORS.to_vec(),
                        |model| model.starts.clone(),
                    )
            };
            self.selection_open = laps == 0 && g.lap_time_ms <= 1_000;
            self.learner = ObservedLearner::new();
            self.last_laps = None;
            self.last_native_npos = None;
            self.reverse_progress = 0.0;
            self.outline_sample_at = -1.0;
            self.outline_started = g.lap_time_ms <= 1_000 && !g.is_in_pit_lane;
            self.outline_outlap = g.is_in_pit_lane;
            self.outline_uncounted_reset = None;
            self.outline_last_pit = g.is_in_pit_lane;
            self.outline_all_solo = g.active_cars == 1;
            self.last_open_clock = g.lap_time_ms;
            self.last_open_completed = g.last_lap_time_ms;
            self.outline_previous_sample = None;
            self.outline_previous_packet = None;
            self.outline_stalled_seconds = 0.0;
            self.outline_stationary_seconds = 0.0;
            self.input.track = Track {
                name: s.track.clone(),
                length: f64::from(s.track_length),
                sectors: self.active_sectors.to_vec(),
                geometry_sector_starts: if self.open_route {
                    None
                } else {
                    Some(Vec::new())
                },
                closed: !self.open_route,
                ..Track::default()
            };
            if let Some((track, valid)) = previous_outline {
                self.learner.adopt(&track, valid);
                self.input.track = track;
            }
            self.input.track.sectors.clone_from(&self.active_sectors);
            self.input.track.geometry_sector_starts = if self.open_route {
                None
            } else {
                Some(Vec::new())
            };
            self.input.session.generation = self.session_epoch;
            if self.live_learning && self.selected_active {
                if let Some(key) = key.as_ref() {
                    self.ensure_worker();
                    self.start_worker_session(key.clone(), f64::from(s.track_length));
                } else {
                    self.stop_worker();
                }
            }
        } else if self.selection_open && (laps > 0 || g.lap_time_ms > 1_000) {
            self.selection_open = false;
        }
        if !new_session
            && self.live_learning
            && self.selected_active
            && let Some(key) = key.as_ref()
            && self.ensure_worker()
        {
            self.start_worker_session(key.clone(), f64::from(s.track_length));
        }
        self.input.track.length = s.track_length as f64;
        self.input.track.timing_progress = true;
        self.input.session.generation = self.session_epoch;
        self.input.session.kind = kind;
        // The session lap follows the leader in races; total_lap_count follows the player.
        self.input.session.current_lap = if kind == SessionKind::Race {
            (g.current_session_lap > 0 && g.total_lap_count >= 0).then_some(laps.saturating_add(1))
        } else if kind == SessionKind::Practice {
            (g.total_lap_count >= 0).then_some(laps.saturating_add(1))
        } else {
            u32::try_from(g.current_session_lap)
                .ok()
                .filter(|lap| *lap > 0)
        };
        // Recorded lap-limited races report a positive target; timed races report zero.
        self.input.session.fixed_total_laps = (kind == SessionKind::Race)
            .then(|| {
                u32::try_from(g.total_session_laps)
                    .ok()
                    .filter(|laps| *laps > 0)
            })
            .flatten();
        self.input.session.name.clone_from(&s.session_name);
        self.apply_worker_results();
        let [x, _, z] = g.car_coordinates[0];
        let player_located = g.active_cars > 0
            && [x, z].into_iter().all(f32::is_finite)
            && x.abs() < 100_000.0
            && z.abs() < 100_000.0;
        let world_jump = self
            .last_native_world
            .zip(player_located.then_some((x, z)))
            .zip(self.last_native_time)
            .is_some_and(|((old, new), time)| {
                let distance = f64::from((new.0 - old.0).hypot(new.1 - old.1));
                let dt = (now - time).max(0.0);
                !distance.is_finite()
                    || distance > 100.0
                    || distance
                        > (3.0 * f64::from(p.speed_kmh.max(0.0) / 3.6) * dt + 15.0).max(30.0)
            });
        if world_jump {
            self.break_native_continuity();
        }
        self.flush_outline_messages();
        self.input.session.time_remaining =
            (g.session_time_left_ms >= 0).then_some(g.session_time_left_ms as f64 / 1000.0);
        self.input.session.flag = decode_flag(g.flag);
        self.input.session.time_of_day = if (0..24).contains(&g.time_of_day[0])
            && (0..60).contains(&g.time_of_day[1])
            && (0..60).contains(&g.time_of_day[2])
        {
            g.time_of_day[0] as f64 * 3600.0
                + g.time_of_day[1] as f64 * 60.0
                + g.time_of_day[2] as f64
        } else {
            0.0
        };
        self.input.player.throttle = p.throttle;
        self.input.player.brake = p.brake;
        self.input.player.gear = (p.gear - 1) as i8;
        self.input.player.rpm = p.rpm as f32;
        self.input.player.max_rpm = p.max_rpm as f32;
        // EVO's 0.9.1 captures confirm redline, but not a distinct shift point.
        self.input.player.shift_rpm = 0.0;
        self.input.player.speed = p.speed_kmh;
        self.input.player.steer = g.steering;
        self.input.player.slip_angles_deg = p.slip_angles_deg;
        self.input.player.clutch = g.clutch;
        self.input.player.tc_active = p.tc > 0.0 || p.tc_in_action != 0;
        self.input.player.abs_active = p.abs > 0.0 || p.abs_in_action != 0;
        self.input.player.lap_time = g.lap_time_ms.max(0) as f64 / 1000.0;
        self.input.player.best_lap = g.best_lap_time_ms.max(0) as f64 / 1000.0;
        self.input.player.lap_valid = g.is_valid_lap;
        self.input.player.tc = g.electronics.tc.max(0) as u8;
        self.input.player.tc2 = g.electronics.tc_cut.max(0) as u8;
        self.input.player.abs = g.electronics.abs.max(0) as u8;
        self.input.player.bb = if g.electronics.brake_bias > 0.0 {
            g.electronics.brake_bias * 100.0
        } else {
            0.0
        };
        self.input.player.map = if g.electronics.engine_map >= 0 {
            g.electronics.engine_map.saturating_add(1) as u8
        } else {
            0
        };
        self.input.player.fuel = g.fuel_liters;
        self.input.player.fuel_capacity = g.fuel_capacity;
        self.input.player.fuel_per_lap = g.fuel_per_lap;
        self.input.player.fuel_laps_left = g.fuel_laps_left;
        self.input.player.tyres = g
            .tyres
            .iter()
            .enumerate()
            .map(|(index, raw)| {
                let (inner, outer) = if index % 2 == 0 {
                    (raw.temp_right, raw.temp_left)
                } else {
                    (raw.temp_left, raw.temp_right)
                };
                crate::model::Tyre {
                    name: ["FL", "FR", "RL", "RR"][index].into(),
                    pressure: raw.pressure,
                    core: raw.core,
                    i: Some(inner),
                    m: Some(raw.temp_center),
                    o: Some(outer),
                    wear: None,
                    brake: raw.brake,
                    compound: raw.compound.clone(),
                }
            })
            .collect();

        if self.open_route
            && !new_session
            && self.last_laps == Some(laps)
            && self.last_open_clock > 5_000
            && (0..=1_000).contains(&g.lap_time_ms)
        {
            let [x, _, z] = g.car_coordinates[0];
            if !self.open_route || !g.is_in_pit_lane {
                self.learner.sample_observed_path(
                    (g.active_cars > 0).then_some((x, z)),
                    !g.is_in_pit_lane && !self.outline_outlap && self.outline_started,
                    g.is_valid_lap,
                );
            }
            let fresh_timing = g.last_lap_time_ms > 0
                && g.last_lap_time_ms != self.last_open_completed
                && g.last_lap_time_ms.abs_diff(self.last_open_clock) <= 500;
            let run = self.learner.finish_pending_open(f64::from(s.track_length));
            if fresh_timing
                && self.outline_all_solo
                && let Some(((x, y), valid)) = run
                && self.worker.is_some()
            {
                let mut track = self.input.track.clone();
                track.x = x;
                track.y = y;
                track.closed = false;
                self.pending_open = Some(PendingOpenRun {
                    epoch: self.session_epoch,
                    source_revision: self.input.track.geometry_revision,
                    track,
                    valid,
                    lap_ms: g.last_lap_time_ms as u32,
                });
                self.flush_outline_messages();
            }
            // On Touristenfahrten the timer also resets at the route entrance,
            // several seconds after leaving the pit lane, without a new lap time.
            self.outline_started = !g.is_in_pit_lane;
            self.outline_outlap = g.is_in_pit_lane;
            self.outline_all_solo = g.active_cars == 1;
            self.outline_sample_at = -1.0;
            self.outline_previous_sample = None;
            self.outline_previous_packet = None;
            self.outline_stalled_seconds = 0.0;
            self.outline_stationary_seconds = 0.0;
            self.reverse_progress = 0.0;
        }
        if !self.open_route
            && self.outline_outlap
            && !g.is_in_pit_lane
            && self.last_laps == Some(laps)
            && self.last_open_clock > g.lap_time_ms + 1_000
        {
            self.learner.reset_capture();
            self.outline_started = true;
            self.outline_outlap = false;
            self.outline_uncounted_reset = Some(now);
            self.outline_sample_at = -1.0;
            self.outline_previous_sample = None;
            self.outline_previous_packet = None;
            self.outline_stalled_seconds = 0.0;
            self.outline_stationary_seconds = 0.0;
            self.reverse_progress = 0.0;
            self.outline_all_solo = g.active_cars == 1;
        }
        if let Some(previous) = self.last_laps {
            if laps > previous
                && self
                    .outline_uncounted_reset
                    .is_some_and(|at| now - at <= 3.0)
            {
                self.outline_uncounted_reset = None;
            } else if laps > previous {
                self.outline_uncounted_reset = None;
                if self.outline_previous_packet == Some(p.packet) {
                    self.learner.reject_current_lap();
                }
                let [x, _, z] = g.car_coordinates[0];
                if !self.open_route || !g.is_in_pit_lane {
                    self.learner.sample_observed_path(
                        (g.active_cars > 0).then_some((x, z)),
                        !g.is_in_pit_lane && !self.outline_outlap && self.outline_started,
                        g.is_valid_lap,
                    );
                }
                if g.last_lap_time_ms <= 0 {
                    self.learner.reject_current_lap();
                }
                let built = if self.open_route {
                    self.learner.lap_done_open(f64::from(s.track_length))
                } else {
                    self.learner.lap_done_normalized(f64::from(s.track_length))
                };
                let candidate = self.learner.take_candidate().and_then(|(x, y)| {
                    self.track_key.as_ref().map(|key| OutlineCandidate {
                        track_key: format!("{:016x}", key.hash()),
                        topology: if self.open_route {
                            RouteTopology::Open
                        } else {
                            RouteTopology::Closed
                        },
                        domain: SamplingDomain::MeasuredDistance,
                        valid: true,
                        session_id: self.session_epoch,
                        points: x.into_iter().zip(y).collect(),
                    })
                });
                if !self.live_learning
                    && let Some(candidate) = &candidate
                {
                    self.outline_history.observe(candidate.clone());
                }
                if built && let Some((x, y)) = self.learner.outline.clone() {
                    if !self.input.track.x.is_empty()
                        && let Some(worker) = &self.worker
                    {
                        worker.invalidate_lap(self.session_epoch);
                    }
                    if self.input.track.x != x || self.input.track.y != y {
                        self.input.track.geometry_revision =
                            self.input.track.geometry_revision.saturating_add(1);
                    }
                    self.input.track.x = x;
                    self.input.track.y = y;
                    self.input.track.sectors = self.active_sectors.to_vec();
                    if self.worker.is_some()
                        && let Some(key) = &self.track_key
                    {
                        self.pending_outline = Some((
                            key.clone(),
                            self.input.track.clone(),
                            self.learner.outline_valid,
                        ));
                    }
                }
                if let Some(candidate) = candidate
                    && self.worker.is_some()
                {
                    self.pending_candidate = Some((
                        self.session_epoch,
                        self.input.track.geometry_revision,
                        candidate,
                    ));
                }
                self.flush_outline_messages();
                self.reverse_progress = 0.0;
                self.outline_started = g.last_lap_time_ms > 0 && !g.is_in_pit_lane;
                self.outline_outlap = g.is_in_pit_lane;
                self.outline_all_solo = g.active_cars == 1;
                self.outline_sample_at = -1.0;
                self.outline_previous_sample = None;
                self.outline_previous_packet = None;
                self.outline_stalled_seconds = 0.0;
                self.outline_stationary_seconds = 0.0;
            } else if laps < previous {
                self.learner = ObservedLearner::new();
            }
        }
        let phase = self.player_phase(native_npos);
        let outline_to_phase = self.outline_to_phase(phase, player_located.then_some((x, z)));
        let count = usize::from(g.active_cars).max(1);
        self.input.cars.clear();
        for slot in 0..count {
            let [raw_x, _, raw_z] = g.car_coordinates[slot];
            let located = slot < usize::from(g.active_cars)
                && [raw_x, raw_z].into_iter().all(f32::is_finite)
                && raw_x.abs() < 100_000.0
                && raw_z.abs() < 100_000.0;
            let (x, z) = if located { (raw_x, raw_z) } else { (0.0, 0.0) };
            let is_player = slot == 0;
            let pct = if is_player {
                phase
            } else if located {
                project_to_track(&self.input.track, x, z).map_or(0.0, &outline_to_phase)
            } else {
                0.0
            };
            self.input.cars.push(CarInput {
                idx: slot,
                id: slot as u32 + 1,
                is_player,
                model: if is_player {
                    g.car_model.clone()
                } else {
                    String::new()
                },
                x,
                y: z,
                pct,
                heading: if is_player {
                    p.heading + std::f32::consts::FRAC_PI_2
                } else {
                    0.0
                },
                speed: if is_player { p.speed_kmh / 3.6 } else { 0.0 },
                laps: if is_player { laps } else { 0 },
                position: if is_player && g.current_position < g.total_drivers {
                    Some(g.current_position + 1)
                } else {
                    None
                },
                located,
                in_pit: is_player && g.is_in_pit_lane,
                last_lap: if is_player {
                    g.last_lap_time_ms.max(0) as f64 / 1000.0
                } else {
                    0.0
                },
                ..CarInput::default()
            });
        }
        self.input.player.car = 0;

        let continuous = self
            .last_native_npos
            .zip(self.last_native_time)
            .is_some_and(|(previous, time)| {
                let dt = now - time;
                let delta = if self.open_route {
                    native_npos - previous
                } else {
                    signed_progress_delta(previous, native_npos)
                };
                dt > 0.0
                    && dt <= 0.25
                    && (0.0..=0.025).contains(&delta)
                    && !g.is_in_pit_lane
                    && g.is_valid_lap
            });
        if let Some(previous) = self.last_native_npos {
            let delta = if self.open_route {
                native_npos - previous
            } else {
                signed_progress_delta(previous, native_npos)
            };
            if delta < 0.0 {
                self.reverse_progress -= delta;
            }
            if self.reverse_progress * f64::from(s.track_length) > 2.0 {
                self.learner.reject_current_lap();
            }
        }
        self.last_native_npos = Some(native_npos);
        self.last_native_time = Some(now);
        self.last_native_world = player_located.then_some((x, z));
        if self.open_route && self.outline_last_pit && !g.is_in_pit_lane {
            self.learner.reset_capture();
            self.outline_outlap = false;
            self.outline_started = (0..=1_000).contains(&g.lap_time_ms);
            self.outline_sample_at = -1.0;
            self.outline_previous_sample = None;
            self.outline_previous_packet = None;
            self.outline_stalled_seconds = 0.0;
            self.outline_stationary_seconds = 0.0;
        }
        self.outline_last_pit = g.is_in_pit_lane;
        if g.is_in_pit_lane && !self.open_route {
            self.outline_outlap = true;
            self.learner.reject_current_lap();
        }
        self.outline_all_solo &= g.active_cars == 1;
        if (!self.open_route || (!g.is_in_pit_lane && self.outline_started && g.lap_time_ms > 0))
            && (self.outline_sample_at < 0.0 || now - self.outline_sample_at >= 0.1)
        {
            if self.outline_previous_packet == Some(p.packet) {
                self.learner.reject_current_lap();
            }
            let speed = p.speed_kmh / 3.6;
            if !speed.is_finite() || !(0.0..=120.0).contains(&speed) || !player_located {
                self.learner.reject_current_lap();
            }
            if let Some((previous_time, previous_clock, previous_x, previous_z)) =
                self.outline_previous_sample
            {
                let dt = now - previous_time;
                let distance = (x - previous_x).hypot(z - previous_z);
                if !dt.is_finite()
                    || dt <= 0.0
                    || dt > 0.35
                    || !distance.is_finite()
                    || distance > 100.0
                    || f64::from(distance) > (3.0 * f64::from(speed) * dt + 15.0).max(30.0)
                    || g.lap_time_ms < previous_clock
                {
                    self.learner.reject_current_lap();
                }
                if dt > 0.0 {
                    self.outline_stalled_seconds = if g.lap_time_ms == previous_clock {
                        self.outline_stalled_seconds + dt
                    } else {
                        0.0
                    };
                    self.outline_stationary_seconds = if distance < 0.1 {
                        self.outline_stationary_seconds + dt
                    } else {
                        0.0
                    };
                    if self.outline_stalled_seconds > 0.75 || self.outline_stationary_seconds > 0.75
                    {
                        self.learner.reject_current_lap();
                    }
                }
            }
            self.learner.sample_observed_path(
                player_located.then_some((x, z)),
                !g.is_in_pit_lane && !self.outline_outlap && self.outline_started,
                g.is_valid_lap,
            );
            self.outline_sample_at = now;
            self.outline_previous_sample = Some((now, g.lap_time_ms, x, z));
            self.outline_previous_packet = Some(p.packet);
        }
        self.input.player.sector = sector_at(phase, &self.active_sectors);
        self.input.player.evo_timing = (!self.open_route).then(|| EvoTiming {
            origin_confirmed: self.native_model.is_some(),
            sectors_confirmed: self
                .native_model
                .as_ref()
                .is_some_and(|model| model.sector_model_confirmed),
            continuous,
            basis_epoch: self.native_basis_epoch,
        });

        if self.live_learning
            && self.selected_active
            && now - self.last_worker_sample >= 0.05
            && let Some(worker) = &self.worker
        {
            worker.sample(TelemetrySample {
                epoch: self.session_epoch,
                native_npos,
                closed: self.input.track.closed,
                seconds: now,
                lap_counter: laps,
                lap_clock_ms: g.lap_time_ms.max(0) as u32,
                last_lap_ms: g.last_lap_time_ms.max(0) as u32,
                lap_valid: g.is_valid_lap,
                in_pit: g.is_in_pit_lane,
                active_cars: g.active_cars,
                speed_mps: p.speed_kmh / 3.6,
                track_length_m: s.track_length,
                position: player_located.then_some((x, z)),
            });
            self.last_worker_sample = now;
        }
        self.last_laps = Some(laps);
        self.last_open_clock = g.lap_time_ms;
        self.last_open_completed = g.last_lap_time_ms;

        // The race ends when the leader completes the target, and the session lap follows the
        // leader. Its position on the lap is unknown, so one lap of difference cannot tell a
        // lapped car from one just behind a leader who has already crossed the line. Two or
        // more laps of difference are certain laps down: count from the leader there, keeping
        // the estimate on the safe side (never fewer laps than the player will drive).
        self.input.session.lap_remaining =
            if self.input.session.kind == SessionKind::Race && g.total_session_laps > 0 {
                let leader_completed =
                    u32::try_from(g.current_session_lap).map_or(0, |lap| lap.saturating_sub(2));
                Some(
                    (f64::from(g.total_session_laps)
                        - f64::from(laps.max(leader_completed))
                        - self.input.cars[0].pct)
                        .max(0.0),
                )
            } else {
                None
            };
        true
    }

    /// Whether the game is running (`active`) or paused, from one read of the pages: the
    /// physics packet number and the graphics status. Tracks packet freshness and pause time.
    fn link_state(&mut self, wall: f64, sample: Option<(i32, i32)>) -> (bool, bool) {
        let status = sample.map(|(_, status)| status);
        if let Some((packet, _)) = sample
            && self.last_packet != Some(packet)
        {
            self.last_packet = Some(packet);
            self.last_change = wall;
        }
        // Resuming: physics is read before graphics, so one read can pair the running status
        // with the packet from before the pause. The pause is not staleness: the packet gets
        // the usual time to move on from here.
        if status == Some(2) && self.pause_started.is_some() {
            self.last_change = wall;
        }
        let active =
            status == Some(2) && self.last_packet.is_some() && wall - self.last_change < 3.0;
        let paused = !active && status == Some(3);
        if paused {
            self.pause_started.get_or_insert(wall);
        } else if let Some(at) = self.pause_started.take() {
            self.paused_total += (wall - at).max(0.0);
        }
        (active, paused)
    }
}

impl GameAdapter for Evo {
    fn game(&self) -> Game {
        Game::Evo
    }
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            tyre_zones: true,
            car_positions: true,
            slip_angles: true,
            ..Capabilities::default()
        }
    }
    fn set_selected(&mut self, selected: bool) {
        self.selected_active = selected;
        if !selected {
            self.stop_worker();
        }
    }
    fn input(&self) -> &Input {
        &self.input
    }
    fn poll(&mut self) -> AdapterEvent {
        let wall = self.started.elapsed().as_secs_f64();
        // A paused game can exit without its status ever leaving "paused": this reader's own
        // handles keep the mapping alive. Reopen the views now and then while the packets are
        // stale; opening fails once the game has gone.
        if self.pause_started.is_some()
            && self.pages.is_some()
            && wall - self.last_change >= 3.0
            && wall - self.last_open >= 2.0
        {
            self.last_open = wall;
            self.pages = None;
            self.pages = live::Pages::open();
        }
        if self.pages.is_none() && wall - self.last_open >= 1.0 {
            self.last_open = wall;
            self.pages = live::Pages::open();
            self.last_packet = None;
        }
        let raw = self
            .pages
            .as_ref()
            .and_then(|p| Some((p.read(0)?, p.read(1)?, p.read(2)?)));
        let decoded = raw.as_ref().and_then(|(p, g, s)| {
            Some((
                Physics::decode(p)?,
                Graphics::decode(g)?,
                Static::decode(s)?,
            ))
        });
        let (active, paused) =
            self.link_state(wall, decoded.as_ref().map(|(p, g, _)| (p.packet, g.status)));
        // Adapter time stands still while paused, so the first sample after a pause
        // continues the lap instead of breaking native continuity.
        let now = self.pause_started.unwrap_or(wall) - self.paused_total;
        if !active && !paused {
            self.break_native_continuity();
        }
        if !active && !paused && wall - self.last_change >= 3.0 {
            self.pages = None;
            self.last_packet = None;
        }
        let connected = active || paused;
        if connected != self.connected {
            self.connected = connected;
            if !connected {
                self.stop_worker();
            }
            return AdapterEvent::Connection(if connected {
                Connection::Connected
            } else {
                Connection::WaitingForGame
            });
        }
        if connected {
            self.apply_worker_results();
            if self.publish_pending_official(now) {
                return AdapterEvent::Updated;
            }
        }
        let Some((p, g, s)) = decoded.filter(|_| active) else {
            return AdapterEvent::Idle;
        };
        if self.apply(now, p, g, s) {
            AdapterEvent::Updated
        } else {
            AdapterEvent::Idle
        }
    }
}

impl Drop for Evo {
    fn drop(&mut self) {
        if let Some(worker) = &mut self.worker {
            worker.join();
        }
        for worker in &mut self.retired_workers {
            worker.join();
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TyreData {
    pub pressure: f32,
    pub core: f32,
    pub brake: f32,
    pub temp_left: f32,
    pub temp_center: f32,
    pub temp_right: f32,
    pub compound: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Electronics {
    pub tc: i8,
    pub tc_cut: i8,
    pub abs: i8,
    pub brake_bias: f32,
    pub engine_map: i8,
}

/// EVO graphics page fields used by the player, session, tyres, and spatial overlays.
#[derive(Debug, Clone, PartialEq)]
pub struct Graphics {
    pub packet: i32,
    pub car_model: String,
    pub status: i32,
    pub clutch: f32,
    pub steering: f32,
    pub lap_time_ms: i32,
    pub fuel_liters: f32,
    pub fuel_capacity: f32,
    pub fuel_per_lap: f32,
    pub fuel_laps_left: f32,
    pub total_lap_count: i32,
    /// Native normalized lap position from Graphics offset 1244, when valid.
    pub normalized_lap_position: Option<f32>,
    /// Most recently completed lap, in milliseconds.
    pub last_lap_time_ms: i32,
    /// Session best lap, in milliseconds.
    pub best_lap_time_ms: i32,
    pub current_position: u32,
    pub total_drivers: u32,
    pub flag: i32,
    pub time_of_day: [i32; 3],
    pub session_time_left_ms: i32,
    pub total_session_laps: i32,
    pub current_session_lap: i32,
    pub electronics: Electronics,
    /// Corners ordered FL, FR, RL, RR.
    pub tyres: [TyreData; 4],
    pub is_in_pit_lane: bool,
    pub is_valid_lap: bool,
    pub active_cars: u8,
    pub car_coordinates: [[f32; 3]; 60],
}

impl Graphics {
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        fn i(bytes: &[u8], at: usize) -> Option<i32> {
            Some(i32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
        }
        fn f(bytes: &[u8], at: usize) -> Option<f32> {
            Some(f32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
        }
        fn u(bytes: &[u8], at: usize) -> Option<u32> {
            Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
        }
        fn string(bytes: &[u8], at: usize, len: usize) -> String {
            bytes
                .get(at..at + len)
                .map(|value| {
                    String::from_utf8_lossy(value)
                        .trim_matches('\0')
                        .trim()
                        .to_owned()
                })
                .unwrap_or_default()
        }
        fn tyre(bytes: &[u8], at: usize) -> TyreData {
            TyreData {
                pressure: f(bytes, at + 8).unwrap_or(0.0),
                core: f(bytes, at + 12).unwrap_or(0.0),
                brake: f(bytes, at + 16).unwrap_or(0.0),
                temp_left: f(bytes, at + 24).unwrap_or(0.0),
                temp_center: f(bytes, at + 28).unwrap_or(0.0),
                temp_right: f(bytes, at + 32).unwrap_or(0.0),
                compound: string(bytes, at + 36, 33),
            }
        }
        let g = Self {
            packet: i(bytes, 0)?,
            car_model: string(bytes, 3086, 33),
            status: i(bytes, 4)?,
            clutch: f(bytes, 88)?,
            steering: f(bytes, 92)?,
            lap_time_ms: i(bytes, 188)?,
            fuel_liters: f(bytes, 196)?,
            fuel_capacity: f(bytes, 3928).unwrap_or(0.0),
            fuel_per_lap: f(bytes, 3856).unwrap_or(0.0),
            fuel_laps_left: f(bytes, 3860).unwrap_or(0.0),
            total_lap_count: i(bytes, 2384).unwrap_or(0),
            normalized_lap_position: f(bytes, NPOS_OFFSET)
                .filter(|v| v.is_finite() && (0.0..=1.0).contains(v)),
            last_lap_time_ms: i(bytes, 2396).unwrap_or(0),
            best_lap_time_ms: i(bytes, 2400).unwrap_or(0),
            current_position: u(bytes, 2388).unwrap_or(0),
            total_drivers: u(bytes, 2392).unwrap_or(0),
            flag: i(bytes, 2404).unwrap_or(0),
            time_of_day: [
                i(bytes, 172).unwrap_or(-1),
                i(bytes, 176).unwrap_or(-1),
                i(bytes, 180).unwrap_or(-1),
            ],
            session_time_left_ms: i(bytes, 2524).unwrap_or(-1),
            total_session_laps: i(bytes, 2544).unwrap_or(0),
            current_session_lap: i(bytes, 2548).unwrap_or(0),
            electronics: Electronics {
                tc: bytes.get(1872).copied().unwrap_or(0) as i8,
                tc_cut: bytes.get(1873).copied().unwrap_or(0) as i8,
                abs: bytes.get(1874).copied().unwrap_or(0) as i8,
                brake_bias: f(bytes, 1880).unwrap_or(0.0),
                engine_map: bytes.get(1884).copied().unwrap_or(0) as i8,
            },
            tyres: [220, 476, 732, 988].map(|at| tyre(bytes, at)),
            is_in_pit_lane: bytes.get(3120).is_some_and(|v| *v != 0),
            is_valid_lap: bytes.get(3121).is_some_and(|v| *v != 0),
            active_cars: bytes.get(3852).copied().unwrap_or(0),
            car_coordinates: std::array::from_fn(|slot| {
                let at = 3124 + slot * 12;
                [
                    f(bytes, at).unwrap_or(f32::NAN),
                    f(bytes, at + 4).unwrap_or(f32::NAN),
                    f(bytes, at + 8).unwrap_or(f32::NAN),
                ]
            }),
        };
        if !(0..=3).contains(&g.status)
            || !(0.0..=1.0).contains(&g.clutch)
            || !(-1.0..=1.0).contains(&g.steering)
            || !(0.0..=10000.0).contains(&g.fuel_liters)
            || !(0.0..=10000.0).contains(&g.fuel_capacity)
            || !(0.0..=10000.0).contains(&g.fuel_per_lap)
            || !(0.0..=10000.0).contains(&g.fuel_laps_left)
            || !(-1_000_000..=2_400_000).contains(&g.lap_time_ms)
            || !(-1..=1_000_000).contains(&g.total_lap_count)
            || !(-1..=2_400_000).contains(&g.last_lap_time_ms)
            || !(-1..=2_400_000).contains(&g.best_lap_time_ms)
            || g.current_position > 10000
            || g.total_drivers > 10000
            || g.active_cars > 60
        {
            return None;
        }
        Some(g)
    }
}

/// Session metadata in shared-memory format 1.0.
#[derive(Debug, Clone, PartialEq)]
pub struct Static {
    pub version: String,
    pub game_version: String,
    pub session_name: String,
    pub track: String,
    pub configuration: String,
    /// Track length in meters.
    pub track_length: f32,
}

impl Static {
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        fn string(bytes: &[u8], start: usize, len: usize) -> Option<String> {
            let bytes = bytes.get(start..start + len)?;
            let end = bytes.iter().position(|b| *b == 0).unwrap_or(len);
            Some(String::from_utf8_lossy(&bytes[..end]).trim().to_owned())
        }
        let version = string(bytes, 0, 15)?;
        if version != "1.0" {
            return None;
        }
        let length = f32::from_le_bytes(bytes.get(204..208)?.try_into().ok()?);
        if !(0.0..=100_000.0).contains(&length) {
            return None;
        }
        Some(Self {
            version,
            game_version: string(bytes, 15, 15)?,
            session_name: string(bytes, 36, 33)?,
            track: string(bytes, 136, 33)?,
            configuration: string(bytes, 169, 33)?,
            track_length: length,
        })
    }
}

/// A subset of the EVO physics page, in the units supplied by the game.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Physics {
    pub packet: i32,
    pub throttle: f32,
    pub brake: f32,
    /// Raw game gear: 0 reverse, 1 neutral, 2 first.
    pub gear: i32,
    pub rpm: i32,
    pub max_rpm: i32,
    pub steer: f32,
    pub speed_kmh: f32,
    /// 0..1 live TC intervention intensity; positive while TC is active in captured EVO 0.9.1.
    pub tc: f32,
    /// 0..1 live ABS intervention intensity; positive while ABS is active in captured EVO 0.9.1.
    pub abs: f32,
    /// Dedicated 0/1 action flag. This remained zero in the 0.9.1 captures.
    pub tc_in_action: i32,
    /// Dedicated 0/1 action flag. This remained zero in the 0.9.1 captures.
    pub abs_in_action: i32,
    /// Vehicle orientation in radians, as reported by the physics page.
    pub heading: f32,
    /// Signed per-wheel slip angles normalized to degrees, ordered FL, FR, RL, RR.
    /// The shared-memory source stores these four values in radians at byte 656.
    pub slip_angles_deg: Option<[f32; 4]>,
}

fn decode_slip_angles_degrees(bytes: &[u8]) -> Option<[f32; 4]> {
    let raw = bytes.get(SLIP_ANGLE_OFFSET..SLIP_ANGLE_OFFSET + 16)?;
    let mut radians = [0.0; 4];
    for (index, angle) in radians.iter_mut().enumerate() {
        let at = index * 4;
        *angle = f32::from_le_bytes(raw.get(at..at + 4)?.try_into().ok()?);
    }
    if !radians.iter().all(|angle| angle.is_finite()) {
        return None;
    }
    let degrees = radians.map(f32::to_degrees);
    degrees
        .iter()
        .all(|angle| angle.is_finite())
        .then_some(degrees)
}

impl Physics {
    /// Decode a snapshot. Reject incomplete pages and invalid values instead of publishing them.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        fn int(bytes: &[u8], at: usize) -> Option<i32> {
            Some(i32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
        }
        fn float(bytes: &[u8], at: usize) -> Option<f32> {
            Some(f32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
        }
        let p = Self {
            packet: int(bytes, 0)?,
            throttle: float(bytes, 4)?,
            brake: float(bytes, 8)?,
            gear: int(bytes, 16)?,
            rpm: int(bytes, 20)?,
            max_rpm: int(bytes, 588).unwrap_or(0),
            steer: float(bytes, 24)?,
            speed_kmh: float(bytes, 28)?,
            tc: float(bytes, 204).unwrap_or(0.0),
            abs: float(bytes, 252).unwrap_or(0.0),
            tc_in_action: int(bytes, 672).unwrap_or(0),
            abs_in_action: int(bytes, 676).unwrap_or(0),
            heading: float(bytes, 208).unwrap_or(0.0),
            slip_angles_deg: decode_slip_angles_degrees(bytes),
        };
        if !(0.0..=1.0).contains(&p.throttle)
            || !(0.0..=1.0).contains(&p.brake)
            || !(0.0..=1.0).contains(&p.tc)
            || !(0.0..=1.0).contains(&p.abs)
            || !(-100.0..=100.0).contains(&p.steer)
            || !(0.0..=1000.0).contains(&p.speed_kmh)
            || !(0..=20).contains(&p.gear)
            || !(0..=50000).contains(&p.rpm)
            || !(0..=50000).contains(&p.max_rpm)
            || !(-std::f32::consts::TAU..=std::f32::consts::TAU).contains(&p.heading)
        {
            return None;
        }
        Some(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resuming_from_a_long_pause_stays_connected_while_physics_catches_up() {
        let mut evo = Evo::new(None);
        assert_eq!(evo.link_state(0.0, Some((1, 2))), (true, false));
        assert_eq!(evo.link_state(1.0, Some((1, 3))), (false, true));
        assert_eq!(evo.link_state(11.0, Some((1, 3))), (false, true));
        // One read pairs the running status with the packet from before the pause.
        assert_eq!(evo.link_state(11.1, Some((1, 2))), (true, false));
        assert!(evo.pause_started.is_none());
        assert!((evo.paused_total - 10.1).abs() < 1e-9);
        assert_eq!(evo.link_state(11.2, Some((2, 2))), (true, false));
        // A game that stops updating after the resume is still noticed.
        assert_eq!(evo.link_state(14.3, Some((2, 2))), (false, false));
    }

    #[test]
    fn graphics_native_progress_decodes_only_offset_1244_and_rejects_invalid_values() {
        let mut bytes = vec![0u8; 8192];
        bytes[1240..1244].copy_from_slice(&0.11_f32.to_le_bytes());
        bytes[1248..1252].copy_from_slice(&0.89_f32.to_le_bytes());
        for value in [0.0_f32, 0.3725, 1.0] {
            bytes[1244..1248].copy_from_slice(&value.to_le_bytes());
            assert_eq!(
                Graphics::decode(&bytes).unwrap().normalized_lap_position,
                Some(value)
            );
        }
        for value in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -0.01, 1.01] {
            bytes[1244..1248].copy_from_slice(&value.to_le_bytes());
            assert_eq!(
                Graphics::decode(&bytes).unwrap().normalized_lap_position,
                None
            );
        }
        assert_eq!(
            Graphics::decode(&bytes[..1247])
                .unwrap()
                .normalized_lap_position,
            None
        );
    }

    #[test]
    fn native_progress_needs_no_outline_or_world_position_and_bad_samples_are_idle() {
        let mut evo = Evo::new(None);
        let physics = Physics::decode(&[0; 800]).unwrap();
        let mut graphics = Graphics::decode(&[0; 8192]).unwrap();
        graphics.status = 2;
        graphics.normalized_lap_position = Some(0.3725);
        graphics.active_cars = 0;
        let metadata = Static {
            version: "1.0".into(),
            game_version: "0.9.1".into(),
            session_name: "Practice".into(),
            track: "Test".into(),
            configuration: "GP".into(),
            track_length: 4000.0,
        };
        assert!(evo.apply(1.0, physics, graphics.clone(), metadata.clone()));
        assert!((evo.input.cars[0].pct - 0.3725).abs() < 1e-6);
        assert!(evo.input.track.x.is_empty());
        assert!(!evo.input.cars[0].located);
        let before = format!("{:?}", evo.input);
        graphics.normalized_lap_position = None;
        assert!(!evo.apply(2.0, physics, graphics.clone(), metadata.clone()));
        assert_eq!(format!("{:?}", evo.input), before);
        graphics.normalized_lap_position = Some(0.41);
        assert!(evo.apply(3.0, physics, graphics, metadata));
        assert!((evo.input.cars[0].pct - 0.41).abs() < 1e-6);
    }

    #[test]
    fn pending_official_update_does_not_change_physical_telemetry() {
        let mut evo = Evo::new(None);
        evo.input.t = 10.0;
        evo.input.player.lap_time = 8.0;
        evo.input.cars[0].pct = 0.37;
        evo.pending_official_laps
            .push_back(crate::input::OfficialLapResult {
                epoch: 1,
                completed_laps: 2,
                lap_ms: 100_000,
                sector_ms: vec![40_000, 60_000],
                fingerprint: 4,
            });
        assert!(evo.publish_pending_official(10.0));
        assert!(evo.input.t > 10.0);
        assert_eq!(evo.input.player.lap_time, 8.0);
        assert_eq!(evo.input.cars[0].pct, 0.37);
        assert!(evo.input.player.correction_only);
        assert!(!evo.publish_pending_official(10.0));
    }

    #[test]
    fn cached_origin_rotates_player_progress_across_the_native_seam() {
        let mut evo = Evo::new(None);
        let physics = Physics::decode(&[0; 800]).unwrap();
        let mut graphics = Graphics::decode(&[0; 8192]).unwrap();
        graphics.status = 2;
        graphics.normalized_lap_position = Some(0.99);
        let metadata = Static {
            version: "1.0".into(),
            game_version: "0.9.1".into(),
            session_name: "Practice".into(),
            track: "Test".into(),
            configuration: "GP".into(),
            track_length: 4000.0,
        };
        assert!(evo.apply(1.0, physics, graphics.clone(), metadata.clone()));
        evo.native_model = Some(NativeSectorModel {
            origin: 0.023,
            raw_boundaries: vec![0.35, 0.68],
            starts: vec![0.0, 0.327, 0.657],
            sector_model_confirmed: true,
        });
        evo.active_sectors = evo.native_model.as_ref().unwrap().starts.clone();
        graphics.normalized_lap_position = Some(0.001);
        assert!(evo.apply(1.1, physics, graphics, metadata));
        assert!((evo.input.cars[0].pct - 0.978).abs() < 1e-6);
        assert_eq!(evo.input.cars[0].laps, 0);
        assert_eq!(evo.input.player.sector, 2);
    }

    #[test]
    fn learned_model_waits_until_next_session() {
        let mut evo = Evo::new(None);
        let physics = Physics::decode(&[0; 800]).unwrap();
        let mut graphics = Graphics::decode(&[0; 8192]).unwrap();
        graphics.status = 2;
        graphics.is_valid_lap = true;
        graphics.lap_time_ms = 99_800;
        graphics.last_lap_time_ms = 100_000;
        graphics.normalized_lap_position = Some(0.99);
        let metadata = Static {
            version: "1.0".into(),
            game_version: "0.9.1".into(),
            session_name: "Practice".into(),
            track: "Test".into(),
            configuration: "GP".into(),
            track_length: 4000.0,
        };
        assert!(evo.apply(0.0, physics, graphics.clone(), metadata.clone()));
        evo.pending_native_model = Some(NativeSectorModel {
            origin: 0.023,
            raw_boundaries: Vec::new(),
            starts: EVO_FALLBACK_SECTORS.to_vec(),
            sector_model_confirmed: false,
        });
        graphics.total_lap_count = 1;
        graphics.lap_time_ms = 99_900;
        graphics.normalized_lap_position = Some(0.999);
        assert!(evo.apply(0.1, physics, graphics.clone(), metadata.clone()));
        assert!(evo.native_model.is_none());
        graphics.lap_time_ms = 50;
        graphics.normalized_lap_position = Some(0.024);
        assert!(evo.apply(0.2, physics, graphics.clone(), metadata.clone()));
        assert!(evo.native_model.is_none());
        assert_eq!(evo.input.track.sectors, EVO_FALLBACK_SECTORS);
        graphics.total_lap_count = 0;
        assert!(evo.apply(0.3, physics, graphics, metadata));
        assert!(evo.native_model.is_some());
        assert!((evo.input.cars[0].pct - 0.001).abs() < 1e-5);
    }

    #[test]
    fn initial_cached_outline_is_adopted_after_mid_lap_attachment() {
        let mut evo = Evo::new(None);
        let key = EvoTrackKey::new("Test", "GP", 3141.0).unwrap();
        let request = SessionRequest {
            epoch: 4,
            key: key.clone(),
            track_name: "Test".into(),
            track_length_m: 3141.0,
        };
        let worker = EvoLearningWorker::spawn(
            std::env::temp_dir().join("opensimhud-missing-evo-log"),
            None,
        );
        worker.start_session(request.clone());
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while worker.try_result().is_err() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let track = Track {
            name: "Test".into(),
            length: 3141.0,
            x: (0..1000)
                .map(|i| (i as f32 * std::f32::consts::TAU / 1000.0).cos() * 500.0)
                .collect(),
            y: (0..1000)
                .map(|i| (i as f32 * std::f32::consts::TAU / 1000.0).sin() * 500.0)
                .collect(),
            sectors: EVO_FALLBACK_SECTORS.to_vec(),
            geometry_revision: 1,
            ..Track::default()
        };
        assert!(worker.save_outline(key, track, true).is_ok());
        worker.start_session(request);
        evo.worker = Some(worker);
        evo.session_epoch = 4;
        evo.selection_open = false;
        while evo.input.track.x.is_empty() && Instant::now() < deadline {
            evo.apply_worker_results();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(evo.input.track.x.len(), 1000);
    }

    #[test]
    fn graphics_decodes_player_car_model() {
        let mut bytes = [0; 8192];
        bytes[3086..3098].copy_from_slice(b"Ferrari SF25");
        assert_eq!(Graphics::decode(&bytes).unwrap().car_model, "Ferrari SF25");
    }

    #[test]
    fn sector_lookup_changes_at_the_ordered_boundaries() {
        let starts = [0.0, 0.31, 0.69];
        assert_eq!(sector_at(0.0, &starts), 0);
        assert_eq!(sector_at(0.309_999, &starts), 0);
        assert_eq!(sector_at(0.31, &starts), 1);
        assert_eq!(sector_at(0.689_999, &starts), 1);
        assert_eq!(sector_at(0.69, &starts), 2);
        assert_eq!(sector_at(0.999_999, &starts), 2);
        assert_eq!(sector_at(1.0, &starts), 2);
    }

    #[test]
    fn quality_projection_prefers_the_continuous_branch_at_a_track_crossing() {
        let track = Track {
            x: vec![-2.0, -1.0, 0.0, 1.0, 2.0, 1.0, 0.0, -1.0],
            y: vec![0.0, 1.0, 0.0, 1.0, 0.0, -1.0, 0.0, -1.0],
            ..Track::default()
        };
        let projection = project_to_track_quality(&track, 0.0, 0.0, Some(0.68), 0.1).unwrap();
        assert!(
            (projection.0 - 0.75).abs() < 1e-6,
            "expected the exact crossing on the continuous branch, got {projection:?}"
        );
        assert_eq!(projection.1, 0.0);
        assert!((signed_progress_delta(0.999, 0.001) - 0.002).abs() < 1e-9);
        assert!((signed_progress_delta(0.001, 0.999) + 0.002).abs() < 1e-9);
    }

    #[test]
    fn open_projection_clamps_finish_and_never_wraps_to_start() {
        let track = Track {
            closed: false,
            x: vec![0.0, 100.0, 200.0],
            y: vec![0.0; 3],
            ..Track::default()
        };
        let (finish, _) = project_to_track_quality(&track, 200.0, 0.0, Some(0.99), 0.05).unwrap();
        assert_eq!(finish, 1.0);
        assert!(project_to_track_quality(&track, 0.0, 0.0, Some(0.99), 0.05).is_none());
        assert_eq!(project_to_track(&track, 200.0, 0.0), Some(1.0));
    }

    #[test]
    fn open_route_timer_reset_after_pit_exit_starts_capture() {
        let mut evo = Evo::new(None);
        let mut physics = Physics::decode(&[0; 800]).unwrap();
        let mut graphics = Graphics::decode(&[0; 8192]).unwrap();
        let metadata = Static {
            version: "1.0".into(),
            game_version: "0.9.1".into(),
            session_name: "Practice".into(),
            track: "Nurburgring".into(),
            configuration: "Touristenfahrten".into(),
            track_length: 20_000.0,
        };
        graphics.active_cars = 1;
        graphics.is_in_pit_lane = true;
        graphics.lap_time_ms = 30_000;
        evo.apply(0.0, physics, graphics.clone(), metadata.clone());
        graphics.is_in_pit_lane = false;
        graphics.lap_time_ms = 39_000;
        physics.packet += 1;
        evo.apply(0.1, physics, graphics.clone(), metadata.clone());
        assert!(!evo.outline_started);
        graphics.lap_time_ms = 50;
        graphics.is_valid_lap = true;
        physics.packet += 1;
        evo.apply(0.2, physics, graphics, metadata);
        assert!(evo.outline_started);
    }

    #[test]
    fn open_route_publishes_outline_after_pit_exit_and_completed_run() {
        let mut evo = Evo::new(None);
        let mut physics = Physics::decode(&[0; 800]).unwrap();
        let mut graphics = Graphics::decode(&[0; 8192]).unwrap();
        let metadata = Static {
            version: "1.0".into(),
            game_version: "0.9.1".into(),
            session_name: "Practice".into(),
            track: "Test".into(),
            configuration: "Touristenfahrten".into(),
            track_length: 1500.0,
        };
        graphics.status = 2;
        graphics.active_cars = 1;
        graphics.is_valid_lap = true;
        graphics.is_in_pit_lane = true;
        graphics.normalized_lap_position = Some(0.0);
        physics.speed_kmh = 180.0;
        evo.apply(0.0, physics, graphics.clone(), metadata.clone());
        graphics.is_in_pit_lane = false;
        for i in 1..=300 {
            physics.packet += 1;
            graphics.lap_time_ms = i * 100;
            graphics.normalized_lap_position = Some(i as f32 / 301.0);
            graphics.car_coordinates[0] = [i as f32 * 5.0, 0.0, 0.0];
            evo.apply(i as f64 * 0.1, physics, graphics.clone(), metadata.clone());
        }
        assert!(evo.input.track.x.is_empty());
        physics.packet += 1;
        graphics.total_lap_count = 1;
        graphics.last_lap_time_ms = 30_000;
        graphics.lap_time_ms = 100;
        graphics.normalized_lap_position = Some(1.0);
        graphics.car_coordinates[0] = [1505.0, 0.0, 0.0];
        evo.apply(30.1, physics, graphics, metadata);
        let track = &evo.input.track;
        assert!(!track.closed);
        assert_eq!(track.x.len(), 1000);
        assert_eq!(track.y.len(), 1000);
        assert_eq!(track.geometry_revision, 1);
        assert_eq!(track.length, 1500.0);
        assert_eq!(track.sectors, [0.0]);
        assert!(track.x[999] > track.x[0] + 1400.0);
    }

    #[test]
    fn uncounted_outlap_followed_by_clean_lap_publishes_outline_and_log() {
        let mut evo = Evo::new(None);
        let mut physics = Physics::decode(&[0; 800]).unwrap();
        let mut graphics = Graphics::decode(&[0; 8192]).unwrap();
        let metadata = Static {
            version: "1.0".into(),
            game_version: "0.9.1".into(),
            session_name: "Practice".into(),
            track: "Test".into(),
            configuration: "GP".into(),
            track_length: 1885.0,
        };
        graphics.status = 2;
        graphics.active_cars = 1;
        graphics.is_valid_lap = true;
        graphics.is_in_pit_lane = true;
        graphics.normalized_lap_position = Some(0.99);
        graphics.lap_time_ms = 80_000;
        graphics.car_coordinates[0] = [300.0, 0.0, 0.0];
        physics.speed_kmh = 170.0;
        let mut session = crate::core::Session::new(Game::Evo, evo.capabilities());
        evo.apply(0.0, physics, graphics.clone(), metadata.clone());
        session.update(evo.input());
        graphics.is_in_pit_lane = false;
        graphics.lap_time_ms = 100;
        graphics.normalized_lap_position = Some(0.0);
        physics.packet += 1;
        evo.apply(0.1, physics, graphics.clone(), metadata.clone());
        session.update(evo.input());
        for i in 1..400 {
            let phase = i as f32 / 400.0;
            let angle = phase * std::f32::consts::TAU;
            physics.packet += 1;
            graphics.lap_time_ms = i * 100;
            graphics.normalized_lap_position = Some(phase);
            graphics.car_coordinates[0] = [300.0 * angle.cos(), 0.0, 300.0 * angle.sin()];
            evo.apply(
                0.1 + i as f64 * 0.1,
                physics,
                graphics.clone(),
                metadata.clone(),
            );
            session.update(evo.input());
        }
        physics.packet += 1;
        graphics.total_lap_count = 1;
        graphics.last_lap_time_ms = 40_000;
        graphics.lap_time_ms = 0;
        graphics.normalized_lap_position = Some(0.0);
        graphics.car_coordinates[0] = [300.0, 0.0, 0.0];
        evo.apply(40.1, physics, graphics.clone(), metadata.clone());
        session.update(evo.input());
        assert_eq!(evo.input.track.x.len(), 1000);
        assert_eq!(evo.input.track.y.len(), 1000);
        assert_eq!(evo.input.track.geometry_revision, 1);
        assert_eq!(evo.input.track.sectors, EVO_FALLBACK_SECTORS);
        assert_eq!(session.state.player.log.len(), 1);
        assert!(session.state.player.log[0].valid);
        assert!(!session.state.player.log[0].pit);

        for i in 1..400 {
            let phase = i as f32 / 400.0;
            let angle = phase * std::f32::consts::TAU;
            physics.packet += 1;
            graphics.lap_time_ms = i * 100;
            graphics.normalized_lap_position = Some(phase);
            graphics.car_coordinates[0] = [300.0 * angle.cos(), 0.0, 300.0 * angle.sin()];
            graphics.is_in_pit_lane = i >= 350;
            evo.apply(
                40.1 + i as f64 * 0.1,
                physics,
                graphics.clone(),
                metadata.clone(),
            );
            session.update(evo.input());
            if i == 100 {
                assert!(session.state.player.lap.predicted > 0.0);
            }
        }
        physics.packet += 1;
        graphics.total_lap_count = 2;
        graphics.last_lap_time_ms = 40_000;
        graphics.lap_time_ms = 0;
        graphics.normalized_lap_position = Some(0.0);
        evo.apply(80.1, physics, graphics, metadata);
        session.update(evo.input());
        assert_eq!(session.state.player.log.len(), 2);
        assert!(session.state.player.log[1].pit);
    }

    #[test]
    fn corroborated_outline_is_promoted_only_at_session_boundary() {
        let mut evo = Evo::new(None);
        let mut physics = Physics::decode(&[0; 800]).unwrap();
        let mut graphics = Graphics::decode(&[0; 8192]).unwrap();
        let mut metadata = Static {
            version: "1.0".into(),
            game_version: "0.9.1".into(),
            session_name: "Practice".into(),
            track: "Test".into(),
            configuration: "GP".into(),
            track_length: 3141.0,
        };
        graphics.status = 2;
        graphics.active_cars = 1;
        graphics.normalized_lap_position = Some(0.1);
        evo.apply(0.0, physics, graphics.clone(), metadata.clone());
        let circle = |radius: f32| -> Vec<(f32, f32)> {
            (0..1000)
                .map(|i| {
                    let angle = i as f32 * std::f32::consts::TAU / 1000.0;
                    (radius * angle.cos(), radius * angle.sin())
                })
                .collect()
        };
        let original = circle(500.0);
        evo.input.track.x = original.iter().map(|p| p.0).collect();
        evo.input.track.y = original.iter().map(|p| p.1).collect();
        evo.input.track.geometry_revision = 1;
        evo.learner.adopt(&evo.input.track, true);
        let key = format!("{:016x}", evo.track_key.as_ref().unwrap().hash());
        for radius in [520.0, 521.0, 519.0] {
            assert!(evo.outline_history.observe(OutlineCandidate {
                track_key: key.clone(),
                topology: RouteTopology::Closed,
                domain: SamplingDomain::MeasuredDistance,
                valid: true,
                session_id: evo.session_epoch,
                points: circle(radius),
            }));
        }
        physics.packet += 1;
        evo.apply(0.1, physics, graphics.clone(), metadata.clone());
        assert_eq!(evo.input.track.x[0], 500.0);
        assert_eq!(evo.input.track.geometry_revision, 1);
        metadata.session_name = "Qualifying".into();
        physics.packet += 1;
        graphics.lap_time_ms = 0;
        evo.apply(0.2, physics, graphics, metadata);
        assert!(evo.input.track.x[0] > 518.0);
        assert_eq!(evo.input.track.geometry_revision, 2);
        assert_eq!(evo.input.track.sectors, EVO_FALLBACK_SECTORS);
    }

    #[test]
    fn reversed_progress_rejects_lap_before_clean_laps_refine_outline() {
        let mut evo = Evo::new(None);
        let mut physics = Physics::decode(&[0; 800]).unwrap();
        let mut graphics = Graphics::decode(&[0; 8192]).unwrap();
        let mut metadata = Static {
            version: "1.0".into(),
            game_version: "0.9.1".into(),
            session_name: "Practice".into(),
            track: "Test".into(),
            configuration: "GP".into(),
            track_length: 3141.0,
        };
        graphics.status = 2;
        graphics.active_cars = 1;
        graphics.is_valid_lap = true;
        graphics.normalized_lap_position = Some(0.0);
        graphics.car_coordinates[0] = [500.0, 0.0, 0.0];
        physics.speed_kmh = 280.0;
        evo.apply(0.0, physics, graphics.clone(), metadata.clone());

        let mut now = 0.0;
        let mut first_outline = Vec::new();
        let mut first_y = Vec::new();
        for lap in 0..5 {
            for sample in 1..=400 {
                now += 0.1;
                physics.packet += 1;
                let phase = if lap == 1 && sample == 200 {
                    // A brief reversal of native progress during the lap.
                    0.49
                } else {
                    (sample % 400) as f32 / 400.0
                };
                let angle = phase * std::f32::consts::TAU;
                // The first valid lap weaves around the consistent later line.
                let radius = if lap == 0 {
                    500.0 + 20.0 * (angle * 8.0).sin()
                } else {
                    500.0
                };
                graphics.normalized_lap_position = Some(phase);
                graphics.car_coordinates[0] = [radius * angle.cos(), 0.0, radius * angle.sin()];
                graphics.lap_time_ms = (sample % 400) * 100;
                if sample == 400 {
                    graphics.total_lap_count = lap + 1;
                    graphics.last_lap_time_ms = 40_000;
                }
                evo.apply(now, physics, graphics.clone(), metadata.clone());
            }
            if lap == 0 {
                first_outline = evo.input.track.x.clone();
                first_y = evo.input.track.y.clone();
                assert_eq!(first_outline.len(), 1000);
                assert_eq!(evo.outline_history.representative_count(), 1);
            }
            if lap == 1 {
                assert_eq!(evo.outline_history.representative_count(), 1);
            }
            assert_eq!(evo.input.track.x, first_outline);
            assert_eq!(evo.input.track.geometry_revision, 1);
        }
        metadata.session_name = "Qualifying".into();
        graphics.total_lap_count = 0;
        graphics.lap_time_ms = 0;
        physics.packet += 1;
        evo.apply(now + 0.1, physics, graphics, metadata);
        assert_ne!(evo.input.track.x, first_outline);
        let radial_error = |x: &[f32], y: &[f32]| {
            x.iter()
                .zip(y)
                .map(|(x, y)| (x.hypot(*y) - 500.0).abs())
                .sum::<f32>()
                / x.len() as f32
        };
        let replacement = &evo.input.track;
        assert!(radial_error(&first_outline, &first_y) > 10.0);
        assert!(radial_error(&replacement.x, &replacement.y) < 1.0);
        assert_eq!(evo.input.track.geometry_revision, 2);
        assert_eq!(evo.input.track.sectors, EVO_FALLBACK_SECTORS);
    }

    #[test]
    fn evo_outline_learner_does_not_invent_sector_boundaries() {
        let mut evo = Evo::new(None);
        for index in 0..3_000 {
            let pct = index as f64 / 3_000.0;
            let angle = pct * std::f64::consts::TAU;
            evo.learner.sample_observed_path(
                Some(((angle.cos() * 500.0) as f32, (angle.sin() * 500.0) as f32)),
                true,
                true,
            );
        }
        assert_eq!(evo.input.track.sectors, EVO_FALLBACK_SECTORS);
    }

    fn circle_track(evo: &mut Evo) {
        evo.input.track.closed = true;
        evo.input.track.x = (0..1000)
            .map(|i| (500.0 * (std::f64::consts::TAU * i as f64 / 1000.0).cos()) as f32)
            .collect();
        evo.input.track.y = (0..1000)
            .map(|i| (500.0 * (std::f64::consts::TAU * i as f64 / 1000.0).sin()) as f32)
            .collect();
    }

    fn on_circle(pct: f64) -> [f32; 3] {
        let angle = std::f64::consts::TAU * pct;
        [
            (500.0 * angle.cos()) as f32,
            0.0,
            (500.0 * angle.sin()) as f32,
        ]
    }

    #[test]
    fn opponents_share_the_player_timing_phase() {
        let mut evo = Evo::new(None);
        let physics = Physics::decode(&[0; 800]).unwrap();
        let mut graphics = Graphics::decode(&[0; 8192]).unwrap();
        let metadata = Static {
            version: "1.0".into(),
            game_version: "0.9.1".into(),
            session_name: "Practice".into(),
            track: "Test".into(),
            configuration: "GP".into(),
            track_length: 3141.6,
        };
        graphics.status = 2;
        graphics.active_cars = 2;
        graphics.normalized_lap_position = Some(0.5);
        graphics.car_coordinates[0] = on_circle(0.3);
        graphics.car_coordinates[1] = on_circle(0.35);
        evo.apply(0.0, physics, graphics.clone(), metadata.clone());
        circle_track(&mut evo);
        // The timing line sits 0.2 laps before the outline's first point.
        evo.native_model = Some(NativeSectorModel {
            origin: 0.1,
            raw_boundaries: Vec::new(),
            starts: vec![0.0],
            sector_model_confirmed: false,
        });
        evo.apply(0.05, physics, graphics, metadata);
        let player = evo.input.cars[0].pct;
        let opponent = evo.input.cars[1].pct;
        assert!((player - 0.4).abs() < 1e-9, "{player}");
        assert!((opponent - 0.45).abs() < 0.002, "{opponent}");
    }

    #[test]
    fn race_laps_remaining_counts_from_the_leader_only_when_certainly_lapped() {
        let mut evo = Evo::new(None);
        let physics = Physics::decode(&[0; 800]).unwrap();
        let mut graphics = Graphics::decode(&[0; 8192]).unwrap();
        let metadata = Static {
            version: "1.0".into(),
            game_version: "0.9.1".into(),
            session_name: "Race".into(),
            track: "Test".into(),
            configuration: "GP".into(),
            track_length: 1000.0,
        };
        graphics.total_session_laps = 20;
        graphics.normalized_lap_position = Some(0.25);
        // Leader on lap 20, player 18 laps done: possibly just behind, so count the player's.
        graphics.current_session_lap = 20;
        graphics.total_lap_count = 18;
        evo.apply(0.0, physics, graphics.clone(), metadata.clone());
        assert_eq!(evo.input.session.lap_remaining, Some(1.75));
        // Two laps behind the leader's lap is at least one lap down.
        graphics.total_lap_count = 17;
        graphics.current_session_lap = 20;
        evo.apply(0.1, physics, graphics, metadata);
        assert_eq!(evo.input.session.lap_remaining, Some(1.75));
    }

    #[test]
    fn race_session_lap_tracks_player_and_fixed_target() {
        let mut evo = Evo::new(None);
        let physics = Physics::decode(&[0; 800]).unwrap();
        let mut graphics = Graphics::decode(&[0; 8192]).unwrap();
        let mut metadata = Static {
            version: "1.0".into(),
            game_version: "0.9.1".into(),
            session_name: "Race".into(),
            track: "Test".into(),
            configuration: "GP".into(),
            track_length: 1000.0,
        };
        graphics.total_session_laps = 20;
        for (lap, expected) in [
            (1, Some(1)),
            (7, Some(1)),
            (0, None),
            (-1, None),
            (1, Some(1)),
        ] {
            graphics.current_session_lap = lap;
            evo.apply(0.0, physics, graphics.clone(), metadata.clone());
            assert_eq!(evo.input.session.current_lap, expected);
            assert_eq!(evo.input.session.fixed_total_laps, Some(20));
        }
        graphics.current_session_lap = 8;
        graphics.total_lap_count = 6;
        evo.apply(0.5, physics, graphics.clone(), metadata.clone());
        assert_eq!(evo.input.session.current_lap, Some(7));
        graphics.total_session_laps = 0;
        evo.apply(0.6, physics, graphics.clone(), metadata.clone());
        assert_eq!(evo.input.session.fixed_total_laps, None);
        graphics.total_session_laps = -1;
        evo.apply(0.7, physics, graphics.clone(), metadata.clone());
        assert_eq!(evo.input.session.fixed_total_laps, None);
        metadata.session_name = "Practice".into();
        graphics.total_session_laps = 20;
        graphics.current_session_lap = 3;
        evo.apply(1.0, physics, graphics, metadata);
        assert_eq!(evo.input.session.current_lap, Some(7));
        assert_eq!(evo.input.session.fixed_total_laps, None);
    }

    #[test]
    fn player_position_is_converted_from_zero_based() {
        let mut evo = Evo::new(None);
        let physics = Physics::decode(&[0; 800]).unwrap();
        let mut graphics = Graphics::decode(&[0; 8192]).unwrap();
        let metadata = Static {
            version: "1.0".into(),
            game_version: "0.9.1".into(),
            session_name: "Race".into(),
            track: "Test".into(),
            configuration: "GP".into(),
            track_length: 1000.0,
        };
        for (position, drivers, expected) in [
            (0, 1, Some(1)),
            (19, 20, Some(20)),
            (20, 20, None),
            (0, 0, None),
        ] {
            graphics.current_position = position;
            graphics.total_drivers = drivers;
            evo.apply(0.0, physics, graphics.clone(), metadata.clone());
            assert_eq!(evo.input.cars[0].position, expected);
        }
    }

    #[test]
    fn graphics_inputs_and_fuel() {
        let mut b = [0u8; 200];
        b[4..8].copy_from_slice(&2i32.to_le_bytes());
        b[88..92].copy_from_slice(&0.5f32.to_le_bytes());
        b[92..96].copy_from_slice(&(-0.3f32).to_le_bytes());
        b[188..192].copy_from_slice(&12345i32.to_le_bytes());
        b[196..200].copy_from_slice(&29.8f32.to_le_bytes());
        let g = Graphics::decode(&b).unwrap();
        assert_eq!(
            (g.clutch, g.steering, g.lap_time_ms, g.fuel_liters),
            (0.5, -0.3, 12345, 29.8)
        );
        assert!(Graphics::decode(&b[..199]).is_none());
    }

    #[test]
    fn static_version_and_track() {
        let mut b = [0u8; 208];
        b[..3].copy_from_slice(b"1.0");
        b[15..20].copy_from_slice(b"0.9.1");
        b[36..44].copy_from_slice(b"Practice");
        b[136..139].copy_from_slice(b"Spa");
        b[169..171].copy_from_slice(b"GP");
        b[204..208].copy_from_slice(&7004f32.to_le_bytes());
        let s = Static::decode(&b).unwrap();
        assert_eq!(
            (
                &*s.game_version,
                &*s.session_name,
                &*s.track,
                &*s.configuration
            ),
            ("0.9.1", "Practice", "Spa", "GP")
        );
        assert_eq!(s.track_length, 7004.0);
        b[2] = b'1';
        assert!(Static::decode(&b).is_none());
    }

    #[test]
    fn decode_player_inputs_and_reject_bad_pages() {
        let mut b = [0u8; 32];
        b[0..4].copy_from_slice(&42i32.to_le_bytes());
        b[4..8].copy_from_slice(&0.75f32.to_le_bytes());
        b[8..12].copy_from_slice(&0.25f32.to_le_bytes());
        b[16..20].copy_from_slice(&2i32.to_le_bytes());
        b[20..24].copy_from_slice(&3500i32.to_le_bytes());
        b[24..28].copy_from_slice(&(-0.2f32).to_le_bytes());
        b[28..32].copy_from_slice(&50.0f32.to_le_bytes());
        let p = Physics::decode(&b).unwrap();
        assert_eq!((p.packet, p.gear, p.rpm), (42, 2, 3500));
        assert_eq!(
            (p.throttle, p.brake, p.steer, p.speed_kmh),
            (0.75, 0.25, -0.2, 50.0)
        );
        assert!(Physics::decode(&b[..31]).is_none());
        b[4..8].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(Physics::decode(&b).is_none());
    }

    #[test]
    fn decodes_slip_angles_from_version_1_physics_offset() {
        let mut b = vec![0u8; 800];
        let radians = [0.1f32, -0.2, 0.3, -0.4];
        for (index, angle) in radians.into_iter().enumerate() {
            let at = SLIP_ANGLE_OFFSET + index * 4;
            b[at..at + 4].copy_from_slice(&angle.to_le_bytes());
        }

        let decoded = Physics::decode(&b).unwrap();
        let actual = decoded.slip_angles_deg.unwrap();
        let expected = radians.map(f32::to_degrees);
        for (actual, expected) in actual.into_iter().zip(expected) {
            assert!((actual - expected).abs() < 1e-5, "{actual} != {expected}");
        }

        b[SLIP_ANGLE_OFFSET..SLIP_ANGLE_OFFSET + 16].fill(0);
        assert_eq!(Physics::decode(&b).unwrap().slip_angles_deg, Some([0.0; 4]));

        assert_eq!(
            Physics::decode(&b[..SLIP_ANGLE_OFFSET + 15])
                .unwrap()
                .slip_angles_deg,
            None,
            "a short slip-angle block is unavailable without invalidating earlier page fields"
        );

        b[SLIP_ANGLE_OFFSET + 8..SLIP_ANGLE_OFFSET + 12]
            .copy_from_slice(&f32::INFINITY.to_le_bytes());
        assert_eq!(Physics::decode(&b).unwrap().slip_angles_deg, None);
    }
}
