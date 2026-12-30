//! Derives the overlay [`State`] from adapter [`Input`]. Game-agnostic: every adapter gets
//! ranking, gaps, the relative, lap history, the lap log, sectors, delta, fuel figures,
//! best laps and pit-stop bookkeeping from here.

use std::collections::{BTreeMap, HashMap};

use crate::input::{CarInput, Input};
use crate::model::{
    BestLap, Capabilities, Car, Connection, Game, Lap, LapEntry, Player, SectorSource, SectorState,
    SessionInfo, SessionKind, State, Weather,
};

/// Bins of a time-at-position trace over one lap.
const BINS: usize = 1000;
/// Lap times kept per car, and laps kept in the player's log.
const HISTORY: usize = 80;
/// Lap time assumed before anyone has completed a lap.
const FALLBACK_LAP: f64 = 120.0;
/// Seconds into a restarted lap clock to wait for the lap count before taking the restart
/// as a reset rather than the line.
const NEXT_LAP_WAIT: f64 = 2.0;

/// Time at each position of one lap (`t[BINS]` is the lap time).
#[derive(Debug, Clone)]
struct Trace {
    t: Vec<f64>,
}

impl Trace {
    /// Constant speed: the fallback reference before a real lap exists.
    fn linear(lap: f64) -> Self {
        Self {
            t: (0..=BINS).map(|i| lap * i as f64 / BINS as f64).collect(),
        }
    }

    fn lap_time(&self) -> f64 {
        self.t[BINS]
    }

    /// Time at lap fraction `pct` (0..1).
    fn at(&self, pct: f64) -> f64 {
        let f = pct.clamp(0.0, 1.0) * BINS as f64;
        let i = (f as usize).min(BINS - 1);
        let k = f - i as f64;
        self.t[i] + (self.t[i + 1] - self.t[i]) * k
    }

    /// Time from distance 0 to `dist` (laps + fraction) at this pace.
    fn time_to(&self, dist: f64) -> f64 {
        let laps = dist.floor();
        laps * self.lap_time() + self.at(dist - laps)
    }
}

/// Per-car bookkeeping between updates.
#[derive(Debug, Clone, Default)]
struct CarMemo {
    seen: bool,
    laps: u32,
    in_pit: bool,
}

#[derive(Debug, Clone, Copy)]
struct NativeTimingPoint {
    at: f64,
    clock: f64,
    phase: f64,
    sector: usize,
    laps: u32,
    basis: u64,
    continuous: bool,
}

#[derive(Debug, Clone, Default)]
struct ProvisionalTrace {
    samples: Vec<(f64, f64)>,
    pending: Option<(f64, Vec<(f64, f64)>)>,
    origin: Option<f64>,
    start_origin: Option<f64>,
    start_sample: Option<(f64, f64)>,
    complete: bool,
}

impl ProvisionalTrace {
    fn build(samples: &[(f64, f64)], origin: f64, lap_time: f64) -> Option<Trace> {
        let mut points = vec![(0.0, 0.0)];
        for &(position, clock) in samples {
            let phase = (position - origin).rem_euclid(1.0);
            if phase > 0.0 && phase < 1.0 && clock > 0.0 && clock < lap_time {
                // A slightly imperfect origin can put samples adjacent to the timing line on
                // the other side of the circular seam. Discard only that short boundary tail.
                if clock <= 0.25 && phase > 0.95 {
                    continue;
                }
                if clock >= lap_time - 0.25
                    && phase < 0.05
                    && points.last().is_some_and(|p| p.0 > 0.95)
                {
                    break;
                }
                if points.last().is_some_and(|p| p.0 == phase && p.1 <= clock) {
                    continue;
                }
                points.push((phase, clock));
            }
        }
        if points.len() < 3 {
            return None;
        }
        points.push((1.0, lap_time));
        if points
            .windows(2)
            .any(|p| p[1].0 <= p[0].0 || p[1].1 < p[0].1 || p[1].0 - p[0].0 > 0.05)
        {
            return None;
        }
        let mut trace = Vec::with_capacity(BINS + 1);
        let mut next = 1;
        for i in 0..=BINS {
            let phase = i as f64 / BINS as f64;
            while next < points.len() - 1 && points[next].0 < phase {
                next += 1;
            }
            let (a, b) = (points[next - 1], points[next]);
            trace.push(a.1 + (b.1 - a.1) * (phase - a.0) / (b.0 - a.0));
        }
        Some(Trace { t: trace })
    }
}

/// Player bookkeeping between updates.
#[derive(Debug, Clone)]
struct PlayerMemo {
    /// Set by `update_cars` when the player's lap count went up this update.
    lap_done: bool,
    valid: bool,
    /// Validity of the next lap, while the game's lap clock has restarted but the lap count
    /// hasn't caught up yet (ACC: a frame or two).
    next_valid: Option<bool>,
    lap_time: f64,
    sector: usize,
    /// The lap counter advanced before the projected position crossed the line.
    awaiting_position_wrap: bool,
    sectors: Vec<f64>,
    /// Per sector of this lap: driven clean (see `Lap::best_sectors`).
    clean: Vec<bool>,
    /// The car was in the pit lane during the current sector.
    sector_pit: bool,
    /// The delta when the current sector began.
    sector_start: f64,
    trace: Vec<f64>,
    last_bin: usize,
    best_trace: Option<Trace>,
    last_trace: Option<Trace>,
    trace_trusted: bool,
    timing_basis_epoch: Option<u64>,
    previous_native: Option<NativeTimingPoint>,
    native_seam_crossed: bool,
    /// EVO counted a lap and its clock reset has not been paired with it yet.
    native_pending_lap: Option<NativeCounter>,
    native_pending_history: Option<LapEntry>,
    /// EVO's lap clock reset and the counter has not been paired with it yet.
    native_clock_reset: Option<NativeClockReset>,
    uncounted_outlap_reset: bool,
    /// The out-lap measurements wiped at a clock reset that may yet be counted as a lap.
    outlap_snapshot: Option<OutlapSnapshot>,
    /// Lap number whose clean sector set each entry of `Lap::best_sectors`, if known.
    best_sector_laps: Vec<Option<u32>>,
    provisional_trace: ProvisionalTrace,
    corrections: std::collections::VecDeque<u64>,
    fuel: crate::fuel::FuelTracker,
    electronics: Option<(u8, u8, u8, f32, u8)>,
}

/// EVO's lap counter and lap clock can change a few frames apart. Both events are paired by
/// the game's own lap clock rather than wall time, so a pause or a reader stall between them
/// does not split a lap into an estimated entry and a lost completion.
#[derive(Debug, Clone, Copy)]
struct NativeCounter {
    at: f64,
    /// Lap clock in the frame before the counter advanced: the earliest it can have changed.
    clock: f64,
    /// Lap clock in the frame the counter advance was seen: the latest it can have changed.
    seen_clock: f64,
}

#[derive(Debug, Clone, Copy)]
struct NativeClockReset {
    at: f64,
    /// Lap clock just before the reset: the completed lap's running time.
    prior_clock: f64,
    /// Lap clock in the frame the reset was seen.
    clock: f64,
}

/// Game seconds within which the counter and the clock reset belong to one line crossing.
const NATIVE_PAIR_WINDOW: f64 = 3.0;
/// Adapter seconds after which an unpaired event is dropped even if the game clock stands
/// still. Pairing is checked first, so a reader stall spanning both events still pairs them,
/// and the EVO adapter's clock excludes pauses.
const NATIVE_PAIR_TIMEOUT: f64 = 3.0;
/// Lap clock up to which a lap has measured nothing yet, as on the grid before the start.
const NATIVE_FRESH_LAP_CLOCK: f64 = 1.0;

#[derive(Debug, Clone)]
struct OutlapSnapshot {
    trace: Vec<f64>,
    last_bin: usize,
    sector: usize,
    sectors: Vec<f64>,
    clean: Vec<bool>,
    trace_trusted: bool,
}

impl Default for PlayerMemo {
    fn default() -> Self {
        Self {
            lap_done: false,
            valid: true,
            next_valid: None,
            lap_time: 0.0,
            sector: 0,
            awaiting_position_wrap: false,
            sectors: Vec::new(),
            clean: Vec::new(),
            sector_pit: false,
            sector_start: 0.0,
            trace: vec![0.0; BINS + 1],
            last_bin: 0,
            best_trace: None,
            last_trace: None,
            trace_trusted: true,
            timing_basis_epoch: None,
            previous_native: None,
            native_seam_crossed: false,
            native_pending_lap: None,
            native_pending_history: None,
            native_clock_reset: None,
            uncounted_outlap_reset: false,
            outlap_snapshot: None,
            best_sector_laps: Vec::new(),
            provisional_trace: ProvisionalTrace::default(),
            corrections: std::collections::VecDeque::new(),
            fuel: crate::fuel::FuelTracker::default(),
            electronics: None,
        }
    }
}

/// Owns the derived [`State`] and updates it from each new [`Input`].
pub struct Session {
    pub state: State,
    session_generation: Option<u64>,
    cars: Vec<CarMemo>,
    player: PlayerMemo,
    /// Cars in the last ranking, to notice the field arriving after the player.
    ranked: usize,
    /// `CarInput::id` of each car, in index order.
    ids: Vec<u32>,
    /// Cars that left, by id, kept in case they come back.
    gone: HashMap<u32, (Car, CarMemo)>,
}

impl Session {
    pub fn new(game: Game, capabilities: Capabilities) -> Self {
        Self {
            state: State {
                game,
                connection: Connection::Connected,
                capabilities,
                t: 0.0,
                track: Default::default(),
                session: SessionInfo {
                    kind: SessionKind::Practice,
                    name: String::new(),
                    duration: 0.0,
                    elapsed: 0.0,
                    time_remaining: 0.0,
                    lap_remaining: 0.0,
                    current_lap: None,
                    fixed_total_laps: None,
                    flag: Default::default(),
                    yellow_sector: 0,
                    pit_window: None,
                    mandatory_stops_left: None,
                    time_of_day: 0.0,
                    best: BTreeMap::new(),
                },
                weather: Weather::default(),
                player: Player::default(),
                cars: Vec::new(),
                order: Vec::new(),
                classes: Vec::new(),
            },
            session_generation: None,
            cars: Vec::new(),
            player: PlayerMemo::default(),
            ranked: 0,
            ids: Vec::new(),
            gone: HashMap::new(),
        }
    }

    /// Whether the game is connected; overlays hide while it isn't.
    pub fn set_connection(&mut self, connection: Connection) {
        if self.state.connection == Connection::Connected && connection != Connection::Connected {
            self.player.fuel.disconnect();
        }
        self.state.connection = connection;
    }

    /// Apply the adapter's latest signals.
    pub fn update(&mut self, input: &Input) {
        if input.player.correction_only {
            self.apply_official_lap(input);
            return;
        }
        // a new session (practice → race, restart): start the bookkeeping over
        let s = &self.state.session;
        let track_changed = self.state.track.name != input.track.name;
        let session_name_changed = s.name != input.session.name;
        let session_generation_changed = self
            .session_generation
            .is_some_and(|generation| generation != input.session.generation);
        let player_lap_counter_reset = input
            .cars
            .get(input.player.car)
            .and_then(|player| {
                self.state
                    .cars
                    .iter()
                    .find(|car| car.is_player)
                    .map(|previous| {
                        player.laps < previous.laps
                            && input.player.best_lap <= 0.0
                            && self.state.player.lap.best > 0.0
                    })
            })
            .unwrap_or(false);
        if !self.cars.is_empty()
            && (s.kind != input.session.kind
                || input.session.elapsed + 5.0 < s.elapsed
                || track_changed
                || session_name_changed
                || session_generation_changed
                || player_lap_counter_reset)
        {
            let (game, caps, connection) = (
                self.state.game,
                self.state.capabilities,
                self.state.connection,
            );
            *self = Session::new(game, caps);
            self.state.connection = connection;
        }
        self.session_generation = Some(input.session.generation);
        self.copy_session(input);
        self.update_cars(input);
        self.update_player(input);
        self.rank(input);
        self.gaps();
        self.relative();
        self.best_laps();
        self.lap_remaining(input);
    }

