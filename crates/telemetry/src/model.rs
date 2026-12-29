//! Normalized telemetry model: what every overlay reads, whatever the game.
//!
//! The shape mirrors `HUD.state` from the mockups (`mockups/shared/mock-session.js`).
//! Adapters never fill this directly: they report [`crate::input`] frames and
//! [`crate::core::Session`] derives everything here. Times are seconds, distances meters,
//! temperatures °C, pressures psi, speeds km/h unless a field says otherwise.
//!
//! TypeScript bindings are generated into `app/src/types/telemetry/` by `cargo test`.

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Which game a snapshot comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "lowercase")]
#[ts(export)]
pub enum Game {
    Demo,
    Acc,
    Evo,
}

/// Connection state of an adapter, shown in the app sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub enum Connection {
    /// The game isn't running or isn't sending data.
    WaitingForGame,
    /// Data is flowing.
    Connected,
}

/// What a game can provide. Overlays hide or adapt what isn't available
/// (e.g. ACC only reports one core temperature per tyre).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Capabilities {
    /// Inner / middle / outer tyre temperatures.
    pub tyre_zones: bool,
    /// Tyre wear as a fraction.
    pub tyre_wear: bool,
    /// Driver category (ACC: Platinum / Gold / Silver / Bronze).
    pub driver_category: bool,
    /// Lap times for every car, not just the player.
    pub per_car_laps: bool,
    /// World positions for every car (radar, maps).
    pub car_positions: bool,
    /// Complete four-tyre slip-angle samples for the player.
    pub slip_angles: bool,
    // Session and car information sufficient for race and strategy overlays.
    pub session_data: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "lowercase")]
#[ts(export)]
pub enum SessionKind {
    Practice,
    Qualifying,
    Race,
    Hotlap,
}

/// The flag currently shown to the player.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "lowercase")]
#[ts(export)]
pub enum Flag {
    #[default]
    None,
    Green,
    Yellow,
    Blue,
    White,
    /// Black and white diagonal: unsportsmanlike / track limits warning.
    Blackwhite,
    Black,
    Chequered,
}

/// Sector result colors: session best (purple), personal best (green) or slower (yellow);
/// invalid when it doesn't count (the lap was invalidated by then, or it ran through the pits).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "lowercase")]
#[ts(export)]
pub enum SectorState {
    /// Not driven yet on this lap.
    #[default]
    #[serde(rename = "")]
    Pending,
    Sb,
    Pb,
    Slower,
    Invalid,
}

