//! Native-position timing interpolation, independent of track geometry.

#[derive(Clone, Copy, Debug)]
pub(super) struct Sample {
    pub clock_ms: u32,
    pub raw_npos: f64,
}

/// One clean timing run bounded by independently reported player lap events.
pub(super) struct CompletedLap {
    pub counter: u32,
    pub lap_ms: u32,
    pub origin: f64,
    pub samples: Vec<Sample>,
    pub solo: bool,
    pub calibration: Vec<super::sector_learning::CalibrationPair>,
}

#[derive(Default)]
pub(super) struct Tracker {
    previous: Option<super::sector_learning::TelemetrySample>,
    origin: Option<f64>,
    samples: Vec<Sample>,
    calibration: Vec<super::sector_learning::CalibrationPair>,
    clean: bool,
    solo: bool,
    stagnant_seconds: f64,
    episode_invalid: bool,
    counter_event: Option<(f64, u32, u32)>,
    reset_event: Option<ResetEvent>,
}

struct ResetEvent {
    seconds: f64,
    finish_clock_ms: u32,
    first: Sample,
    origin: Option<f64>,
    preceding_origin: Option<f64>,
    preceding_samples: Vec<Sample>,
    preceding_calibration: Vec<super::sector_learning::CalibrationPair>,
    preceding_clean: bool,
    preceding_solo: bool,
    post_solo: bool,
    post: Vec<Sample>,
    post_calibration: Vec<super::sector_learning::CalibrationPair>,
}

impl Tracker {
    pub fn invalidate(&mut self) {
        self.previous = None;
        self.origin = None;
        self.samples.clear();
        self.calibration.clear();
        self.clean = false;
        self.stagnant_seconds = 0.0;
        self.episode_invalid = true;
        self.counter_event = None;
        self.reset_event = None;
    }