    fn apply_official_lap(&mut self, input: &Input) {
        let Some(result) = input.player.official_lap.as_ref() else {
            return;
        };
        if self.state.game != Game::Evo
            || self.session_generation != Some(result.epoch)
            || self.player.corrections.contains(&result.fingerprint)
            || result.sector_ms.is_empty()
            || result.sector_ms.len() > 10
            || result.sector_ms.contains(&0)
            || result.sector_ms.iter().map(|&v| u64::from(v)).sum::<u64>()
                != u64::from(result.lap_ms)
        {
            return;
        }
        let matches: Vec<_> = self
            .state
            .player
            .log
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                entry.lap == result.completed_laps
                    && (entry.time * 1000.0 - f64::from(result.lap_ms)).abs() <= 0.5
            })
            .map(|(index, _)| index)
            .collect();
        if matches.len() != 1 {
            return;
        }
        let index = matches[0];
        if self.state.player.log[index].sectors.len() != result.sector_ms.len() {
            return;
        }
        let old = self.state.player.log[index].sectors.clone();
        let corrected: Vec<_> = result
            .sector_ms
            .iter()
            .map(|&ms| f64::from(ms) / 1000.0)
            .collect();
        let entry = &mut self.state.player.log[index];
        entry.sectors.clone_from(&corrected);
        entry.sector_source = SectorSource::Official;
        if index + 1 == self.state.player.log.len() {
            self.state.player.lap.last_sectors.clone_from(&corrected);
        }
        let corrected_lap = self.state.player.log[index].lap;
        let eligible = {
            let entry = &self.state.player.log[index];
            entry.valid && !entry.pit
        };
        let owners = &mut self.player.best_sector_laps;
        if owners.len() != self.state.player.lap.best_sectors.len() {
            owners.resize(self.state.player.lap.best_sectors.len(), None);
        }
        for (sector, &old_time) in old.iter().enumerate() {
            let Some(&best) = self.state.player.lap.best_sectors.get(sector) else {
                continue;
            };
            let clean = eligible && self.state.player.log[index].clean.get(sector) == Some(&true);
            // Only a best this very lap set is replaced by its corrected time. A best from
            // another lap (possibly no longer in the log) stays unless the correction beats it.
            let owned = owners[sector] == Some(corrected_lap) && (best - old_time).abs() <= 1e-9;
            if owned {
                let retained = self
                    .state
                    .player
                    .log
                    .iter()
                    .filter(|entry| {
                        entry.valid
                            && !entry.pit
                            && entry.sector_source != SectorSource::Estimated
                            && entry.clean.get(sector) == Some(&true)
                    })
                    .filter_map(|entry| {
                        let time = *entry.sectors.get(sector)?;
                        (time > 0.0).then_some((time, entry.lap))
                    })
                    .min_by(|a, b| a.0.total_cmp(&b.0));
                match retained {
                    Some((time, lap)) => {
                        self.state.player.lap.best_sectors[sector] = time;
                        owners[sector] = Some(lap);
                    }
                    None if !clean => {
                        self.state.player.lap.best_sectors[sector] = 0.0;
                        owners[sector] = None;
                    }
                    None => {}
                }
            } else if clean && (best == 0.0 || corrected[sector] < best) {
                self.state.player.lap.best_sectors[sector] = corrected[sector];
                owners[sector] = Some(corrected_lap);
            }
        }
        let best = &self.state.player.lap.best_sectors;
        self.state.player.lap.theoretical =
            if !best.is_empty() && best.iter().all(|&time| time > 0.0) {
                best.iter().sum()
            } else {
                0.0
            };
        self.player.corrections.push_back(result.fingerprint);
        if self.player.corrections.len() > HISTORY {
            self.player.corrections.pop_front();
        }
        self.state.t = input.t;
    }

    fn copy_session(&mut self, input: &Input) {
        let s = &mut self.state;
        s.t = input.t;
        if s.track.name != input.track.name
            || s.track.length.to_bits() != input.track.length.to_bits()
            || s.track.x.len() != input.track.x.len()
            || s.track.sectors != input.track.sectors
            || s.track.geometry_sector_starts != input.track.geometry_sector_starts
            || s.track.closed != input.track.closed
            || s.track.geometry_revision != input.track.geometry_revision
            || s.track.timing_progress != input.track.timing_progress
        {
            s.track = input.track.clone();
        }
        if s.classes != input.classes {
            s.classes = input.classes.clone();
        }
        s.weather.clone_from(&input.weather);
        let si = &input.session;
        let so = &mut s.session;
        so.kind = si.kind;
        if so.name != si.name {
            so.name.clone_from(&si.name);
        }
        so.duration = si.duration;
        so.elapsed = si.elapsed;
        so.time_remaining = si
            .time_remaining
            .unwrap_or_else(|| (si.duration - si.elapsed).max(0.0));
        so.lap_remaining = si.lap_remaining.unwrap_or(0.0).max(0.0);
        so.current_lap = si.current_lap.filter(|lap| *lap > 0);
        so.fixed_total_laps = si.fixed_total_laps.filter(|total| {
            so.kind == SessionKind::Race && so.current_lap.is_some_and(|lap| *total >= lap)
        });
        so.flag = si.flag;
        so.yellow_sector = si.yellow_sector;
        so.pit_window = si.pit_window;
        so.mandatory_stops_left = si.mandatory_stops_left;
        so.time_of_day = si.time_of_day;
    }

    fn update_cars(&mut self, input: &Input) {
        if self.ids.len() != input.cars.len()
            || self.ids.iter().zip(&input.cars).any(|(&id, c)| id != c.id)
        {
            self.rekey(input);
        }
        let n = input.cars.len();
        self.state.cars.resize_with(n, Car::default);
        self.cars.resize_with(n, CarMemo::default);
        for (i, ci) in input.cars.iter().enumerate() {
            let car = &mut self.state.cars[i];
            let memo = &mut self.cars[i];
            if !memo.seen
                || car.number != ci.number
                || car.driver != ci.driver
                || car.model != ci.model
            {
                copy_identity(car, ci);
            }
            car.idx = i;
            car.laps = ci.laps;
            car.pct = ci.pct;
            car.dist = ci.laps as f64 + ci.pct;
            car.speed = ci.speed;
            car.x = ci.x;
            car.y = ci.y;
            car.heading = ci.heading;
            car.located = ci.located;
            car.in_pit = ci.in_pit;
            let timing_pit = ci.in_pit && input.track.closed;
            if !input.track.closed {
                car.out_lap = false;
            }
            if car.penalty != ci.penalty {
                car.penalty.clone_from(&ci.penalty);
            }

            if memo.seen {
                // pit lane: entering marks the in-lap, leaving completes a stop and starts the out-lap
                if timing_pit && !memo.in_pit {
                    car.pit_laps.push(ci.laps + 1);
                } else if !timing_pit && memo.in_pit && input.track.closed {
                    car.pit_stops += 1;
                    car.out_lap = true;
                }
                if ci.laps > memo.laps {
                    if ci.last_lap > 0.0 {
                        car.lap_times.push(ci.last_lap);
                        if car.lap_times.len() > HISTORY {
                            car.lap_times.remove(0);
                        }
                        car.last_lap = ci.last_lap;
                        // the player's best only counts valid laps; see `update_player`
                        if !ci.is_player && (car.best_lap == 0.0 || ci.last_lap < car.best_lap) {
                            car.best_lap = ci.last_lap;
                        }
                    }
                    if car.out_lap {
                        car.pit_laps.push(ci.laps);
                        car.out_lap = false;
                    }
                    if self.state.game == Game::Evo && ci.is_player && timing_pit {
                        car.out_lap = true;
                        if !car.pit_laps.contains(&(ci.laps + 1)) {
                            car.pit_laps.push(ci.laps + 1);
                        }
                    }
                    if ci.is_player && ci.last_lap > 0.0 {
                        self.player.lap_done = true;
                    }
                }
            }
            memo.seen = true;
            memo.laps = ci.laps;
            memo.in_pit = timing_pit;
        }
    }

    /// Cars joined or left, so indices moved: keep each car's history with its id.
    fn rekey(&mut self, input: &Input) {
        let mut by_id = std::mem::take(&mut self.gone);
        let old = self.state.cars.drain(..).zip(self.cars.drain(..));
        for (&id, (car, memo)) in self.ids.iter().zip(old) {
            by_id.insert(id, (car, memo));
        }
        for ci in &input.cars {
            let (car, memo) = by_id.remove(&ci.id).unwrap_or_default();
            self.state.cars.push(car);
            self.cars.push(memo);
        }
        self.ids = input.cars.iter().map(|c| c.id).collect();
        self.gone = by_id;
    }

    fn update_player(&mut self, input: &Input) {
        let acc = self.state.game == Game::Acc;
        let pi = &input.player;
        let idx = pi.car;
        let sectors = input.track.sectors.len().max(1);
        let m = &mut self.player;
        let p = &mut self.state.player;
        let t = input.t;
        if m.sectors.len() != sectors {
            m.sectors = vec![0.0; sectors];
            m.clean = vec![false; sectors];
            p.lap.theoretical = 0.0;
            p.lap.sectors = vec![0.0; sectors];
            p.lap.sector_state = vec![SectorState::Pending; sectors];
            p.lap.best_sectors = vec![0.0; sectors];
            m.best_sector_laps = vec![None; sectors];
            p.lap.last_sectors = vec![0.0; sectors];
            p.lap.sector_deltas = vec![None; sectors];
            p.lap.last_sector_state = vec![SectorState::Pending; sectors];
            p.lap.last_sector_deltas = vec![None; sectors];
            // Out-lap measurements split by the old sector layout cannot be restored.
            m.outlap_snapshot = None;
        }

        // physics and electronics, straight through
        p.car = idx;
        p.speed = pi.speed;
        p.gear = pi.gear;
        p.rpm = pi.rpm;
        p.max_rpm = pi.max_rpm;
        p.shift_rpm = pi.shift_rpm;
        p.throttle = pi.throttle;
        p.brake = pi.brake;
        p.clutch = pi.clutch;
        p.steer = pi.steer;
        let slip_angles_deg = pi
            .slip_angles_deg
            .filter(|angles| angles.iter().all(|angle| angle.is_finite()));
        p.slip_angles_deg = slip_angles_deg;
        p.slip_balance_deg = slip_angles_deg.map(|angles| {
            let front = angles[0].abs() * 0.5 + angles[1].abs() * 0.5;
            let rear = angles[2].abs() * 0.5 + angles[3].abs() * 0.5;
            rear - front
        });
        p.abs_active = pi.abs_active;
        p.tc_active = pi.tc_active;
        let now = (pi.tc, pi.tc2, pi.abs, pi.bb, pi.map);
        if let Some(prev) = m.electronics
            && prev != now
        {
            p.changed = if prev.0 != now.0 {
                "tc"
            } else if prev.1 != now.1 {
                "tc2"
            } else if prev.2 != now.2 {
                "abs"
            } else if prev.3 != now.3 {
                "bb"
            } else {
                "map"
            }
            .into();
            p.changed_at = t;
        }
        m.electronics = Some(now);
        (p.tc, p.tc2, p.abs, p.bb, p.map) = now;
        p.tyres.clone_from(&pi.tyres);

        let lap_fuel = m.fuel.update(input, self.state.game);

        let Some(car_in) = input.cars.get(idx) else {
            return;
        };
        let car = &mut self.state.cars[idx];
        let lap = &mut p.lap;
        let timing_trusted = pi.evo_timing.as_ref().is_none_or(|timing| {
            timing.origin_confirmed && timing.sectors_confirmed && timing.continuous
        });
        if let Some(timing) = pi.evo_timing.as_ref() {
            if m.timing_basis_epoch
                .is_some_and(|epoch| epoch != timing.basis_epoch)
            {
                if !m.lap_done && m.native_pending_lap.is_none() {
                    m.trace.fill(0.0);
                    m.last_bin = 0;
                    m.sectors.fill(0.0);
                    m.clean.fill(false);
                    m.sector = pi.sector.min(sectors - 1);
                    // A lap whose clock has barely run (the grid, a fresh start) has nothing
                    // measured under the old basis, so it is judged by the new one alone.
                    // Mid-lap, the restarted trace misses the lap so far and stays untrusted.
                    if pi.lap_time <= NATIVE_FRESH_LAP_CLOCK {
                        m.trace_trusted = true;
                    }
                }
                // A set-aside out lap was measured under the old basis.
                if let Some(snapshot) = &mut m.outlap_snapshot {
                    snapshot.trace_trusted = false;
                }
                m.previous_native = None;
                m.native_seam_crossed = false;
            }
            m.timing_basis_epoch = Some(timing.basis_epoch);
            m.trace_trusted &= timing_trusted;
        }
        if pi
            .evo_timing
            .as_ref()
            .is_some_and(|timing| !timing.origin_confirmed)
            && m.provisional_trace.start_origin.is_none()
            && m.previous_native.is_some_and(|previous| {
                previous.phase > 0.8 && car_in.pct < 0.2 && pi.lap_time > previous.clock
            })
        {
            m.native_seam_crossed = true;
        }
        // something to measure the delta against: the game's own delta or a best lap trace
        let reference = pi.delta.is_some() || m.best_trace.is_some();
        m.sector_pit |= car_in.in_pit && input.track.closed;

        // lap completed: log it, then reset the per-lap bookkeeping
        // the lap clock restarting means the line too: what the game says about validity from
        // here belongs to the new lap, even before the lap count goes up
        let clock_reset = pi.lap_time + 1.0 < m.lap_time;
        if let Some(timing) = &pi.evo_timing {
            let provisional = &mut m.provisional_trace;
            if clock_reset {
                let origin = provisional.start_origin;
                provisional.pending = origin
                    .filter(|_| provisional.complete)
                    .map(|origin| (origin, std::mem::take(&mut provisional.samples)));
                provisional.samples.clear();
                provisional.complete = !car_in.in_pit && pi.lap_time <= 0.25;
                provisional.start_origin =
                    (timing.origin_confirmed && !car_in.in_pit).then_some(0.0);
                provisional.start_sample =
                    (!car_in.in_pit && pi.lap_time <= 0.15).then_some((car_in.pct, pi.lap_time));
            } else if car_in.in_pit || (!timing.continuous && !provisional.samples.is_empty()) {
                provisional.complete = false;
            }
            if provisional.start_origin.is_none()
                && provisional.complete
                && timing.continuous
                && let Some((first_pct, first_clock)) = provisional.start_sample
                && pi.lap_time > first_clock
                && pi.lap_time <= 0.25
            {
                let elapsed = pi.lap_time - first_clock;
                let movement = (car_in.pct - first_pct + 0.5).rem_euclid(1.0) - 0.5;
                if elapsed <= 0.15
                    && movement >= 0.0
                    && movement / elapsed * input.track.length <= 360.0
                {
                    provisional.start_origin =
                        Some((first_pct - movement * first_clock / elapsed).rem_euclid(1.0));
                }
            }
            if provisional.samples.is_empty() && pi.lap_time <= 0.25 && !car_in.in_pit {
                provisional.complete = true;
            }
            if provisional.complete && provisional.samples.len() < 100_000 {
                provisional.samples.push((car_in.pct, pi.lap_time));
            }
        }
        if pi.evo_timing.is_some() {
            if car_in.in_pit {
                m.native_pending_lap = None;
                m.native_clock_reset = None;
            } else if clock_reset {
                m.native_clock_reset = Some(NativeClockReset {
                    at: input.t,
                    prior_clock: m.lap_time,
                    clock: pi.lap_time,
                });
            }
        }
        if clock_reset {
            m.next_valid = Some(true);
            m.native_seam_crossed = false;
            m.uncounted_outlap_reset = pi.evo_timing.is_some() && car.out_lap && !car_in.in_pit;
            m.outlap_snapshot = None;
            if m.uncounted_outlap_reset {
                // EVO may not count this out lap, and then the new lap starts here. Keep the
                // out lap's measurements in case the counter follows after all.
                m.outlap_snapshot = Some(OutlapSnapshot {
                    trace: m.trace.clone(),
                    last_bin: m.last_bin,
                    sector: m.sector,
                    sectors: m.sectors.clone(),
                    clean: m.clean.clone(),
                    trace_trusted: m.trace_trusted,
                });
                m.trace.fill(0.0);
                m.last_bin = 0;
                m.sector = 0;
                m.sectors.fill(0.0);
                m.clean.fill(false);
                m.native_seam_crossed = false;
                m.trace_trusted = pi
                    .evo_timing
                    .as_ref()
                    .is_some_and(|timing| timing.origin_confirmed && timing.sectors_confirmed);
            }
            // ACC does not count the initial outlap. Its first line crossing starts lap 1
            // without advancing completed laps, so do not mark that flying lap as a pit lap.
            if self.state.game == Game::Acc
                && car_in.laps == 0
                && car.out_lap
                && !car_in.in_pit
                && car_in.pct < 0.1
            {
                car.out_lap = false;
                car.pit_laps.retain(|&lap| lap != 1);
            }
        }
        let previous_clock = m.lap_time;
        m.lap_time = pi.lap_time;

        let counted = std::mem::take(&mut m.lap_done);
        let lap_completed = if pi.evo_timing.is_some() {
            if counted {
                m.native_pending_lap = Some(NativeCounter {
                    at: input.t,
                    clock: previous_clock,
                    seen_clock: pi.lap_time,
                });
                if !car_in.in_pit {
                    m.native_pending_history = Some(LapEntry {
                        lap: car.laps,
                        time: car.last_lap,
                        sectors: vec![0.0; sectors],
                        sector_source: SectorSource::Estimated,
                        clean: vec![false; sectors],
                        valid: m.valid,
                        fuel: lap_fuel,
                        pit: car.pit_laps.contains(&car.laps),
                    });
                }
            }
            // EVO can publish the completed lap time a frame after its counter: the counter
            // frame recorded the lap before. Take the new time while the counter is pending.
            if m.native_pending_lap.is_some()
                && car_in.laps == car.laps
                && car_in.last_lap > 0.0
                && car_in.last_lap != car.last_lap
            {
                car.last_lap = car_in.last_lap;
                if let Some(time) = car.lap_times.last_mut() {
                    *time = car_in.last_lap;
                }
                if let Some(entry) = &mut m.native_pending_history {
                    entry.time = car_in.last_lap;
                }
            }
            // Game seconds between the two events, by whichever came first: the least the
            // frames they were seen in allow, so a reader stall before either one does not
            // count as time between them.
            let pair_gap =
                m.native_pending_lap
                    .zip(m.native_clock_reset)
                    .map(|(counter, reset)| {
                        if counter.at == reset.at {
                            0.0
                        } else if counter.at > reset.at {
                            counter.clock - reset.clock
                        } else {
                            reset.prior_clock - counter.seen_clock
                        }
                    });
            let in_window = pair_gap.is_some_and(|gap| (-0.5..=NATIVE_PAIR_WINDOW).contains(&gap));
            let paired = in_window
                && m.native_clock_reset
                    .is_some_and(|reset| (car.last_lap - reset.prior_clock).abs() <= 1.0);
            // Within the window only the completed lap time can disagree, and EVO can publish
            // it a frame late: keep waiting for it until the timeout.
            let counter_expired = !paired
                && m.native_pending_lap.is_some_and(|counter| {
                    (pair_gap.is_some() && !in_window)
                        || pi.lap_time - counter.seen_clock > NATIVE_PAIR_WINDOW
                        || input.t - counter.at > NATIVE_PAIR_TIMEOUT
                });
            if counter_expired {
                m.native_pending_lap = None;
                if let Some(entry) = m.native_pending_history.take() {
                    p.log.push(entry);
                    if p.log.len() > HISTORY {
                        p.log.remove(0);
                    }
                    p.stint_laps += 1;
                }
            }
            if !paired
                && m.native_clock_reset.is_some_and(|reset| {
                    pi.lap_time - reset.clock > NATIVE_PAIR_WINDOW
                        || input.t - reset.at > NATIVE_PAIR_TIMEOUT
                })
            {
                m.native_clock_reset = None;
            }
            let pit_completed = counted && car_in.in_pit;
            if paired || pit_completed {
                // A counted out lap: its measurements were set aside at the clock reset.
                if paired && m.uncounted_outlap_reset {
                    match m
                        .outlap_snapshot
                        .take()
                        .filter(|snapshot| snapshot.sectors.len() == sectors)
                    {
                        Some(snapshot) => {
                            m.trace = snapshot.trace;
                            m.last_bin = snapshot.last_bin;
                            m.sector = snapshot.sector;
                            m.sectors = snapshot.sectors;
                            m.clean = snapshot.clean;
                            m.trace_trusted = snapshot.trace_trusted;
                        }
                        // The sector layout changed since: what is left is not this lap's.
                        None => m.trace_trusted = false,
                    }
                }
                m.native_pending_lap = None;
                m.native_pending_history = None;
                m.native_clock_reset = None;
                m.uncounted_outlap_reset = false;
                m.outlap_snapshot = None;
            }
            paired || pit_completed
        } else {
            counted
        };
        if lap_completed {
            m.native_seam_crossed = false;
            m.awaiting_position_wrap =
                pi.evo_timing.is_none() && input.track.closed && car_in.pct > 0.5;
            let lt = car.last_lap;
            let pit = car.pit_laps.contains(&car.laps);
            let done: f64 = m.sectors[..sectors - 1].iter().sum();
            m.sectors[sectors - 1] = lt - done;
            if pi.evo_timing.is_some()
                && (!m.sectors[sectors - 1].is_finite() || m.sectors[sectors - 1] <= 0.0)
            {
                m.sectors[sectors - 1] = 0.0;
                m.trace_trusted = false;
            }
            let clean = m.valid && !m.sector_pit && !car.out_lap && !pit;
            m.clean[sectors - 1] = clean;
            if close_sector(
                lap,
                sectors - 1,
                m.sectors[sectors - 1],
                clean && timing_trusted && m.trace_trusted,
            ) {
                m.best_sector_laps[sectors - 1] = Some(car.laps);
            }
            m.trace[BINS] = lt;
            // The last sampled position can be a little short of the line because the game
            // resets lap time and increments its lap counter before the adapter's position
            // wraps. Interpolate that small unobserved tail to the measured lap time instead
            // of leaving zeroes there (which produce a lap-sized delta near the finish).
            let last = m.last_bin.min(BINS - 1);
            let from = m.trace[last];
            for (bin, trace_time) in m.trace.iter_mut().enumerate().take(BINS + 1).skip(last + 1) {
                let fraction = (bin - last) as f64 / (BINS - last) as f64;
                *trace_time = from + (lt - from) * fraction;
            }
            let trace = Trace {
                t: std::mem::replace(&mut m.trace, vec![0.0; BINS + 1]),
            };
            let provisional_trace =
                m.provisional_trace
                    .pending
                    .take()
                    .and_then(|(origin, samples)| {
                        ProvisionalTrace::build(&samples, origin, lt).map(|trace| (origin, trace))
                    });
            if m.valid {
                // laps into or out of the pits don't set a best lap (as in ACC)
                let is_best = lap.best == 0.0 || lt < lap.best;
                let reported_best_matches = pi.best_lap > 0.0 && (pi.best_lap - lt).abs() <= 0.005;
                if !pit && is_best {
                    lap.best = lt;
                }
                if !pit
                    && m.trace_trusted
                    && (is_best || (m.best_trace.is_none() && reported_best_matches))
                {
                    lap.best = lt;
                    m.best_trace = Some(trace.clone());
                    m.provisional_trace.origin = None;
                } else if !pit
                    && (is_best || (m.best_trace.is_none() && reported_best_matches))
                    && let Some((origin, provisional)) = provisional_trace
                {
                    lap.best = lt;
                    m.provisional_trace.origin = Some(origin);
                    m.best_trace = Some(provisional);
                }
            }
            if m.trace_trusted {
                m.last_trace = Some(trace);
            }
            lap.last = lt;
            lap.last_sectors.clone_from(&m.sectors);
            car.best_lap = lap.best;
            p.log.push(LapEntry {
                lap: car.laps,
                time: lt,
                sectors: m.sectors.clone(),
                sector_source: if pi.evo_timing.is_some() && m.trace_trusted {
                    SectorSource::Native
                } else {
                    SectorSource::Estimated
                },
                clean: m.clean.clone(),
                valid: m.valid,
                fuel: lap_fuel,
                pit,
            });
            if p.log.len() > HISTORY {
                p.log.remove(0);
            }
            p.stint_laps += 1;
            m.valid = m.next_valid.take().unwrap_or(true);
            m.sector = 0;
            m.last_bin = 0;
            m.sectors.iter_mut().for_each(|s| *s = 0.0);
            m.clean.iter_mut().for_each(|c| *c = false);
            m.sector_pit = car_in.in_pit && input.track.closed;
            // the last sector's delta is the running one from just before the line
            lap.last_sector_state.clone_from(&lap.sector_state);
            lap.last_sector_deltas.clone_from(&lap.sector_deltas);
            m.sector_start = 0.0;
            m.trace_trusted = pi
                .evo_timing
                .as_ref()
                .is_none_or(|timing| timing.origin_confirmed && timing.sectors_confirmed);
            lap.sector_deltas.iter_mut().for_each(|d| *d = None);
            lap.sector_state
                .iter_mut()
                .for_each(|s| *s = SectorState::Pending);
        }

        // Apply a game-reported best after processing a just-completed lap so that the core
        // still recognizes a new personal best and captures its delta trace.
        if pi.best_lap > 0.0 && (lap.best == 0.0 || pi.best_lap < lap.best) {
            lap.best = pi.best_lap;
            car.best_lap = lap.best;
        }

        // validity is latched: once invalid, the lap stays invalid
        let mut restarted_without_line = false;
        match &mut m.next_valid {
            // no lap counted for a while: the clock restarted without crossing the line
            // (back to the pits, session reset), so the new lap is the one running
            Some(v) if pi.lap_time > NEXT_LAP_WAIT && m.native_clock_reset.is_none() => {
                let uncounted_outlap = m.uncounted_outlap_reset && car.out_lap;
                m.outlap_snapshot = None;
                if uncounted_outlap {
                    car.out_lap = false;
                    car.pit_laps.retain(|&lap| lap != car_in.laps + 1);
                }
                m.uncounted_outlap_reset = false;
                m.valid = *v && pi.lap_valid;
                m.next_valid = None;
                restarted_without_line = true;
                m.awaiting_position_wrap = false;
                m.sector = if uncounted_outlap && pi.evo_timing.is_some() {
                    0
                } else {
                    pi.sector.min(sectors - 1)
                };
                m.sectors.fill(0.0);
                m.clean.fill(false);
                m.sector_pit = car_in.in_pit && input.track.closed;
                if !uncounted_outlap {
                    m.trace.fill(0.0);
                    m.last_bin = 0;
                }
                lap.sectors.fill(0.0);
                lap.sector_state.fill(SectorState::Pending);
                lap.sector_deltas.fill(None);
            }
            Some(v) => *v &= pi.lap_valid,
            None => m.valid &= pi.lap_valid,
        }
        lap.valid = m.next_valid.unwrap_or(m.valid);

        // back to an earlier sector with no time in the splits so far: the car stood behind
        // the line (grid, standing start) and has now crossed it, so the lap starts here.
        // At a normal line crossing the sector index can drop a frame before the lap counts;
        // those splits hold real times and are logged with the lap.
        if !m.native_seam_crossed
            && (pi.evo_timing.is_none() || clock_reset)
            && pi.sector < m.sector
            && m.sectors[..m.sector].iter().sum::<f64>() < 1.0
        {
            m.sector = pi.sector;
            m.sectors.iter_mut().for_each(|s| *s = 0.0);
            m.clean.iter_mut().for_each(|c| *c = false);
            m.sector_pit = car_in.in_pit && input.track.closed;
            lap.sector_state
                .iter_mut()
                .for_each(|s| *s = SectorState::Pending);
            m.trace.iter_mut().for_each(|t| *t = 0.0);
            m.last_bin = 0;
            m.sector_start = 0.0;
            lap.sector_deltas.iter_mut().for_each(|d| *d = None);
        }

        // time-at-position trace, and the delta: the game's when it reports one
        // EVO can report the completed lap count before its projected position wraps from
        // the end of the track to the start. Treat stale end-of-lap positions as 0 until
        // they wrap, or they can fill the trace and finish sectors with the reset clock.
        if m.awaiting_position_wrap && car_in.pct <= 0.5 {
            m.awaiting_position_wrap = false;
        }
        let stale_position = m.awaiting_position_wrap;
        let provisional_timing = pi
            .evo_timing
            .as_ref()
            .is_some_and(|timing| !timing.origin_confirmed);
        let provisional_sector = m.provisional_trace.start_origin.map(|origin| {
            let phase = (car_in.pct - origin).rem_euclid(1.0);
            let phase = if pi.lap_time < 2.0 && phase > 0.95 {
                0.0
            } else if m.sector == sectors - 1 && phase < 0.05 && pi.lap_time > 2.0 {
                1.0
            } else {
                phase
            };
            input
                .track
                .sectors
                .iter()
                .rposition(|&start| phase >= start)
                .unwrap_or(0)
        });
        let sector = if stale_position
            || m.next_valid.is_some()
            || m.native_seam_crossed
            || (pi.evo_timing.is_some()
                && !provisional_timing
                && !lap_completed
                && !clock_reset
                && pi.sector < m.sector)
        {
            m.sector
        } else if provisional_timing {
            provisional_sector.unwrap_or_else(|| {
                if m.provisional_trace.start_sample.is_some() {
                    m.sector
                } else {
                    pi.sector
                }
            })
        } else {
            pi.sector
        };
        let pct = if stale_position { 0.0 } else { car_in.pct };
        let bin = ((pct * BINS as f64) as usize).min(BINS - 1);
        if bin >= m.last_bin {
            for b in m.last_bin..=bin {
                m.trace[b] = pi.lap_time;
            }
            m.last_bin = bin;
        }
        lap.current = pi.lap_time;
        let mut delta_pct = m
            .provisional_trace
            .origin
            .map_or(pct, |origin| (pct - origin).rem_euclid(1.0));
        if m.provisional_trace.origin.is_some() {
            if pi.lap_time < 2.0 && delta_pct > 0.9 {
                delta_pct = 0.0;
            } else if lap.best > 0.0 && pi.lap_time > lap.best * 0.8 && delta_pct < 0.1 {
                delta_pct = 1.0;
            }
        }
        lap.delta = match (pi.delta, &m.best_trace) {
            (Some(d), _) => d,
            (None, Some(best)) => pi.lap_time - best.at(delta_pct),
            (None, None) => 0.0,
        };
        let reference_time = if pi.delta.is_some() {
            lap.best
        } else {
            m.best_trace.as_ref().map_or(0.0, Trace::lap_time)
        };
        lap.predicted = if reference && reference_time > 0.0 {
            reference_time + lap.delta
        } else {
            0.0
        };
        lap.delta_last = m
            .last_trace
            .as_ref()
            .map_or(0.0, |tr| pi.lap_time - tr.at(pct));
        if restarted_without_line {
            m.sector_start = lap.delta;
        }
        // sector splits, measured from the running lap time
        if !lap_completed && sector > m.sector && sector < sectors {
            for k in m.sector..sector {
                let before: f64 = m.sectors[..k].iter().sum();
                let native_crossing = pi.evo_timing.as_ref().and_then(|timing| {
                    let previous = m.previous_native?;
                    let boundary = *input.track.sectors.get(k + 1)?;
                    let dt = input.t - previous.at;
                    if !timing_trusted
                        || !previous.continuous
                        || previous.basis != timing.basis_epoch
                        || previous.laps != car_in.laps
                        || previous.sector != k
                        || sector != k + 1
                        || dt <= 0.0
                        || dt > 0.25
                        || pi.lap_time <= previous.clock
                        || previous.phase >= boundary
                        || car_in.pct < boundary
                        || car_in.pct <= previous.phase
                    {
                        return None;
                    }
                    let fraction = (boundary - previous.phase) / (car_in.pct - previous.phase);
                    Some(previous.clock + fraction * (pi.lap_time - previous.clock))
                });
                if pi.evo_timing.is_some() && native_crossing.is_none() {
                    m.trace_trusted = false;
                }
                m.sectors[k] = native_crossing.unwrap_or(pi.lap_time) - before;
                // a skipped split (a sector index jump) has no real time of its own
                let clean = m.valid && !m.sector_pit && !car.out_lap && k == m.sector;
                m.clean[k] = clean;
                if close_sector(
                    lap,
                    k,
                    m.sectors[k],
                    clean
                        && timing_trusted
                        && m.trace_trusted
                        && (pi.evo_timing.is_none() || native_crossing.is_some()),
                ) {
                    // The running lap is logged under the next completed-lap count.
                    m.best_sector_laps[k] = Some(car_in.laps + 1);
                }
                // time gained since the last split goes to the sector just left
                lap.sector_deltas[k] =
                    (reference && k == m.sector).then_some(lap.delta - m.sector_start);
            }
            m.sector = sector;
            m.sector_start = lap.delta;
            m.sector_pit = car_in.in_pit && input.track.closed;
        }
        // the running sector (not on the frame the index already dropped at the line)
        if lap_completed && m.sector < sectors {
            // The new lap begins in sector 0 even if the adapter's position is still at
            // the end of the previous lap. Keep its initial delta available to the HUD.
            lap.sector_deltas[m.sector] = reference.then_some(lap.delta - m.sector_start);
        } else if sector == m.sector && m.sector < sectors {
            lap.sector_deltas[m.sector] = reference.then_some(lap.delta - m.sector_start);
        }
        lap.sector = if lap_completed { m.sector } else { sector };
        lap.sectors.clone_from(&m.sectors);
        m.previous_native = pi.evo_timing.as_ref().map(|timing| NativeTimingPoint {
            at: input.t,
            clock: pi.lap_time,
            phase: car_in.pct,
            sector: pi.sector,
            laps: car_in.laps,
            basis: timing.basis_epoch,
            continuous: timing.continuous,
        });

        // pit stops: a completed stop starts a new stint
        if car.pit_stops > p.pit_stops {
            p.pit_stops = car.pit_stops;
            p.stint_laps = 0;
        }

        m.fuel.publish(input, &mut p.fuel, acc);
    }

    fn rank(&mut self, input: &Input) {
        // start positions follow the grid until the race starts, and are taken again when
        // the field shows up after the player alone (other cars' data can arrive later)
        let ses = &self.state.session;
        let grid = ses.kind == SessionKind::Race && ses.elapsed <= 0.0;
        let field_arrived = self.ranked <= 1 && input.cars.len() > 1;
        self.ranked = input.cars.len();
        let game = self.state.game;
        let cars = &mut self.state.cars;
        let order = &mut self.state.order;
        order.clear();
        order.extend(0..cars.len());
        if input.cars.iter().all(|c| c.position.is_some()) && !input.cars.is_empty() {
            order.sort_by_key(|&i| input.cars[i].position);
        } else {
            order.sort_by(|&a, &b| cars[b].dist.total_cmp(&cars[a].dist));
        }
        let mut class_count: BTreeMap<&str, u32> = BTreeMap::new();
        for (k, &i) in order.iter().enumerate() {
            let car = &mut cars[i];
            car.pos = input.cars[i].position.unwrap_or_else(|| {
                if game == Game::Evo && input.cars[i].is_player {
                    0
                } else {
                    k as u32 + 1
                }
            });
            let n = class_count.entry(input.cars[i].cls.as_str()).or_insert(0);
            *n += 1;
            car.class_pos = *n;
            if car.start_pos == 0 || grid || field_arrived {
                car.start_pos = car.pos;
            }
        }
    }

    /// The pace trace used to turn distances into time: the player's best lap when known.
    fn reference(&self) -> Trace {
        if let Some(t) = self
            .player
            .best_trace
            .as_ref()
            .or(self.player.last_trace.as_ref())
        {
            return t.clone();
        }
        let mut laps: Vec<f64> = self
            .state
            .cars
            .iter()
            .map(|c| c.best_lap)
            .filter(|&t| t > 0.0)
            .collect();
        laps.sort_by(f64::total_cmp);
        Trace::linear(laps.get(laps.len() / 2).copied().unwrap_or(FALLBACK_LAP))
    }

    fn gaps(&mut self) {
        let reference = self.reference();
        let ref_lap = reference.lap_time();
        let cars = &mut self.state.cars;
        let mut leader: BTreeMap<String, usize> = BTreeMap::new();
        let mut ahead: BTreeMap<String, usize> = BTreeMap::new();
        for &i in &self.state.order {
            let (cls, dist, best) = (cars[i].cls.clone(), cars[i].dist, cars[i].best_lap);
            // time gaps at this car's own pace
            let scale = if best > 0.0 { best / ref_lap } else { 1.0 };
            let gap = |other: f64| (reference.time_to(other) - reference.time_to(dist)) * scale;
            let l = *leader.entry(cls.clone()).or_insert(i);
            let lead_dist = cars[l].dist;
            let ahead_dist = ahead.get(&cls).map(|&a| cars[a].dist);
            let car = &mut cars[i];
            car.gap_leader = if l == i { 0.0 } else { gap(lead_dist) };
            car.laps_down = (lead_dist - dist + 1e-9).floor().max(0.0) as u32;
            match ahead_dist {
                Some(d) => {
                    car.gap_ahead = gap(d);
                    car.laps_ahead = (d - dist + 1e-9).floor().max(0.0) as u32;
                }
                None => {
                    car.gap_ahead = 0.0;
                    car.laps_ahead = 0;
                }
            }
            ahead.insert(cls, i);
        }
    }

    fn relative(&mut self) {
        let reference = self.reference();
        let length = self.state.track.length;
        let pi = self.state.player.car;
        let Some(p) = self.state.cars.get(pi).cloned() else {
            return;
        };
        // player's right-hand side in world space
        let (rx, ry) = (-p.heading.sin() as f64, p.heading.cos() as f64);
        for car in &mut self.state.cars {
            let diff = car.dist - p.dist;
            let w = diff - diff.round();
            car.rel_meters = w * length;
            car.rel_gap = reference.time_to(p.dist + w) - reference.time_to(p.dist);
            car.rel_laps = (diff - w).round() as i32;
            car.rel_lateral = (car.x - p.x) as f64 * rx + (car.y - p.y) as f64 * ry;
        }
    }

    fn best_laps(&mut self) {
        let best = &mut self.state.session.best;
        best.values_mut().for_each(|b| *b = BestLap::default());
        for car in &self.state.cars {
            if car.best_lap <= 0.0 {
                continue;
            }
            let b = best.entry(car.cls.clone()).or_default();
            if b.time == 0.0 || car.best_lap < b.time {
                *b = BestLap {
                    time: car.best_lap,
                    car: Some(car.idx),
                };
            }
        }
    }

    fn lap_remaining(&mut self, input: &Input) {
        let s = &mut self.state;
        let Some(car) = s.cars.get(s.player.car) else {
            return;
        };
        if let Some(laps) = input.session.lap_remaining {
            s.session.lap_remaining = laps.max(0.0);
        } else {
            let lap = &s.player.lap;
            let reference = [lap.best, lap.last, car.best_lap]
                .into_iter()
                .find(|&t| t > 0.0)
                .unwrap_or(FALLBACK_LAP);
            let rest = 1.0 - car.pct;
            s.session.lap_remaining = if s.session.kind == SessionKind::Race
                && s.session.duration > 0.0
            {
                rest + ((s.session.time_remaining - rest * reference).max(0.0) / reference).ceil()
            } else {
                0.0
            };
        }
    }
}