/// The whole state the overlays render.
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct State {
    pub game: Game,
    pub connection: Connection,
    pub capabilities: Capabilities,
    /// Sim time in seconds since the adapter connected.
    pub t: f64,
    pub track: Track,
    pub session: SessionInfo,
    pub weather: Weather,
    pub player: Player,
    /// Every car, indexed by `Car::idx` (stable for the session).
    pub cars: Vec<Car>,
    /// Car indices sorted by overall position.
    pub order: Vec<usize>,
    /// Classes in display order, e.g. `["GT3", "GT4"]`.
    pub classes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Track {
    pub name: String,
    /// Lap length in meters.
    pub length: f64,
    /// Lap fraction where each sector starts; the first is always 0.
    pub sectors: Vec<f64>,
    /// Measured-outline positions of official timing boundaries. None keeps the existing
    /// game-defined sector positions; an empty vector hides unavailable EVO timing markers.
    #[serde(default)]
    pub geometry_sector_starts: Option<Vec<f64>>,
    /// Outline in world-space meters. ACC uses game progress bins; EVO uses measured distance.
    /// Empty until an outline is known.
    pub x: Vec<f32>,
    pub y: Vec<f32>,
    /// Whether the finish connects back to the start.
    #[serde(default = "default_closed")]
    pub closed: bool,
    /// Revision of the active outline; zero means no outline is selected.
    #[serde(default)]
    pub geometry_revision: u32,
    /// Car `pct` is timing progress from the start line, not a position along this outline
    /// (EVO), so maps place located cars by their world position instead.
    #[serde(default)]
    pub timing_progress: bool,
}

fn default_closed() -> bool {
    true
}

impl Default for Track {
    fn default() -> Self {
        Self {
            name: String::new(),
            length: 0.0,
            sectors: Vec::new(),
            geometry_sector_starts: None,
            x: Vec::new(),
            y: Vec::new(),
            closed: true,
            geometry_revision: 0,
            timing_progress: false,
        }
    }
}

#[cfg(test)]
mod track_tests {
    use super::Track;

    #[test]
    fn old_tracks_default_to_closed_with_no_revision() {
        let track: Track =
            serde_json::from_str(r#"{"name":"old","length":1000,"sectors":[0.0],"x":[],"y":[]}"#)
                .unwrap();
        assert!(track.closed);
        assert_eq!(track.geometry_revision, 0);
        assert!(Track::default().closed);
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct BestLap {
    /// Lap time in seconds, 0 when nobody has set one.
    pub time: f64,
    /// Index of the car holding it.
    pub car: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct PitWindow {
    /// Session time (s since start) when the window opens / closes.
    pub open: f64,
    pub close: f64,
}

#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct SessionInfo {
    pub kind: SessionKind,
    pub name: String,
    /// Planned duration in seconds.
    pub duration: f64,
    pub elapsed: f64,
    pub time_remaining: f64,
    /// Laps the player still has to drive, fractional (current lap included).
    pub lap_remaining: f64,
    /// Official one-based player lap, if available.
    pub current_lap: Option<u32>,
    /// Verified fixed race target, if available.
    pub fixed_total_laps: Option<u32>,
    pub flag: Flag,
    /// 1-based sector with a local yellow, 0 when none.
    pub yellow_sector: u8,
    pub pit_window: Option<PitWindow>,
    /// Mandatory pit stops the player still has to make; `None` when the game doesn't say.
    pub mandatory_stops_left: Option<u32>,
    /// Local time of day at the track, seconds since midnight.
    pub time_of_day: f64,
    /// Best lap per class, keyed by class name.
    pub best: std::collections::BTreeMap<String, BestLap>,
}

#[derive(Debug, Clone, Default, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Weather {
    pub air: f32,
    pub track: f32,
    /// Rain intensity 0..1 now, in 10 and in 30 minutes.
    pub rain_now: f32,
    pub rain10: f32,
    pub rain30: f32,
    /// Standing water 0..1.
    pub wetness: f32,
    pub grip: String,
    /// km/h and degrees (direction the wind comes from).
    pub wind_speed: f32,
    pub wind_dir: f32,
    pub clouds: f32,
}

#[derive(Debug, Clone, Default, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Fuel {
    pub liters: Option<f32>,
    pub capacity: Option<f32>,
    /// Average use per lap over the last laps.
    pub per_lap: Option<f32>,
    /// True when per-lap consumption is an unverified estimate reported by ACC.
    pub per_lap_estimated: bool,
    pub laps_left: Option<f32>,
    /// Liters needed to the finish.
    pub to_finish: Option<f32>,
    /// Liters to add at the next stop (with half a lap margin).
    pub to_add: Option<f32>,
    pub last_lap_use: Option<f32>,
    /// Burnt so far on the current lap.
    pub used_this_lap: Option<f32>,
    /// Estimated seconds until the tank is empty at the observed qualified rate.
    pub empty_in: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Tyre {
    /// "FL", "FR", "RL", "RR".
    pub name: String,
    pub pressure: f32,
    pub core: f32,
    /// Inner / middle / outer surface temperatures (only with `Capabilities::tyre_zones`).
    pub i: Option<f32>,
    pub m: Option<f32>,
    pub o: Option<f32>,
    /// Remaining tread 0..1 (only with `Capabilities::tyre_wear`).
    pub wear: Option<f32>,
    pub brake: f32,
    pub compound: String,
}

#[derive(Debug, Clone, Default, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Lap {
    /// Running time of the current lap.
    pub current: f64,
    pub last: f64,
    /// Best valid lap.
    pub best: f64,
    /// Current lap against the best / last lap at the same track position.
    pub delta: f64,
    pub delta_last: f64,
    pub predicted: f64,
    /// 0-based sector the player is in.
    pub sector: usize,
    pub sectors: Vec<f64>,
    pub sector_state: Vec<SectorState>,
    /// Best time per sector, from sectors driven clean (before any cut, outside the pits).
    pub best_sectors: Vec<f64>,
    /// The sum of the best sectors, once each has one; 0 until then.
    pub theoretical: f64,
    pub last_sectors: Vec<f64>,
    /// Time gained (negative) or lost per sector against the best lap: final for completed
    /// sectors, running for the current one, `None` ahead of it or without a best lap.
    /// They add up to `delta`.
    pub sector_deltas: Vec<Option<f64>>,
    /// The completed lap's sector states and deltas, kept for a moment after the line.
    pub last_sector_state: Vec<SectorState>,
    pub last_sector_deltas: Vec<Option<f64>>,
    /// False once the current lap got invalidated (track limits, …).
    pub valid: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "lowercase")]
#[ts(export)]
pub enum SectorSource {
    #[default]
    Estimated,
    Native,
    Official,
}

/// One completed lap of the player.
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct LapEntry {
    /// 1-based lap number.
    pub lap: u32,
    pub time: f64,
    pub sectors: Vec<f64>,
    pub sector_source: SectorSource,
    /// Per sector: driven clean, so it counts towards the best sectors.
    pub clean: Vec<bool>,
    pub valid: bool,
    pub fuel: Option<f32>,
    /// In-lap or out-lap.
    pub pit: bool,
}

#[derive(Debug, Clone, Default, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Player {
    /// Index into `State::cars`.
    pub car: usize,
    pub speed: f32,
    /// -1 reverse, 0 neutral.
    pub gear: i8,
    pub rpm: f32,
    pub max_rpm: f32,
    pub shift_rpm: f32,
    /// Pedals 0..1, steering -1 (full left) .. 1 (full right).
    pub throttle: f32,
    pub brake: f32,
    pub clutch: f32,
    pub steer: f32,
    /// Native signed tyre slip angles in degrees, ordered FL, FR, RL, RR.
    pub slip_angles_deg: Option<[f32; 4]>,
    /// Rear minus front average slip-angle magnitude, in degrees; unsmoothed.
    pub slip_balance_deg: Option<f32>,
    pub abs_active: bool,
    pub tc_active: bool,
    pub tc: u8,
    pub tc2: u8,
    pub abs: u8,
    /// Brake bias as shown in the car, percent front.
    pub bb: f32,
    pub map: u8,
    /// Setting changed most recently ("tc", "abs", "bb", "map", "tc2") and when.
    pub changed: String,
    pub changed_at: f64,
    pub fuel: Fuel,
    pub tyres: Vec<Tyre>,
    pub lap: Lap,
    pub stint_laps: u32,
    pub pit_stops: u32,
    pub log: Vec<LapEntry>,
}