    /// Returns a corroborated boundary and, if available, the preceding clean lap.
    pub fn sample(
        &mut self,
        sample: &super::sector_learning::TelemetrySample,
    ) -> Option<(f64, Option<CompletedLap>)> {
        let previous = self.previous.replace(sample.clone())?;
        let dt = sample.seconds - previous.seconds;
        let delta = (sample.native_npos - previous.native_npos + 0.5).rem_euclid(1.0) - 0.5;
        let physical_jump = previous
            .position
            .zip(sample.position)
            .is_some_and(|(a, b)| {
                f64::from((a.0 - b.0).hypot(a.1 - b.1))
                    > (3.0 * f64::from(sample.speed_mps) * dt + 15.0).max(30.0)
            });
        let continuous = sample.closed
            && previous.lap_valid
            && !previous.in_pit
            && sample.lap_valid
            && !sample.in_pit
            && sample.speed_mps.is_finite()
            && (0.0..=120.0).contains(&sample.speed_mps)
            && dt > 0.0
            && dt <= 0.25
            && (0.0..=0.025).contains(&delta)
            && !physical_jump;
        if !continuous {
            self.invalidate();
            self.previous = Some(sample.clone());
            return None;
        }
        self.stagnant_seconds = if delta <= 1e-7 || sample.speed_mps < 0.5 {
            self.stagnant_seconds + dt
        } else {
            0.0
        };
        if self.stagnant_seconds > 0.75 {
            self.invalidate();
            self.previous = Some(sample.clone());
            return None;
        }
        self.solo &= sample.active_cars == 1;
        if sample.lap_counter != previous.lap_counter {
            if sample.lap_counter != previous.lap_counter.saturating_add(1)
                || self.counter_event.is_some()
            {
                self.invalidate();
                self.previous = Some(sample.clone());
                return None;
            }
            self.counter_event = Some((sample.seconds, sample.lap_counter, sample.last_lap_ms));
        }
        if let Some(event) = self.counter_event.as_mut()
            && event.2 == 0
            && sample.last_lap_ms > 0
        {
            event.2 = sample.last_lap_ms;
        }
        let reset = sample.lap_clock_ms + 1000 < previous.lap_clock_ms;
        if reset {
            if self.reset_event.is_some() || sample.lap_clock_ms > 150 {
                self.invalidate();
                self.previous = Some(sample.clone());
                return None;
            }
            let first = Sample {
                clock_ms: sample.lap_clock_ms,
                raw_npos: sample.native_npos,
            };
            self.reset_event = Some(ResetEvent {
                seconds: sample.seconds,
                finish_clock_ms: previous.lap_clock_ms,
                first,
                origin: (sample.lap_clock_ms == 0).then_some(sample.native_npos),
                preceding_origin: self.origin.take(),
                preceding_samples: std::mem::take(&mut self.samples),
                preceding_calibration: std::mem::take(&mut self.calibration),
                preceding_clean: self.clean,
                preceding_solo: self.solo,
                post_solo: sample.active_cars == 1,
                post: vec![first],
                post_calibration: sample
                    .position
                    .map(|(x, y)| {
                        vec![super::sector_learning::CalibrationPair {
                            raw_npos: sample.native_npos,
                            x_m: x,
                            y_m: y,
                        }]
                    })
                    .unwrap_or_default(),
            });
        } else if let Some(reset) = self.reset_event.as_mut() {
            if sample.lap_clock_ms <= previous.lap_clock_ms || reset.post.len() >= 64 {
                self.invalidate();
                self.previous = Some(sample.clone());
                return None;
            }
            let next = Sample {
                clock_ms: sample.lap_clock_ms,
                raw_npos: sample.native_npos,
            };
            reset.post_solo &= sample.active_cars == 1;
            reset.post.push(next);
            if let Some((x, y)) = sample.position {
                reset
                    .post_calibration
                    .push(super::sector_learning::CalibrationPair {
                        raw_npos: sample.native_npos,
                        x_m: x,
                        y_m: y,
                    });
            }
            if reset.origin.is_none()
                && next.clock_ms <= 250
                && next.clock_ms > reset.first.clock_ms
            {
                let elapsed = next.clock_ms - reset.first.clock_ms;
                let movement = (next.raw_npos - reset.first.raw_npos + 0.5).rem_euclid(1.0) - 0.5;
                let velocity = movement / (f64::from(elapsed) / 1000.0);
                if elapsed <= 150
                    && movement >= 0.0
                    && velocity * f64::from(sample.track_length_m) <= 360.0
                {
                    reset.origin = Some(
                        (reset.first.raw_npos
                            - velocity * f64::from(reset.first.clock_ms) / 1000.0)
                            .rem_euclid(1.0),
                    );
                }
            }
        }
        if self
            .counter_event
            .is_some_and(|event| sample.seconds - event.0 > 3.0)
            || self
                .reset_event
                .as_ref()
                .is_some_and(|event| sample.seconds - event.seconds > 3.0)
        {
            self.invalidate();
            self.previous = Some(sample.clone());
            return None;
        }
        if let (Some((event_time, counter, lap_ms)), Some(reset)) =
            (self.counter_event, self.reset_event.as_ref())
            && (event_time - reset.seconds).abs() <= 3.0
            && lap_ms > 0
            && let Some(origin) = reset.origin
        {
            let reset = self.reset_event.take().unwrap();
            self.counter_event = None;
            if lap_ms.abs_diff(reset.finish_clock_ms) > 1000 {
                self.invalidate();
                self.previous = Some(sample.clone());
                return None;
            }
            let completed = reset.preceding_origin.and_then(|prior| {
                (reset.preceding_clean && reset.preceding_samples.len() >= 2).then_some(
                    CompletedLap {
                        counter,
                        lap_ms,
                        origin: prior,
                        samples: reset.preceding_samples,
                        solo: reset.preceding_solo,
                        calibration: reset.preceding_calibration,
                    },
                )
            });
            self.origin = Some(origin);
            self.samples = reset.post;
            self.calibration = reset.post_calibration;
            self.clean = true;
            self.solo = reset.post_solo;
            let invalid_episode = std::mem::take(&mut self.episode_invalid);
            if invalid_episode {
                return None;
            }
            return Some((origin, completed));
        }
        if self.reset_event.is_some() {
            return None;
        }
        if self.origin.is_some() {
            if sample.lap_clock_ms <= previous.lap_clock_ms || self.samples.len() >= 24_000 {
                self.clean = false;
            }
            if self.clean {
                self.samples.push(Sample {
                    clock_ms: sample.lap_clock_ms,
                    raw_npos: sample.native_npos,
                });
                if let Some((x, y)) = sample.position {
                    self.calibration
                        .push(super::sector_learning::CalibrationPair {
                            raw_npos: sample.native_npos,
                            x_m: x,
                            y_m: y,
                        });
                }
            }
        }
        None
    }
}