fn copy_identity(car: &mut Car, ci: &CarInput) {
    car.number = ci.number;
    car.driver.clone_from(&ci.driver);
    car.short.clone_from(&ci.short);
    car.team.clone_from(&ci.team);
    car.model.clone_from(&ci.model);
    car.cls.clone_from(&ci.cls);
    car.cat.clone_from(&ci.cat);
    car.nat.clone_from(&ci.nat);
    car.is_player = ci.is_player;
}

/// Finish sector `k` in `time`: its color, and a new best sector if it was driven clean.
/// Close sector `k` of the running lap; returns whether it set a new best sector.
fn close_sector(lap: &mut Lap, k: usize, time: f64, clean: bool) -> bool {
    if !clean || !time.is_finite() || time <= 0.0 {
        lap.sector_state[k] = SectorState::Invalid;
        return false;
    }
    lap.sector_state[k] = if lap.best_sectors[k] == 0.0 || time < lap.best_sectors[k] {
        SectorState::Sb
    } else {
        SectorState::Slower
    };
    if lap.best_sectors[k] == 0.0 || time < lap.best_sectors[k] {
        lap.best_sectors[k] = time;
        lap.theoretical = if lap.best_sectors.iter().all(|&s| s > 0.0) {
            lap.best_sectors.iter().sum()
        } else {
            0.0
        };
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{PlayerInput, SessionInput};
    use crate::model::{Flag, Track};

    fn input(cars: Vec<CarInput>) -> Input {
        Input {
            t: 0.0,
            track: Track {
                name: "Test".into(),
                length: 1000.0,
                sectors: vec![0.0, 0.5],
                x: vec![],
                y: vec![],
                ..Track::default()
            },
            session: SessionInput {
                generation: 0,
                kind: SessionKind::Race,
                name: "Race".into(),
                duration: 600.0,
                elapsed: 0.0,
                time_remaining: None,
                lap_remaining: None,
                current_lap: None,
                fixed_total_laps: None,
                flag: Flag::Green,
                yellow_sector: 0,
                pit_window: None,
                mandatory_stops_left: None,
                time_of_day: 0.0,
            },
            weather: Weather::default(),
            player: PlayerInput {
                car: 0,
                fuel: 50.0,
                fuel_capacity: 100.0,
                lap_valid: true,
                ..Default::default()
            },
            cars,
            classes: vec!["GT3".into()],
        }
    }

    fn car(idx: usize, laps: u32, pct: f64) -> CarInput {
        CarInput {
            idx,
            id: idx as u32,
            number: idx as u32 + 1,
            cls: "GT3".into(),
            is_player: idx == 0,
            laps,
            pct,
            ..Default::default()
        }
    }

    #[test]
    fn same_track_sector_changes_reach_state_without_resetting_the_session() {
        let mut session = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.1)]);
        session.update(&inp);
        session.state.player.lap.best = 91.0;
        inp.t = 0.1;
        inp.track.sectors = vec![0.0, 0.31, 0.69];
        session.update(&inp);
        assert_eq!(session.state.track.sectors, [0.0, 0.31, 0.69]);
        assert_eq!(session.state.player.lap.best, 91.0);
    }

    #[test]
    fn provisional_evo_sectors_do_not_become_personal_bests() {
        let mut session = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.0)]);
        inp.player.evo_timing = Some(crate::input::EvoTiming::default());
        session.update(&inp);
        drive(&mut session, &mut inp, 1, 100.0, 1000, 0.0);
        assert!(
            session
                .state
                .player
                .lap
                .best_sectors
                .iter()
                .all(|&time| time == 0.0)
        );
    }

    #[test]
    fn provisional_native_seam_does_not_restart_the_timed_lap() {
        let mut session = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.65)]);
        inp.track.sectors = vec![0.0, 1.0 / 3.0, 2.0 / 3.0];
        inp.player.evo_timing = Some(crate::input::EvoTiming {
            continuous: true,
            ..Default::default()
        });
        inp.player.lap_valid = true;
        inp.player.lap_time = 65.0;
        inp.player.sector = 1;
        session.update(&inp);
        inp.t += 0.1;
        inp.cars[0].pct = 0.9;
        inp.player.lap_time = 90.0;
        inp.player.sector = 2;
        session.update(&inp);
        inp.t += 0.1;
        inp.cars[0].pct = 0.01;
        inp.player.lap_time = 90.1;
        inp.player.sector = 0;
        session.update(&inp);
        assert_eq!(session.state.player.lap.sector, 2);
        assert!(session.state.player.log.is_empty());
        assert!(
            session
                .state
                .player
                .lap
                .best_sectors
                .iter()
                .all(|&time| time == 0.0)
        );
    }

    #[test]
    fn evo_lap_counter_waits_for_the_player_clock_reset() {
        let mut session = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.9)]);
        inp.player.evo_timing = Some(crate::input::EvoTiming::default());
        inp.player.lap_valid = true;
        inp.player.lap_time = 99.8;
        session.update(&inp);
        inp.t += 0.1;
        inp.cars[0].laps = 1;
        inp.cars[0].last_lap = 100.0;
        inp.player.lap_time = 99.9;
        session.update(&inp);
        assert!(session.state.player.log.is_empty());
        inp.t += 0.1;
        inp.player.lap_time = 0.05;
        inp.cars[0].pct = 0.02;
        session.update(&inp);
        assert_eq!(session.state.player.log.len(), 1);
        assert_eq!(session.state.player.log[0].time, 100.0);
    }

    #[test]
    fn evo_clock_reset_waits_for_the_player_lap_counter() {
        let mut session = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.9)]);
        inp.player.evo_timing = Some(crate::input::EvoTiming::default());
        inp.player.lap_valid = true;
        inp.player.lap_time = 99.9;
        session.update(&inp);
        inp.t += 0.1;
        inp.player.lap_time = 0.05;
        inp.cars[0].pct = 0.02;
        session.update(&inp);
        assert!(session.state.player.log.is_empty());
        inp.t += 0.1;
        inp.player.lap_time = 0.15;
        inp.cars[0].laps = 1;
        inp.cars[0].last_lap = 100.0;
        session.update(&inp);
        assert_eq!(session.state.player.log.len(), 1);
        assert_eq!(session.state.player.log[0].time, 100.0);
    }

    #[test]
    fn evo_counter_without_clock_reset_keeps_estimated_history() {
        let mut session = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.9)]);
        inp.player.evo_timing = Some(crate::input::EvoTiming::default());
        inp.player.lap_time = 99.8;
        session.update(&inp);
        inp.t = 1.0;
        inp.cars[0].laps = 1;
        inp.cars[0].last_lap = 100.0;
        session.update(&inp);
        inp.t = 4.1;
        session.update(&inp);
        assert_eq!(session.state.player.log.len(), 1);
        assert_eq!(session.state.player.log[0].time, 100.0);
        assert_eq!(
            session.state.player.log[0].sector_source,
            SectorSource::Estimated
        );
        session.update(&inp);
        assert_eq!(session.state.player.log.len(), 1);
    }

    #[test]
    fn official_result_corrects_only_the_identified_completed_lap_once() {
        let mut session = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.0)]);
        inp.player.evo_timing = Some(crate::input::EvoTiming::default());
        session.update(&inp);
        drive(&mut session, &mut inp, 1, 100.0, 1000, 0.0);
        let current = session.state.player.lap.current;
        let position = session.state.cars[0].pct;
        inp.player.correction_only = true;
        inp.player.official_lap = Some(crate::input::OfficialLapResult {
            epoch: 7,
            completed_laps: 1,
            lap_ms: 100_000,
            sector_ms: vec![40_000, 60_000],
            fingerprint: 17,
        });
        inp.t += 1.0;
        session.update(&inp);
        assert_eq!(
            session.state.player.log[0].sector_source,
            SectorSource::Estimated
        );
        let result = inp.player.official_lap.as_mut().unwrap();
        result.epoch = 0;
        result.completed_laps = 2;
        session.update(&inp);
        assert_eq!(
            session.state.player.log[0].sector_source,
            SectorSource::Estimated
        );
        inp.player.official_lap.as_mut().unwrap().completed_laps = 1;
        session.update(&inp);
        assert_eq!(session.state.player.log.len(), 1);
        assert_eq!(session.state.player.log[0].sectors, [40.0, 60.0]);
        assert_eq!(
            session.state.player.log[0].sector_source,
            SectorSource::Official
        );
        assert_eq!(session.state.player.lap.current, current);
        assert_eq!(session.state.cars[0].pct, position);
        inp.player.official_lap.as_mut().unwrap().sector_ms = vec![41_000, 59_000];
        session.update(&inp);
        assert_eq!(session.state.player.log.len(), 1);
        assert_eq!(session.state.player.log[0].sectors, [40.0, 60.0]);
    }

    #[test]
    fn official_correction_can_improve_a_retained_sector_best() {
        let mut session = Session::new(Game::Evo, Capabilities::default());
        session.session_generation = Some(1);
        session.state.player.lap.best_sectors = vec![20.0, 80.0];
        session.state.player.log.push(LapEntry {
            lap: 1,
            time: 100.0,
            sectors: vec![21.0, 79.0],
            sector_source: SectorSource::Estimated,
            clean: vec![true, true],
            valid: true,
            fuel: None,
            pit: false,
        });
        let mut inp = input(vec![car(0, 1, 0.2)]);
        inp.player.correction_only = true;
        inp.player.official_lap = Some(crate::input::OfficialLapResult {
            epoch: 1,
            completed_laps: 1,
            lap_ms: 100_000,
            sector_ms: vec![19_000, 81_000],
            fingerprint: 1,
        });
        session.update(&inp);
        assert_eq!(session.state.player.lap.best_sectors[0], 19.0);
    }

    #[test]
    fn confirmed_evo_sector_crossing_uses_interpolated_game_clock() {
        let mut session = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.29)]);
        inp.track.sectors = vec![0.0, 0.30, 0.70];
        inp.player.evo_timing = Some(crate::input::EvoTiming {
            origin_confirmed: true,
            sectors_confirmed: true,
            continuous: true,
            basis_epoch: 1,
        });
        inp.player.lap_valid = true;
        inp.player.lap_time = 29.0;
        inp.player.sector = 0;
        session.update(&inp);
        session.state.cars[0].out_lap = false;
        inp.t += 0.2;
        inp.cars[0].pct = 0.31;
        inp.player.lap_time = 31.0;
        inp.player.sector = 1;
        session.update(&inp);
        assert!((session.state.player.lap.sectors[0] - 30.0).abs() < 1e-9);
    }

    #[test]
    fn basis_activation_at_finish_preserves_completed_sector_values() {
        let mut session = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.99)]);
        inp.track.sectors = vec![0.0, 0.3, 0.6];
        inp.player.evo_timing = Some(crate::input::EvoTiming {
            origin_confirmed: true,
            sectors_confirmed: true,
            continuous: true,
            basis_epoch: 1,
        });
        inp.player.lap_time = 99.9;
        inp.player.lap_valid = true;
        inp.player.sector = 2;
        session.update(&inp);
        session.player.sectors = vec![30.0, 30.0, 0.0];
        session.player.sector = 2;
        inp.t += 0.1;
        inp.cars[0].laps = 1;
        inp.cars[0].last_lap = 100.0;
        inp.cars[0].pct = 0.001;
        inp.player.lap_time = 0.05;
        inp.player.sector = 0;
        inp.player.evo_timing.as_mut().unwrap().basis_epoch = 2;
        session.update(&inp);
        assert_eq!(session.state.player.log[0].sectors[..2], [30.0, 30.0]);
    }

    #[test]
    fn confirmed_sector_crossing_after_a_gap_does_not_set_a_best() {
        let mut session = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.29)]);
        inp.track.sectors = vec![0.0, 0.30, 0.70];
        inp.player.evo_timing = Some(crate::input::EvoTiming {
            origin_confirmed: true,
            sectors_confirmed: true,
            continuous: true,
            basis_epoch: 1,
        });
        inp.player.lap_valid = true;
        inp.player.lap_time = 29.0;
        session.update(&inp);
        session.state.cars[0].out_lap = false;
        inp.t += 0.5;
        inp.cars[0].pct = 0.31;
        inp.player.lap_time = 31.0;
        inp.player.sector = 1;
        session.update(&inp);
        assert_eq!(session.state.player.lap.best_sectors[0], 0.0);
    }

    #[test]
    fn geometry_marker_changes_reach_state_without_resetting_session() {
        let mut session = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.1)]);
        session.update(&inp);
        session.state.player.lap.best = 91.0;
        inp.t = 0.1;
        inp.track.geometry_sector_starts = Some(vec![]);
        session.update(&inp);
        assert_eq!(session.state.track.geometry_sector_starts, Some(vec![]));
        assert_eq!(session.state.player.lap.best, 91.0);
    }

    #[test]
    fn same_length_geometry_revision_replaces_track() {
        let mut session = Session::new(Game::Acc, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.1)]);
        inp.track.x = vec![1.0, 2.0];
        inp.track.y = vec![3.0, 4.0];
        inp.track.geometry_revision = 1;
        session.update(&inp);
        inp.track.x[0] = 9.0;
        inp.track.geometry_revision = 2;
        session.update(&inp);
        assert_eq!(session.state.track.x[0], 9.0);
        assert_eq!(session.state.track.geometry_revision, 2);
    }

    #[test]
    fn adapter_session_generation_resets_same_track_timing_bookkeeping() {
        let mut session = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.1)]);
        session.update(&inp);
        session.state.player.lap.best = 91.0;
        session.state.player.lap.best_sectors = vec![45.0, 46.0];
        inp.t = 0.1;
        inp.session.generation = 1;
        session.update(&inp);
        assert_eq!(session.state.player.lap.best, 0.0);
        assert_eq!(session.state.player.lap.best_sectors, [0.0, 0.0]);
    }

    #[test]
    fn derives_signed_balance_from_complete_angle_magnitudes() {
        let mut session = Session::new(Game::Demo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.0)]);

        inp.player.slip_angles_deg = Some([2.0, 4.0, 5.0, 7.0]);
        session.update(&inp);
        assert_eq!(
            session.state.player.slip_angles_deg,
            Some([2.0, 4.0, 5.0, 7.0])
        );
        assert_eq!(session.state.player.slip_balance_deg, Some(3.0));

        inp.t = 0.1;
        inp.player.slip_angles_deg = Some([5.0, 7.0, 2.0, 4.0]);
        session.update(&inp);
        assert_eq!(session.state.player.slip_balance_deg, Some(-3.0));

        inp.t = 0.2;
        inp.player.slip_angles_deg = Some([-5.0, -7.0, -2.0, -4.0]);
        session.update(&inp);
        assert_eq!(session.state.player.slip_balance_deg, Some(-3.0));

        inp.t = 0.3;
        inp.player.slip_angles_deg = Some([4.0; 4]);
        session.update(&inp);
        assert_eq!(session.state.player.slip_balance_deg, Some(0.0));

        inp.t = 0.4;
        inp.player.slip_angles_deg = Some([1.0, f32::NAN, 2.0, 3.0]);
        session.update(&inp);
        assert_eq!(session.state.player.slip_angles_deg, None);
        assert_eq!(session.state.player.slip_balance_deg, None);

        inp.t = 0.5;
        inp.player.slip_angles_deg = None;
        session.update(&inp);
        assert_eq!(session.state.player.slip_angles_deg, None);
        assert_eq!(session.state.player.slip_balance_deg, None);
    }

    /// Drive the player round `laps` laps of `lap_time` seconds in `steps` updates per lap.
    fn drive(s: &mut Session, inp: &mut Input, laps: u32, lap_time: f64, steps: u32, burn: f32) {
        for _ in 0..laps {
            for k in 1..=steps {
                let pct = k as f64 / steps as f64;
                inp.t += lap_time / steps as f64;
                inp.player.lap_time = lap_time * pct;
                inp.player.sector = if pct >= 0.5 { 1 } else { 0 };
                inp.player.fuel -= burn / steps as f32;
                let c = &mut inp.cars[0];
                if k == steps {
                    c.laps += 1;
                    c.pct = 0.0;
                    c.last_lap = lap_time;
                    inp.player.lap_time = 0.0;
                    inp.player.sector = 0;
                } else {
                    c.pct = pct;
                }
                s.update(inp);
            }
        }
    }

    /// Finish a lap when the lap counter advances before position wraps to the start.
    fn drive_lap_with_stale_end_position(s: &mut Session, inp: &mut Input, lap_time: f64) {
        let steps = 200;
        for k in 1..steps {
            let pct = k as f64 / steps as f64;
            inp.t += lap_time / steps as f64;
            inp.player.lap_time = lap_time * pct;
            inp.player.sector = if pct >= 0.5 { 1 } else { 0 };
            inp.player.lap_valid = true;
            inp.cars[0].pct = pct;
            s.update(inp);
        }
        inp.t += 0.1;
        inp.cars[0].laps += 1;
        inp.cars[0].pct = 0.999;
        inp.cars[0].last_lap = lap_time;
        inp.player.lap_time = 0.1;
        inp.player.sector = 1;
        s.update(inp);
    }

    #[test]
    fn trace_time_to_wraps_laps() {
        let t = Trace::linear(100.0);
        assert!((t.time_to(2.25) - 225.0).abs() < 1e-9);
        assert!((t.at(0.5) - 50.0).abs() < 1e-9);
    }

    #[test]
    fn ranks_by_distance_and_measures_gaps() {
        let mut s = Session::new(Game::Demo, Capabilities::default());
        let mut inp = input(vec![car(0, 3, 0.5), car(1, 3, 0.25), car(2, 2, 0.75)]);
        for c in &mut inp.cars {
            c.last_lap = 100.0;
        }
        s.update(&inp);
        let st = &s.state;
        assert_eq!(st.order, vec![0, 1, 2]);
        assert_eq!(st.cars[2].class_pos, 3);
        // linear 120 s fallback reference until a lap is known
        assert!(
            (st.cars[1].gap_ahead - 30.0).abs() < 1e-6,
            "{}",
            st.cars[1].gap_ahead
        );
        assert!((st.cars[2].gap_leader - 90.0).abs() < 1e-6);
        // relative: car 1 is a quarter lap behind on track; car 2 is a lap down but a quarter
        // lap *ahead* on track (the nearest way round), so it counts as lapped
        assert!((st.cars[1].rel_meters + 250.0).abs() < 1e-6);
        assert!(st.cars[1].rel_gap < 0.0);
        assert!((st.cars[2].rel_meters - 250.0).abs() < 1e-6);
        assert!(st.cars[2].rel_gap > 0.0);
        assert_eq!(st.cars[2].rel_laps, -1);
    }

    #[test]
    fn logs_laps_latches_validity_and_keeps_best_valid() {
        let mut s = Session::new(Game::Demo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.0)]);
        s.update(&inp);
        drive(&mut s, &mut inp, 1, 100.0, 200, 3.0);
        // second lap is faster but invalid for a moment mid-lap
        for k in 1..=200u32 {
            let pct = k as f64 / 200.0;
            inp.t += 0.49;
            inp.player.lap_time = 98.0 * pct;
            inp.player.lap_valid = !(80..90).contains(&k);
            inp.player.sector = if pct >= 0.5 { 1 } else { 0 };
            let c = &mut inp.cars[0];
            if k == 200 {
                c.laps += 1;
                c.pct = 0.0;
                c.last_lap = 98.0;
                inp.player.lap_time = 0.0;
                inp.player.sector = 0;
            } else {
                c.pct = pct;
            }
            s.update(&inp);
        }
        let p = &s.state.player;
        assert_eq!(p.log.len(), 2);
        assert!(p.log[0].valid && !p.log[1].valid);
        assert_eq!(p.lap.best, 100.0, "invalid 98 s lap must not become best");
        assert_eq!(p.lap.last, 98.0);
        assert!((p.log[0].sectors[0] - 50.0).abs() < 0.6);
        assert!((p.log[0].sectors.iter().sum::<f64>() - 100.0).abs() < 1e-9);
        assert!(p.lap.valid, "validity resets on the new lap");
    }

    #[test]
    fn delta_against_best_lap() {
        let mut s = Session::new(Game::Demo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.0)]);
        s.update(&inp);
        drive(&mut s, &mut inp, 1, 100.0, 400, 3.0);
        // halfway through the next lap, one second down
        inp.cars[0].pct = 0.5;
        inp.player.lap_time = 51.0;
        s.update(&inp);
        assert!(
            (s.state.player.lap.delta - 1.0).abs() < 0.3,
            "{}",
            s.state.player.lap.delta
        );
        assert!((s.state.player.lap.predicted - 101.0).abs() < 0.3);
    }

    #[test]
    fn provisional_trace_handles_offset_across_native_wrap() {
        let origin = 0.97;
        let samples: Vec<_> = (1..1000)
            .map(|i| {
                let phase = i as f64 / 1000.0;
                ((origin + phase).rem_euclid(1.0), 100.0 * phase)
            })
            .collect();
        let trace = ProvisionalTrace::build(&samples, origin, 100.0).unwrap();
        assert!((trace.at(0.5) - 50.0).abs() < 0.001);
        assert!((trace.at(0.99) - 99.0).abs() < 0.001);
        let incomplete = &samples[100..];
        assert!(ProvisionalTrace::build(incomplete, origin, 100.0).is_none());
    }

    #[test]
    fn provisional_origin_uses_post_reset_game_clock_samples() {
        let mut session = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.998)]);
        inp.player.evo_timing = Some(crate::input::EvoTiming {
            origin_confirmed: false,
            sectors_confirmed: false,
            continuous: true,
            basis_epoch: 1,
        });
        inp.player.lap_time = 100.0;
        session.update(&inp);
        inp.t = 0.008;
        inp.cars[0].pct = 0.0005;
        inp.player.lap_time = 0.05;
        session.update(&inp);
        assert!(session.player.provisional_trace.start_origin.is_none());
        inp.t = 0.016;
        inp.cars[0].pct = 0.00067;
        inp.player.lap_time = 0.067;
        session.update(&inp);
        let origin = session.player.provisional_trace.start_origin.unwrap();
        assert!(origin.min(1.0 - origin) < 1e-8);
    }

    #[test]
    fn provisional_sectors_follow_timing_origin_across_shifted_native_seam() {
        let mut session = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.971)]);
        inp.track.sectors = vec![0.0, 1.0 / 3.0, 2.0 / 3.0];
        inp.player.evo_timing = Some(crate::input::EvoTiming {
            continuous: true,
            ..Default::default()
        });
        inp.player.lap_valid = true;
        inp.player.lap_time = 100.0;
        inp.player.sector = 2;
        session.update(&inp);
        inp.t = 0.1;
        inp.cars[0].laps = 1;
        inp.cars[0].last_lap = 100.0;
        inp.cars[0].pct = 0.972;
        inp.player.lap_time = 0.05;
        session.update(&inp);
        inp.t = 0.2;
        inp.player.lap_time = 0.15;
        inp.cars[0].pct = 0.973;
        session.update(&inp);
        assert_eq!(session.state.player.lap.sector, 0);
        inp.t = 2.0;
        inp.player.lap_time = 2.0;
        inp.cars[0].pct = 0.001;
        inp.player.sector = 0;
        session.update(&inp);
        assert_eq!(session.state.player.lap.sector, 0);
        assert_eq!(session.state.player.lap.sectors[0], 0.0);
        inp.t = 35.0;
        inp.player.lap_time = 35.0;
        inp.cars[0].pct = 0.32;
        session.update(&inp);
        assert_eq!(session.state.player.lap.sector, 1);
        assert!(session.state.player.lap.sectors[0] > 30.0);
    }

    #[test]
    fn prediction_uses_trace_time_when_game_best_changes() {
        let mut session = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 1, 0.5)]);
        inp.player.evo_timing = Some(crate::input::EvoTiming::default());
        inp.player.lap_time = 52.0;
        inp.player.best_lap = 90.0;
        session.update(&inp);
        session.player.best_trace = Some(Trace::linear(100.0));
        session.update(&inp);
        assert_eq!(session.state.player.lap.best, 90.0);
        assert_eq!(session.state.player.lap.delta, 2.0);
        assert_eq!(session.state.player.lap.predicted, 102.0);
    }

    #[test]
    fn provisional_trace_accepts_only_short_finish_line_wrap() {
        let origin = 0.9714;
        let mut samples: Vec<_> = (0..1000)
            .map(|i| {
                let phase = i as f64 / 1000.0;
                ((origin + phase).rem_euclid(1.0), phase * 100.0)
            })
            .collect();
        samples.push(((origin + 0.0001).rem_euclid(1.0), 99.95));
        assert!(ProvisionalTrace::build(&samples, origin, 100.0).is_some());
        samples.last_mut().unwrap().1 = 90.0;
        assert!(ProvisionalTrace::build(&samples, origin, 100.0).is_none());
    }

    #[test]
    fn best_trace_interpolates_the_unsampled_finish_segment() {
        let mut s = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.0)]);
        s.update(&inp);
        drive(&mut s, &mut inp, 1, 100.0, 200, 3.0);

        // The final sampled pct was 0.995; EVO can reset the lap clock before a sample at
        // 0.998 arrives on the next lap, so the stored reference must cover this short tail.
        inp.t += 0.1;
        inp.cars[0].pct = 0.998;
        inp.player.sector = 1;
        inp.player.lap_time = 99.8;
        s.update(&inp);
        assert!(
            s.state.player.lap.delta.abs() < 0.1,
            "unexpected finish-line delta: {}",
            s.state.player.lap.delta
        );
    }

    #[test]
    fn stale_end_position_does_not_poison_the_next_lap_trace_or_sectors() {
        let mut s = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.0)]);
        s.update(&inp);
        drive(&mut s, &mut inp, 1, 100.0, 200, 3.0);

        drive_lap_with_stale_end_position(&mut s, &mut inp, 99.0);
        assert_eq!(s.state.player.lap.best_sectors, [49.5, 49.5]);
        assert_eq!(s.state.player.lap.theoretical, 99.0);
        assert_eq!(s.state.player.lap.sector, 0);
        assert!(s.state.player.lap.delta.abs() < 1.0);

        // A later PB must still build a usable trace; the stale 0.999 position from the
        // previous lap must not have filled the new trace with its reset 0.1-second clock.
        drive_lap_with_stale_end_position(&mut s, &mut inp, 98.0);
        inp.t += 0.1;
        inp.cars[0].pct = 0.5;
        inp.player.sector = 1;
        inp.player.lap_time = 49.4;
        s.update(&inp);
        assert!(
            s.state.player.lap.delta.abs() < 1.0,
            "unexpected delta from the recorded best trace: {}",
            s.state.player.lap.delta
        );
    }

    #[test]
    fn stale_position_across_multiple_frames_does_not_finish_first_sector() {
        let mut s = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.0)]);
        s.update(&inp);
        drive(&mut s, &mut inp, 1, 100.0, 200, 3.0);
        drive_lap_with_stale_end_position(&mut s, &mut inp, 99.0);
        inp.t += 0.1;
        inp.player.lap_time = 0.2;
        inp.player.sector = 1;
        inp.cars[0].pct = 0.999;
        s.update(&inp);
        assert_eq!(s.state.player.lap.best_sectors, [49.5, 49.5]);
        assert_eq!(s.state.player.lap.sector, 0);
        inp.cars[0].pct = 0.01;
        inp.player.sector = 0;
        inp.player.lap_time = 1.0;
        s.update(&inp);
        inp.cars[0].pct = 0.5;
        inp.player.sector = 1;
        inp.player.lap_time = 49.0;
        s.update(&inp);
        assert_eq!(s.state.player.lap.best_sectors[0], 49.0);
    }

    #[test]
    fn sector_colours_follow_actual_personal_sector_records() {
        let mut lap = Lap {
            best_sectors: vec![20.0, 30.0],
            sector_state: vec![SectorState::Pending; 2],
            ..Lap::default()
        };
        close_sector(&mut lap, 0, 21.0, true);
        assert_eq!(lap.sector_state[0], SectorState::Slower);
        close_sector(&mut lap, 0, 19.0, true);
        assert_eq!(lap.sector_state[0], SectorState::Sb);
        assert_eq!(lap.best_sectors[0], 19.0);
    }

    #[test]
    fn next_lap_invalid_at_the_line_keeps_the_finished_lap_valid() {
        let mut s = Session::new(Game::Demo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.0)]);
        s.update(&inp);
        drive(&mut s, &mut inp, 1, 100.0, 400, 3.0);
        assert_eq!(s.state.player.lap.best, 100.0);
        // a clean, faster lap up to the line
        for k in 1..400 {
            inp.t += 0.24;
            inp.cars[0].pct = k as f64 / 400.0;
            inp.player.lap_time = 0.24 * k as f64;
            inp.player.sector = if k >= 200 { 1 } else { 0 };
            s.update(&inp);
        }
        // ACC: the clock restarts and the new lap is already invalid (a cut just before
        // the line) a frame before the lap count goes up
        inp.t += 0.02;
        inp.cars[0].pct = 0.0;
        inp.player.lap_time = 0.01;
        inp.player.sector = 0;
        inp.player.lap_valid = false;
        s.update(&inp);
        inp.t += 0.02;
        inp.cars[0].laps += 1;
        inp.cars[0].last_lap = 96.0;
        inp.player.lap_time = 0.03;
        s.update(&inp);
        let p = &s.state.player;
        assert!(p.log.last().unwrap().valid);
        assert_eq!(p.lap.best, 96.0);
        assert_eq!(p.lap.last, 96.0);
        assert!(!p.lap.valid, "the new lap is the invalid one");
        // that lap stays invalid even once the flag comes back
        inp.player.lap_valid = true;
        inp.player.lap_time = 5.0;
        inp.cars[0].pct = 0.05;
        s.update(&inp);
        assert!(!s.state.player.lap.valid);
    }

    /// One lap with two sectors of `s1` and `s2` seconds; ACC invalidates the lap at `cut`
    /// (lap fraction), and the car starts it in the pit lane if `pit_out`.
    fn sector_lap(
        s: &mut Session,
        inp: &mut Input,
        s1: f64,
        s2: f64,
        cut: Option<f64>,
        pit_out: bool,
    ) {
        let steps = 200;
        for k in 1..=steps {
            let pct = k as f64 / steps as f64;
            let time = if pct <= 0.5 {
                s1 * pct * 2.0
            } else {
                s1 + s2 * (pct - 0.5) * 2.0
            };
            inp.t += (s1 + s2) / steps as f64;
            inp.player.lap_time = time;
            inp.player.sector = if pct >= 0.5 { 1 } else { 0 };
            if cut.is_some_and(|c| pct >= c) {
                inp.player.lap_valid = false;
            }
            let c = &mut inp.cars[0];
            c.in_pit = pit_out && pct < 0.1;
            if k == steps {
                c.laps += 1;
                c.pct = 0.0;
                c.last_lap = s1 + s2;
                inp.player.lap_time = 0.0;
                inp.player.sector = 0;
                inp.player.lap_valid = true;
            } else {
                c.pct = pct;
            }
            s.update(inp);
        }
    }

    #[test]
    fn sectors_before_a_cut_count_and_the_rest_dont() {
        let mut s = Session::new(Game::Demo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.0)]);
        s.update(&inp);
        sector_lap(&mut s, &mut inp, 50.0, 50.0, None, false);
        let lap = &s.state.player.lap;
        assert_eq!(lap.best_sectors, [50.0, 50.0]);
        assert_eq!(lap.theoretical, 100.0);

        // faster in both, but cut in the second sector: only the first counts
        sector_lap(&mut s, &mut inp, 45.0, 44.0, Some(0.75), false);
        let p = &s.state.player;
        assert_eq!(p.lap.best_sectors, [45.0, 50.0]);
        assert_eq!(p.lap.theoretical, 95.0);
        assert_eq!(
            p.lap.last_sector_state,
            [SectorState::Sb, SectorState::Invalid]
        );
        assert_eq!(p.log.last().unwrap().clean, [true, false]);
        assert_eq!(p.lap.best, 100.0, "the lap itself stays invalid");

        // cut in the first sector: nothing after it counts either
        sector_lap(&mut s, &mut inp, 44.0, 43.0, Some(0.2), false);
        let lap = &s.state.player.lap;
        assert_eq!(lap.best_sectors, [45.0, 50.0]);
        assert_eq!(
            lap.last_sector_state,
            [SectorState::Invalid, SectorState::Invalid]
        );

        // an out-lap doesn't contribute sectors to the session bests
        sector_lap(&mut s, &mut inp, 40.0, 49.0, None, true);
        let lap = &s.state.player.lap;
        assert_eq!(lap.best_sectors, [45.0, 50.0]);
        assert_eq!(lap.theoretical, 95.0);
    }

    #[test]
    fn nonpositive_sector_times_do_not_become_best_sectors() {
        let mut lap = Lap {
            best_sectors: vec![0.0],
            sector_state: vec![SectorState::Pending],
            ..Lap::default()
        };
        close_sector(&mut lap, 0, -20.0, true);
        assert_eq!(lap.best_sectors, [0.0]);
        assert_eq!(lap.theoretical, 0.0);
        assert_eq!(lap.sector_state, [SectorState::Invalid]);
    }

    #[test]
    fn pit_out_lap_sectors_do_not_set_the_best_sector_baseline() {
        let mut s = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.0)]);
        inp.cars[0].in_pit = true;
        s.update(&inp);
        inp.cars[0].in_pit = false;
        s.update(&inp);
        assert!(s.state.cars[0].out_lap);

        drive(&mut s, &mut inp, 1, 96.0, 200, 3.0);
        let lap = s.state.player.log.last().unwrap();
        assert!(lap.pit);
        assert!(lap.clean.iter().all(|clean| !clean));
        assert_eq!(s.state.player.lap.best_sectors, [0.0, 0.0]);
        assert_eq!(s.state.player.lap.theoretical, 0.0);
    }

    #[test]
    fn open_route_return_through_pits_does_not_mark_timed_lap_as_pit() {
        let mut session = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.0)]);
        inp.track.closed = false;
        inp.track.sectors = vec![0.0];
        inp.cars[0].in_pit = true;
        session.update(&inp);
        inp.cars[0].in_pit = false;
        session.update(&inp);
        drive(&mut session, &mut inp, 1, 96.0, 200, 3.0);
        let lap = session.state.player.log.last().unwrap();
        assert!(!lap.pit);
        assert_eq!(lap.sectors.len(), 1);
        assert!(lap.clean[0]);
        assert!(session.state.cars[0].pit_laps.is_empty());
    }

    #[test]
    fn lap_clock_reset_without_the_line_starts_a_fresh_lap() {
        let mut s = Session::new(Game::Demo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.0)]);
        s.update(&inp);
        // A split from the abandoned lap must not carry into the new lap.
        inp.cars[0].pct = 0.6;
        inp.player.lap_time = 60.0;
        inp.player.sector = 1;
        s.update(&inp);
        assert_eq!(s.state.player.lap.sectors, [60.0, 0.0]);

        // An invalid lap abandoned halfway (back to the pits): the clock restarts.
        inp.cars[0].pct = 0.5;
        inp.player.lap_time = 50.0;
        inp.player.lap_valid = false;
        s.update(&inp);
        assert!(!s.state.player.lap.valid);
        inp.player.lap_valid = true;
        for k in 0..30 {
            inp.player.lap_time = k as f64 * 0.1;
            s.update(&inp);
        }
        assert!(s.state.player.lap.valid);
        assert_eq!(s.state.player.lap.sectors, [0.0, 0.0]);
        assert_eq!(
            s.state.player.lap.sector_state,
            [SectorState::Pending, SectorState::Pending]
        );

        // Complete the new lap and ensure its sectors, not the abandoned lap's split,
        // drive the theoretical time.
        drive(&mut s, &mut inp, 1, 100.0, 200, 3.0);
        assert_eq!(s.state.player.lap.best_sectors, [50.0, 50.0]);
        assert_eq!(s.state.player.lap.theoretical, 100.0);
    }

    #[test]
    fn standing_start_restarts_the_delta_trace() {
        let mut s = Session::new(Game::Demo, Capabilities::default());
        // on the grid behind the line, in the last sector, with the clock stopped
        let mut inp = input(vec![car(0, 0, 0.8)]);
        inp.player.sector = 1;
        for _ in 0..10 {
            inp.t += 0.1;
            s.update(&inp);
        }
        // across the line (which doesn't count as a lap), then one full lap
        drive(&mut s, &mut inp, 1, 100.0, 400, 3.0);
        inp.cars[0].pct = 0.5;
        inp.player.lap_time = 51.0;
        s.update(&inp);
        let d = s.state.player.lap.delta;
        assert!((d - 1.0).abs() < 0.3, "{d}");
    }

    #[test]
    fn game_delta_wins_and_sector_deltas_add_up() {
        let mut s = Session::new(Game::Demo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.0)]);
        s.update(&inp);
        drive(&mut s, &mut inp, 1, 100.0, 400, 3.0);
        assert_eq!(s.state.player.lap.sector_deltas, vec![None, None]);
        let at = |s: &mut Session, inp: &mut Input, pct: f64, sector: usize, d: f64| {
            inp.t += 1.0;
            inp.cars[0].pct = pct;
            inp.player.lap_time = pct * 100.0;
            inp.player.sector = sector;
            inp.player.delta = Some(d);
            s.update(inp);
        };
        at(&mut s, &mut inp, 0.25, 0, -0.2);
        assert_eq!(s.state.player.lap.sector_deltas, vec![Some(-0.2), None]);
        at(&mut s, &mut inp, 0.5, 1, -0.3);
        at(&mut s, &mut inp, 0.75, 1, -0.1);
        let lap = &s.state.player.lap;
        assert_eq!(lap.delta, -0.1);
        assert!((lap.predicted - 99.9).abs() < 1e-9);
        let [Some(a), Some(b)] = lap.sector_deltas[..] else {
            panic!("{:?}", lap.sector_deltas)
        };
        assert!((a + 0.3).abs() < 1e-9 && (b - 0.2).abs() < 1e-9, "{a} {b}");
        // over the line: the finished lap's deltas are kept, the new lap starts empty
        inp.t += 1.0;
        inp.cars[0].laps += 1;
        inp.cars[0].pct = 0.0;
        inp.cars[0].last_lap = 99.9;
        inp.player.lap_time = 0.0;
        inp.player.sector = 0;
        inp.player.delta = Some(0.0);
        s.update(&inp);
        let lap = &s.state.player.lap;
        assert_eq!(lap.last_sector_deltas.len(), 2);
        assert!(lap.last_sector_deltas.iter().all(Option::is_some));
        assert_eq!(lap.sector_deltas, vec![Some(0.0), None]);
    }

    #[test]
    fn native_fuel_estimates_do_not_override_measured_history() {
        let mut s = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.0)]);
        inp.player.fuel_per_lap = 9.0;
        inp.player.fuel_laps_left = 99.0;
        s.update(&inp);
        assert_eq!(s.state.player.fuel.per_lap, None);
        assert_eq!(s.state.player.fuel.laps_left, None);
    }

    #[test]
    fn acc_initial_outlap_ends_at_uncounted_line_crossing() {
        let mut s = Session::new(Game::Acc, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.1)]);
        inp.cars[0].in_pit = true;
        s.update(&inp);
        inp.cars[0].in_pit = false;
        inp.player.lap_time = 90.0;
        inp.cars[0].pct = 0.9;
        s.update(&inp);
        assert!(s.state.cars[0].out_lap);
        inp.player.lap_time = 0.1;
        inp.cars[0].pct = 0.0;
        s.update(&inp);
        assert!(!s.state.cars[0].out_lap);
        inp.player.lap_time = 100.0;
        s.update(&inp);
        inp.cars[0].laps = 1;
        inp.cars[0].last_lap = 100.0;
        inp.player.lap_time = 0.1;
        s.update(&inp);
        assert!(!s.state.player.log[0].pit);
    }

    #[test]
    fn evo_uncounted_outlap_reset_clears_only_the_new_lap() {
        let mut s = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.1)]);
        inp.player.evo_timing = Some(crate::input::EvoTiming::default());
        inp.cars[0].in_pit = true;
        s.update(&inp);
        inp.t = 1.0;
        inp.cars[0].in_pit = false;
        inp.player.lap_time = 80.0;
        s.update(&inp);
        inp.t = 2.0;
        inp.player.lap_time = 0.1;
        s.update(&inp);
        inp.t = 5.2;
        inp.player.lap_time = 3.3;
        s.update(&inp);
        assert!(!s.state.cars[0].out_lap);
        assert!(!s.state.cars[0].pit_laps.contains(&1));
        assert!(s.state.player.log.is_empty());
    }

    #[test]
    fn evo_counter_and_clock_reset_pair_across_a_reader_stall() {
        let mut s = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.9)]);
        inp.player.evo_timing = Some(crate::input::EvoTiming::default());
        inp.player.lap_valid = true;
        inp.player.lap_time = 99.8;
        s.update(&inp);
        s.state.cars[0].out_lap = false;
        inp.t = 0.1;
        inp.cars[0].laps = 1;
        inp.cars[0].last_lap = 100.0;
        inp.player.lap_time = 99.9;
        s.update(&inp);
        // The reader stalls for four seconds; the reset is first seen after it.
        inp.t = 4.1;
        inp.cars[0].pct = 0.04;
        inp.player.lap_time = 4.0;
        s.update(&inp);
        assert_eq!(s.state.player.lap.last, 100.0);
        assert_eq!(s.state.player.lap.best, 100.0);
        assert_eq!(s.state.player.log.len(), 1);
        inp.t = 8.0;
        inp.player.lap_time = 7.9;
        s.update(&inp);
        assert_eq!(s.state.player.log.len(), 1);
    }

    #[test]
    fn evo_counted_outlap_keeps_its_sectors() {
        let mut s = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.1)]);
        inp.player.evo_timing = Some(crate::input::EvoTiming::default());
        inp.cars[0].in_pit = true;
        s.update(&inp);
        for (t, clock, pct, sector) in [
            (1.0, 10.0, 0.2, 0),
            (2.0, 50.0, 0.6, 1),
            (2.9, 99.0, 0.99, 1),
        ] {
            inp.t = t;
            inp.cars[0].in_pit = false;
            inp.cars[0].pct = pct;
            inp.player.lap_time = clock;
            inp.player.sector = sector;
            s.update(&inp);
        }
        assert!(s.state.cars[0].out_lap);
        // The clock resets first; EVO then counts the out lap a moment later.
        inp.t = 3.0;
        inp.cars[0].pct = 0.001;
        inp.player.lap_time = 0.1;
        inp.player.sector = 0;
        s.update(&inp);
        inp.t = 3.5;
        inp.cars[0].pct = 0.005;
        inp.cars[0].laps = 1;
        inp.cars[0].last_lap = 99.1;
        inp.player.lap_time = 0.6;
        s.update(&inp);
        assert_eq!(s.state.player.log.len(), 1);
        let sectors = &s.state.player.log[0].sectors;
        assert!((sectors[0] - 50.0).abs() < 1e-9, "{sectors:?}");
        assert!((sectors[1] - 49.1).abs() < 1e-9, "{sectors:?}");
    }

    #[test]
    fn evo_counter_waits_for_a_completed_lap_time_published_a_frame_late() {
        let mut s = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 1, 0.9)]);
        inp.player.evo_timing = Some(crate::input::EvoTiming::default());
        inp.player.lap_valid = true;
        inp.cars[0].last_lap = 98.0;
        inp.player.lap_time = 99.8;
        s.update(&inp);
        s.state.cars[0].out_lap = false;
        // Counter and clock reset in one frame, but the completed lap time is the lap before.
        inp.t = 0.1;
        inp.cars[0].laps = 2;
        inp.cars[0].pct = 0.001;
        inp.player.lap_time = 0.05;
        s.update(&inp);
        assert!(s.state.player.log.is_empty());
        inp.t = 0.15;
        inp.cars[0].last_lap = 99.85;
        inp.player.lap_time = 0.1;
        s.update(&inp);
        assert_eq!(s.state.player.log.len(), 1);
        assert_eq!(s.state.player.log[0].time, 99.85);
        assert_eq!(s.state.player.lap.last, 99.85);
        assert_eq!(s.state.player.lap.best, 99.85);
        assert_eq!(s.state.cars[0].lap_times, [99.85]);
        inp.t = 4.0;
        inp.player.lap_time = 3.95;
        s.update(&inp);
        assert_eq!(s.state.player.log.len(), 1);
    }

    #[test]
    fn evo_counter_before_reset_pairs_after_a_stall_before_the_counter() {
        let mut s = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.9)]);
        inp.player.evo_timing = Some(crate::input::EvoTiming::default());
        inp.player.lap_valid = true;
        inp.player.lap_time = 95.0;
        s.update(&inp);
        s.state.cars[0].out_lap = false;
        // The reader stalls about four seconds; the counter is seen first after it.
        inp.t = 4.0;
        inp.cars[0].laps = 1;
        inp.cars[0].last_lap = 100.0;
        inp.cars[0].pct = 0.99;
        inp.player.lap_time = 99.9;
        s.update(&inp);
        inp.t = 4.05;
        inp.player.lap_time = 99.95;
        s.update(&inp);
        inp.t = 4.1;
        inp.cars[0].pct = 0.001;
        inp.player.lap_time = 0.05;
        s.update(&inp);
        assert_eq!(s.state.player.log.len(), 1);
        assert_eq!(s.state.player.lap.last, 100.0);
        assert_eq!(s.state.player.lap.best, 100.0);
        inp.t = 8.0;
        inp.player.lap_time = 3.95;
        s.update(&inp);
        assert_eq!(s.state.player.log.len(), 1);
    }

    fn evo_trust_after_model_arrives_at(lap_time: f64) -> bool {
        let mut s = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.98)]);
        inp.player.evo_timing = Some(crate::input::EvoTiming {
            continuous: true,
            basis_epoch: 1,
            ..Default::default()
        });
        inp.player.lap_time = lap_time;
        s.update(&inp);
        assert!(!s.player.trace_trusted);
        // The worker reports the cached, confirmed model a few frames later.
        inp.t = 0.1;
        inp.player.lap_time = lap_time + 0.1;
        inp.player.evo_timing = Some(crate::input::EvoTiming {
            origin_confirmed: true,
            sectors_confirmed: true,
            continuous: true,
            basis_epoch: 2,
        });
        s.update(&inp);
        s.player.trace_trusted
    }

    #[test]
    fn evo_model_arriving_before_the_lap_clock_runs_trusts_the_lap() {
        assert!(evo_trust_after_model_arrives_at(0.0));
    }

    #[test]
    fn evo_model_arriving_mid_lap_leaves_the_restarted_lap_untrusted() {
        assert!(!evo_trust_after_model_arrives_at(40.0));
    }

    #[test]
    fn evo_counted_outlap_survives_a_sector_layout_change() {
        let mut s = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.1)]);
        inp.player.evo_timing = Some(crate::input::EvoTiming::default());
        inp.cars[0].in_pit = true;
        s.update(&inp);
        for (t, clock, pct, sector) in [
            (1.0, 10.0, 0.2, 0),
            (2.0, 50.0, 0.6, 1),
            (2.9, 99.0, 0.99, 1),
        ] {
            inp.t = t;
            inp.cars[0].in_pit = false;
            inp.cars[0].pct = pct;
            inp.player.lap_time = clock;
            inp.player.sector = sector;
            s.update(&inp);
        }
        inp.t = 3.0;
        inp.cars[0].pct = 0.001;
        inp.player.lap_time = 0.1;
        inp.player.sector = 0;
        s.update(&inp);
        // A cached model with another sector layout is adopted inside the pair window.
        inp.t = 3.2;
        inp.track.sectors = vec![0.0, 0.3, 0.6];
        inp.player.lap_time = 0.3;
        inp.player.evo_timing.as_mut().unwrap().basis_epoch = 1;
        s.update(&inp);
        inp.t = 3.5;
        inp.cars[0].pct = 0.005;
        inp.cars[0].laps = 1;
        inp.cars[0].last_lap = 99.1;
        inp.player.lap_time = 0.6;
        s.update(&inp);
        assert_eq!(s.state.player.log.len(), 1);
        let entry = &s.state.player.log[0];
        assert_eq!(entry.sectors.len(), 3);
        assert_eq!(entry.sector_source, SectorSource::Estimated);
    }

    #[test]
    fn evo_counted_outlap_measured_under_an_old_basis_is_estimated() {
        let mut s = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.1)]);
        inp.player.evo_timing = Some(crate::input::EvoTiming {
            origin_confirmed: true,
            sectors_confirmed: true,
            continuous: true,
            basis_epoch: 1,
        });
        inp.cars[0].in_pit = true;
        s.update(&inp);
        for (t, clock, pct, sector) in [
            (1.0, 10.0, 0.2, 0),
            (1.9, 49.9, 0.49, 0),
            (2.0, 50.0, 0.51, 1),
            (2.9, 99.0, 0.99, 1),
        ] {
            inp.t = t;
            inp.cars[0].in_pit = false;
            inp.cars[0].pct = pct;
            inp.player.lap_time = clock;
            inp.player.sector = sector;
            s.update(&inp);
        }
        inp.t = 3.0;
        inp.cars[0].pct = 0.001;
        inp.player.lap_time = 0.1;
        inp.player.sector = 0;
        s.update(&inp);
        inp.t = 3.2;
        inp.player.lap_time = 0.3;
        inp.player.evo_timing.as_mut().unwrap().basis_epoch = 2;
        s.update(&inp);
        inp.t = 3.5;
        inp.cars[0].pct = 0.005;
        inp.cars[0].laps = 1;
        inp.cars[0].last_lap = 99.1;
        inp.player.lap_time = 0.6;
        s.update(&inp);
        assert_eq!(s.state.player.log.len(), 1);
        let entry = &s.state.player.log[0];
        assert!(
            (entry.sectors[0] - 49.95).abs() < 1e-6,
            "{:?}",
            entry.sectors
        );
        assert_eq!(entry.sector_source, SectorSource::Estimated);
    }

    #[test]
    fn official_correction_keeps_a_best_sector_set_by_another_lap() {
        let mut session = Session::new(Game::Evo, Capabilities::default());
        session.session_generation = Some(1);
        session.state.player.lap.best_sectors = vec![20.0, 80.0];
        // Lap 3 set the S1 best and has since left the log.
        session.player.best_sector_laps = vec![Some(3), Some(5)];
        session.state.player.log.push(LapEntry {
            lap: 5,
            time: 100.0,
            sectors: vec![20.0, 80.0],
            sector_source: SectorSource::Native,
            clean: vec![true, true],
            valid: true,
            fuel: None,
            pit: false,
        });
        let mut inp = input(vec![car(0, 5, 0.2)]);
        inp.player.correction_only = true;
        inp.player.official_lap = Some(crate::input::OfficialLapResult {
            epoch: 1,
            completed_laps: 5,
            lap_ms: 100_000,
            sector_ms: vec![20_500, 79_500],
            fingerprint: 1,
        });
        session.update(&inp);
        assert_eq!(session.state.player.lap.best_sectors, [20.0, 79.5]);
        assert_eq!(session.state.player.lap.theoretical, 99.5);
    }

    #[test]
    fn evo_clock_reset_in_pits_keeps_new_lap_marked() {
        let mut s = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.1)]);
        inp.player.evo_timing = Some(crate::input::EvoTiming::default());
        inp.cars[0].in_pit = true;
        s.update(&inp);
        inp.t = 1.0;
        inp.cars[0].in_pit = false;
        inp.player.lap_time = 80.0;
        s.update(&inp);
        inp.t = 2.0;
        inp.cars[0].in_pit = true;
        inp.player.lap_time = 0.1;
        s.update(&inp);
        inp.t = 5.2;
        inp.cars[0].in_pit = false;
        inp.player.lap_time = 3.3;
        s.update(&inp);
        assert!(s.state.cars[0].out_lap);
        assert!(s.state.cars[0].pit_laps.contains(&1));
    }

    #[test]
    fn evo_counter_advance_in_pits_marks_both_laps() {
        let mut s = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.1)]);
        inp.player.evo_timing = Some(crate::input::EvoTiming::default());
        s.update(&inp);
        inp.t = 1.0;
        inp.cars[0].in_pit = true;
        inp.player.lap_time = 80.0;
        s.update(&inp);
        inp.t = 2.0;
        inp.player.lap_time = 0.1;
        s.update(&inp);
        inp.t = 2.1;
        inp.cars[0].laps = 1;
        inp.cars[0].last_lap = 80.0;
        s.update(&inp);
        assert!(s.state.cars[0].out_lap);
        assert!(s.state.cars[0].pit_laps.contains(&1));
        assert!(s.state.cars[0].pit_laps.contains(&2));
        assert_eq!(s.state.player.log.len(), 1);
        assert_eq!(s.state.player.log[0].lap, 1);
        assert!(s.state.player.log[0].pit);
        s.update(&inp);
        assert_eq!(s.state.player.log.len(), 1);
    }

    #[test]
    fn evo_uncounted_outlap_preserves_new_lap_trace_and_trust() {
        let mut s = Session::new(Game::Evo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.1)]);
        inp.player.evo_timing = Some(crate::input::EvoTiming {
            origin_confirmed: true,
            sectors_confirmed: true,
            continuous: false,
            basis_epoch: 1,
        });
        inp.cars[0].in_pit = true;
        s.update(&inp);
        inp.t = 1.0;
        inp.cars[0].in_pit = false;
        inp.player.lap_time = 80.0;
        s.update(&inp);
        inp.t = 2.0;
        inp.cars[0].pct = 0.001;
        inp.player.lap_time = 0.1;
        inp.player.evo_timing.as_mut().unwrap().continuous = true;
        s.update(&inp);
        assert!(s.player.trace_trusted);
        inp.t = 5.2;
        inp.cars[0].pct = 0.03;
        inp.player.lap_time = 3.3;
        s.update(&inp);
        assert!(s.player.trace_trusted);
        assert!(s.player.trace[10] > 0.0);
        assert!(!s.state.cars[0].out_lap);
    }

    #[test]
    fn pit_lane_marks_in_and_out_laps_and_counts_stops() {
        let mut s = Session::new(Game::Demo, Capabilities::default());
        let mut inp = input(vec![car(0, 0, 0.5), car(1, 4, 0.96)]);
        s.update(&inp);
        inp.cars[1].in_pit = true;
        s.update(&inp);
        inp.cars[1].laps = 5;
        inp.cars[1].pct = 0.03;
        inp.cars[1].last_lap = 130.0;
        s.update(&inp);
        inp.cars[1].in_pit = false;
        s.update(&inp);
        assert!(s.state.cars[1].out_lap);
        inp.cars[1].laps = 6;
        inp.cars[1].pct = 0.0;
        inp.cars[1].last_lap = 140.0;
        s.update(&inp);
        let c = &s.state.cars[1];
        assert_eq!(c.pit_stops, 1);
        assert_eq!(c.pit_laps, vec![5, 6]);
        assert!(!c.out_lap);
        assert_eq!(c.lap_times, vec![130.0, 140.0]);
    }
}