#[derive(Debug, Clone, Default, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct Car {
    pub idx: usize,
    pub number: u32,
    pub driver: String,
    /// "L. Marchetti".
    pub short: String,
    pub team: String,
    pub model: String,
    pub cls: String,
    /// Driver category: "P", "G", "S", "B" or "" when unknown.
    pub cat: String,
    /// Three-letter nationality code or "".
    pub nat: String,
    pub is_player: bool,

    /// Completed laps and fraction of the current lap.
    pub laps: u32,
    pub pct: f64,
    /// `laps + pct`.
    pub dist: f64,
    pub speed: f32,
    /// World position (meters) and heading (radians).
    pub x: f32,
    pub y: f32,
    pub heading: f32,
    /// `x` / `y` hold a real position; maps leave the car out until then.
    pub located: bool,

    pub pos: u32,
    pub class_pos: u32,
    pub start_pos: u32,
    pub last_lap: f64,
    pub best_lap: f64,
    /// Completed lap times, oldest first (last 80).
    pub lap_times: Vec<f64>,
    /// Lap numbers that were in- or out-laps.
    pub pit_laps: Vec<u32>,

    /// Gap to the class leader and to the class car ahead, seconds.
    pub gap_leader: f64,
    pub gap_ahead: f64,
    pub laps_down: u32,
    pub laps_ahead: u32,
    /// On-track gap to the player (+ ahead) in seconds and meters; laps between the two.
    pub rel_gap: f64,
    pub rel_meters: f64,
    pub rel_laps: i32,
    /// Sideways offset from the player in meters, + = to the player's right.
    pub rel_lateral: f64,

    pub in_pit: bool,
    pub out_lap: bool,
    pub pit_stops: u32,
    /// Pending penalty, e.g. "+5s", "DT", or "".
    pub penalty: String,
}