/// Interpolate log split instants in a clean, forward native lap.
pub(super) fn split_positions(
    samples: &[Sample],
    origin: f64,
    durations_ms: &[u32],
    track_length_m: f64,
) -> Option<Vec<f64>> {
    if samples.len() < 2
        || durations_ms.is_empty()
        || durations_ms.len() > 10
        || !origin.is_finite()
        || !(0.0..=1.0).contains(&origin)
        || !track_length_m.is_finite()
        || track_length_m < 100.0
        || durations_ms.contains(&0)
    {
        return None;
    }
    let mut unwrapped = Vec::with_capacity(samples.len());
    let mut progress = 0.0;
    for (index, sample) in samples.iter().enumerate() {
        if !sample.raw_npos.is_finite() || !(0.0..=1.0).contains(&sample.raw_npos) {
            return None;
        }
        if index > 0 {
            let previous = samples[index - 1];
            let dt = sample.clock_ms.checked_sub(previous.clock_ms)?;
            let delta = (sample.raw_npos - previous.raw_npos + 0.5).rem_euclid(1.0) - 0.5;
            if dt == 0 || dt > 250 || delta < 0.0 || delta > 0.025 {
                return None;
            }
            progress += delta;
        }
        unwrapped.push(progress);
    }
    if progress < 0.9 {
        return None;
    }
    let mut elapsed = 0u32;
    let mut boundaries = Vec::new();
    for duration in durations_ms.iter().take(durations_ms.len() - 1) {
        elapsed = elapsed.checked_add(*duration)?;
        let end = samples.partition_point(|sample| sample.clock_ms < elapsed);
        if end == 0 || end >= samples.len() {
            return None;
        }
        let a = samples[end - 1];
        let b = samples[end];
        let ratio = f64::from(elapsed - a.clock_ms) / f64::from(b.clock_ms - a.clock_ms);
        let raw = (samples[0].raw_npos
            + unwrapped[end - 1]
            + ratio * (unwrapped[end] - unwrapped[end - 1]))
            .rem_euclid(1.0);
        boundaries.push(raw);
    }
    let width = (20.0 / track_length_m).max(0.002);
    let mut previous = 0.0;
    for &raw in &boundaries {
        let phase = (raw - origin).rem_euclid(1.0);
        if phase - previous < width {
            return None;
        }
        previous = phase;
    }
    if 1.0 - previous < width {
        return None;
    }
    Some(boundaries)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn telemetry(
        seconds: f64,
        clock: u32,
        count: u32,
        raw: f64,
    ) -> super::super::sector_learning::TelemetrySample {
        super::super::sector_learning::TelemetrySample {
            epoch: 1,
            native_npos: raw,
            closed: true,
            seconds,
            lap_counter: count,
            lap_clock_ms: clock,
            last_lap_ms: 100_000,
            lap_valid: true,
            in_pit: false,
            active_cars: 1,
            speed_mps: 40.0,
            track_length_m: 4000.0,
            position: None,
        }
    }

    #[test]
    fn native_seam_does_not_create_a_boundary() {
        let mut tracker = Tracker::default();
        assert!(tracker.sample(&telemetry(0.0, 50_000, 3, 0.999)).is_none());
        assert!(tracker.sample(&telemetry(0.1, 50_100, 3, 0.001)).is_none());
        let mut boundary = telemetry(0.2, 0, 4, 0.002);
        boundary.last_lap_ms = 50_200;
        assert!(tracker.sample(&boundary).is_some());
    }

    #[test]
    fn counter_and_clock_can_arrive_in_either_order() {
        for counter_first in [true, false] {
            let mut tracker = Tracker::default();
            tracker.sample(&telemetry(0.0, 99_800, 3, 0.021));
            let first = if counter_first {
                telemetry(0.1, 99_900, 4, 0.022)
            } else {
                telemetry(0.1, 20, 3, 0.0232)
            };
            assert!(tracker.sample(&first).is_none());
            let second = if counter_first {
                telemetry(0.2, 20, 4, 0.0232)
            } else {
                telemetry(0.2, 120, 4, 0.0242)
            };
            let result = tracker.sample(&second);
            let result = result.or_else(|| tracker.sample(&telemetry(0.3, 120, 4, 0.0242)));
            let (origin, _) = result.expect("paired boundary");
            assert!((origin - 0.023).abs() < 0.0001);
        }
    }

    #[test]
    fn full_lap_is_bounded_by_player_events_and_splits_use_native_clock() {
        let mut tracker = Tracker::default();
        tracker.sample(&telemetry(0.0, 99_900, 0, 0.022));
        assert!(
            tracker
                .sample(&telemetry(0.1, 0, 1, 0.023))
                .unwrap()
                .1
                .is_none()
        );
        for i in 1..1000 {
            let raw = (0.023 + f64::from(i) / 1000.0).rem_euclid(1.0);
            assert!(
                tracker
                    .sample(&telemetry(0.1 + f64::from(i) * 0.1, i * 100, 1, raw))
                    .is_none()
            );
        }
        let (_, lap) = tracker.sample(&telemetry(100.1, 0, 2, 0.023)).unwrap();
        let lap = lap.unwrap();
        assert_eq!(lap.counter, 2);
        assert!(lap.solo);
        let splits =
            split_positions(&lap.samples, lap.origin, &[30_000, 35_000, 35_000], 4000.0).unwrap();
        assert!((splits[0] - 0.323).abs() < 1e-6);
        assert!((splits[1] - 0.673).abs() < 1e-6);
    }

    #[test]
    fn consecutive_clean_laps_stay_eligible() {
        let mut tracker = Tracker::default();
        tracker.sample(&telemetry(0.0, 39_900, 0, 0.0205));
        let mut start = telemetry(0.1, 0, 1, 0.023);
        start.last_lap_ms = 40_000;
        tracker.sample(&start);
        for lap in 1..=3u32 {
            for step in 1..400u32 {
                let mut sample = telemetry(
                    0.1 + f64::from(lap - 1) * 40.0 + f64::from(step) * 0.1,
                    step * 100,
                    lap,
                    (0.023 + f64::from(step) / 400.0).rem_euclid(1.0),
                );
                sample.last_lap_ms = 40_000;
                tracker.sample(&sample);
            }
            let mut boundary = telemetry(0.1 + f64::from(lap) * 40.0, 0, lap + 1, 0.023);
            boundary.last_lap_ms = 40_000;
            let (_, completed) = tracker.sample(&boundary).expect("boundary");
            assert!(completed.is_some(), "lap {lap} was rejected");
        }
    }

    #[test]
    fn pit_and_invalid_samples_cannot_create_clean_laps() {
        for pit in [true, false] {
            let mut tracker = Tracker::default();
            tracker.sample(&telemetry(0.0, 99_900, 0, 0.022));
            tracker.sample(&telemetry(0.1, 0, 1, 0.023));
            for i in 1..1000u32 {
                let mut sample = telemetry(
                    0.1 + f64::from(i) * 0.1,
                    i * 100,
                    1,
                    (0.023 + f64::from(i) / 1000.0).rem_euclid(1.0),
                );
                if i == 500 {
                    sample.in_pit = pit;
                    sample.lap_valid = pit;
                }
                tracker.sample(&sample);
            }
            let result = tracker.sample(&telemetry(100.1, 0, 2, 0.023));
            assert!(
                result.is_none(),
                "an invalid episode must not teach an origin"
            );
        }
    }

    #[test]
    fn synthetic_splits_interpolate_across_native_seam_without_geometry() {
        let origin = 0.023;
        let samples: Vec<_> = (0..=1200)
            .map(|i| Sample {
                clock_ms: i * 100,
                raw_npos: (origin + f64::from(i) / 1200.0).rem_euclid(1.0),
            })
            .collect();
        let splits = split_positions(&samples, origin, &[40_000, 35_000, 45_000], 4000.0).unwrap();
        assert!((splits[0] - (origin + 1.0 / 3.0)).abs() < 1e-8);
        assert!((splits[1] - (origin + 0.625)).abs() < 1e-8);
    }

    #[test]
    fn gaps_and_reverse_cannot_produce_split_positions() {
        let mut samples: Vec<_> = (0..=1000)
            .map(|i| Sample {
                clock_ms: i * 100,
                raw_npos: i as f64 / 1000.0,
            })
            .collect();
        samples.remove(100);
        samples.remove(100);
        assert!(split_positions(&samples, 0.0, &[30_000, 30_000, 40_000], 4000.0).is_none());
        samples[100].raw_npos = 0.05;
        assert!(split_positions(&samples, 0.0, &[30_000, 30_000, 40_000], 4000.0).is_none());
    }
}
