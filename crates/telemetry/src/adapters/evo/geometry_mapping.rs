//! Worker-only fitting of a generic EVO native-position to measured-outline map.

use super::sector_learning::{
    CalibrationPair, GeometryCalibrationRun, GeometryOutline, NativeToOutlineMap,
};

const DOMAIN: &str = "evo.graphics.npos@1244.v1";

fn cyclic_delta(a: f64, b: f64) -> f64 {
    (b - a + 0.5).rem_euclid(1.0) - 0.5
}

/// Retain real synchronized pairs at approximately uniform native progress.
pub(super) fn downsample(points: &[CalibrationPair]) -> Option<Vec<CalibrationPair>> {
    if points.len() < 128 {
        return None;
    }
    let mut progress = Vec::with_capacity(points.len());
    let mut total = 0.0;
    progress.push(total);
    for pair in points.windows(2) {
        let step = cyclic_delta(pair[0].raw_npos, pair[1].raw_npos);
        if step <= 0.0 || step > 0.025 {
            return None;
        }
        total += step;
        progress.push(total);
    }
    if total < 0.95 {
        return None;
    }
    if points.len() <= 256 {
        return Some(points.to_vec());
    }
    let mut selected = Vec::with_capacity(256);
    let mut previous = None;
    for i in 0..256 {
        let target = total * i as f64 / 255.0;
        let index = progress
            .partition_point(|value| *value < target)
            .min(points.len() - 1);
        if previous != Some(index) {
            selected.push(points[index].clone());
            previous = Some(index);
        }
    }
    (selected.len() >= 128).then_some(selected)
}

/// Query a previously validated periodic map without fitting or allocating.
pub(super) fn query(map: &NativeToOutlineMap, raw_npos: f64) -> Option<f64> {
    if !raw_npos.is_finite() || !(0.0..=1.0).contains(&raw_npos) || map.raw_npos_knots.len() != 256
    {
        return None;
    }
    let x = raw_npos.rem_euclid(1.0) * 256.0;
    let index = x.floor() as usize;
    let a = map.raw_npos_knots[index];
    let b = map.raw_npos_knots[(index + 1) % 256];
    if !a.is_finite() || !b.is_finite() || !(0.0..1.0).contains(&a) || !(0.0..1.0).contains(&b) {
        return None;
    }
    let step = (b - a).rem_euclid(1.0);
    if step <= 0.0 || step > 0.04 {
        return None;
    }
    Some((a + step * (x - index as f64)).rem_euclid(1.0))
}

/// Invert a validated map: the native position at which the outline reaches `outline_pct`.
pub(super) fn inverse_query(map: &NativeToOutlineMap, outline_pct: f64) -> Option<f64> {
    if !outline_pct.is_finite() || map.raw_npos_knots.len() != 256 {
        return None;
    }
    let target = outline_pct.rem_euclid(1.0);
    for index in 0..256 {
        let a = map.raw_npos_knots[index];
        let b = map.raw_npos_knots[(index + 1) % 256];
        if !a.is_finite() || !b.is_finite() || !(0.0..1.0).contains(&a) || !(0.0..1.0).contains(&b)
        {
            return None;
        }
        let step = (b - a).rem_euclid(1.0);
        if step <= 0.0 || step > 0.04 {
            return None;
        }
        let offset = (target - a).rem_euclid(1.0);
        if offset < step {
            return Some(((index as f64 + offset / step) / 256.0).rem_euclid(1.0));
        }
    }
    None
}

fn fit_run(outline: &GeometryOutline, run: &GeometryCalibrationRun) -> Option<Vec<f64>> {
    if !outline.closed
        || outline.x.len() != 1000
        || outline.y.len() != 1000
        || !(128..=256).contains(&run.points.len())
        || !outline.length.is_finite()
        || outline.length <= 0.0
    {
        return None;
    }
    let n = run.points.len();
    let mut samples: Vec<(f64, f64)> = Vec::with_capacity(n);
    let mut raw_lift = run.points[0].raw_npos;
    let mut previous_accepted: Option<(f64, f64, f32, f32)> = None;
    for i in 0..n {
        let point = &run.points[i];
        if i > 0 {
            let step = cyclic_delta(run.points[i - 1].raw_npos, point.raw_npos);
            if !(0.0..=0.025).contains(&step) || step == 0.0 {
                return None;
            }
            raw_lift += step;
        }
        let before = &run.points[(i + n - 1) % n];
        let after = &run.points[(i + 1) % n];
        let dx = after.x_m - before.x_m;
        let dy = after.y_m - before.y_m;
        let tangent_len = dx.hypot(dy);
        if !tangent_len.is_finite() || tangent_len < 0.1 {
            continue;
        }
        let mut candidates = Vec::new();
        for segment in 0..1000 {
            let next = (segment + 1) % 1000;
            let ax = outline.x[segment];
            let ay = outline.y[segment];
            let sx = outline.x[next] - ax;
            let sy = outline.y[next] - ay;
            let len2 = sx * sx + sy * sy;
            if !len2.is_finite() || len2 <= f32::EPSILON {
                continue;
            }
            if (sx * dx + sy * dy) / (len2.sqrt() * tangent_len) < 0.35 {
                continue;
            }
            let fraction = (((point.x_m - ax) * sx + (point.y_m - ay) * sy) / len2).clamp(0.0, 1.0);
            let distance = (point.x_m - ax - fraction * sx).hypot(point.y_m - ay - fraction * sy);
            if !distance.is_finite() || distance > 30.0 {
                continue;
            }
            let pct = (segment as f64 + f64::from(fraction)) / 1000.0;
            if let Some((_, prev_g, prev_x, prev_y)) = previous_accepted {
                let step = (pct - prev_g).rem_euclid(1.0);
                let moved = f64::from((point.x_m - prev_x).hypot(point.y_m - prev_y));
                if step > (0.03_f64).max(3.0 * moved / outline.length + 0.005) {
                    continue;
                }
            }
            candidates.push((pct.rem_euclid(1.0), distance));
        }
        candidates.sort_by(|a, b| a.1.total_cmp(&b.1));
        let Some(&(pct, distance)) = candidates.first() else {
            continue;
        };
        if candidates
            .iter()
            .skip(1)
            .any(|&(other, d)| cyclic_delta(pct, other).abs() > 0.015 && d - distance <= 2.0)
        {
            continue;
        }
        let lifted_g = if let Some((previous_raw, previous_g, _, _)) = previous_accepted {
            if raw_lift - previous_raw > 0.025 {
                return None;
            }
            previous_g + (pct - previous_g).rem_euclid(1.0)
        } else {
            pct
        };
        samples.push((raw_lift, lifted_g));
        previous_accepted = Some((raw_lift, lifted_g, point.x_m, point.y_m));
    }
    if samples.len() < 128 {
        return None;
    }
    let &(first_raw, first_g) = samples.first()?;
    // A complete run may include the closing boundary itself. The periodic extension
    // below represents that boundary, so retain only samples strictly before it.
    while samples
        .last()
        .is_some_and(|sample| sample.0 >= first_raw + 1.0 - 1e-9)
    {
        samples.pop();
    }
    if samples.len() < 128 {
        return None;
    }
    let &(last_raw, last_g) = samples.last()?;
    if last_raw - first_raw < 0.95
        || first_raw + 1.0 - last_raw > 0.025
        || !(0.90..=1.10).contains(&(last_g - first_g))
    {
        return None;
    }
    let closing_g = first_g + 1.0 - last_g;
    if closing_g <= 0.0 || closing_g > 0.04 {
        return None;
    }
    samples.push((first_raw + 1.0, first_g + 1.0));
    let mut knots = Vec::with_capacity(256);
    for i in 0..256 {
        let raw = i as f64 / 256.0;
        let x = first_raw + (raw - first_raw).rem_euclid(1.0);
        let index = samples
            .partition_point(|sample| sample.0 <= x)
            .saturating_sub(1)
            .min(samples.len() - 2);
        let (a, ga) = samples[index];
        let (b, gb) = samples[index + 1];
        if b <= a || b - a > 0.025 {
            return None;
        }
        knots.push((ga + (gb - ga) * ((x - a) / (b - a))).rem_euclid(1.0));
    }
    Some(knots)
}

/// Fit at most four retained runs, rejecting runs that disagree with the first accepted fit.
pub(super) fn fit(
    outline: &GeometryOutline,
    runs: &[GeometryCalibrationRun],
) -> Option<NativeToOutlineMap> {
    let mut accepted: Vec<(u64, Vec<f64>)> = Vec::new();
    for run in runs.iter().rev().take(4) {
        let Some(knots) = fit_run(outline, run) else {
            continue;
        };
        if let Some((_, reference)) = accepted.first()
            && knots
                .iter()
                .zip(reference)
                .any(|(a, b)| cyclic_delta(*a, *b).abs() > 0.015)
        {
            continue;
        }
        accepted.push((run.fingerprint, knots));
    }
    let reference = &accepted.first()?.1;
    let mut result = Vec::with_capacity(256);
    for i in 0..256 {
        let mut values: Vec<_> = accepted
            .iter()
            .map(|(_, knots)| reference[i] + cyclic_delta(reference[i], knots[i]))
            .collect();
        values.sort_by(f64::total_cmp);
        let center = if values.len() % 2 == 0 {
            (values[values.len() / 2 - 1] + values[values.len() / 2]) / 2.0
        } else {
            values[values.len() / 2]
        };
        let mut deviations: Vec<_> = values.iter().map(|v| (v - center).abs()).collect();
        deviations.sort_by(f64::total_cmp);
        if deviations[deviations.len() / 2] > 0.007 {
            return None;
        }
        result.push(center.rem_euclid(1.0));
    }
    Some(NativeToOutlineMap {
        coordinate_domain: DOMAIN.into(),
        geometry_revision: outline.geometry_revision,
        raw_npos_knots: result,
        source_fingerprints: accepted.iter().map(|(id, _)| *id).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::super::sector_learning::CalibrationPair;
    use super::*;

    fn circle() -> (GeometryOutline, GeometryCalibrationRun) {
        let radius = 500.0;
        let outline = GeometryOutline {
            name: "Test".into(),
            length: std::f64::consts::TAU * radius,
            x: (0..1000)
                .map(|i| (radius * (std::f64::consts::TAU * i as f64 / 1000.0).cos()) as f32)
                .collect(),
            y: (0..1000)
                .map(|i| (radius * (std::f64::consts::TAU * i as f64 / 1000.0).sin()) as f32)
                .collect(),
            closed: true,
            geometry_revision: 4,
        };
        let run = GeometryCalibrationRun {
            fingerprint: 7,
            points: (0..256)
                .map(|i| {
                    let raw = i as f64 / 256.0;
                    let angle = std::f64::consts::TAU * (raw + 0.19);
                    CalibrationPair {
                        raw_npos: raw,
                        x_m: (radius * angle.cos()) as f32,
                        y_m: (radius * angle.sin()) as f32,
                    }
                })
                .collect(),
        };
        (outline, run)
    }

    #[test]
    fn shifted_geometry_seam_and_last_native_interval_interpolate() {
        let (outline, run) = circle();
        let map = fit(&outline, &[run]).unwrap();
        for raw in [0.0, 0.35, 0.81, 0.997, 1.0] {
            let expected = (raw + 0.19_f64).rem_euclid(1.0);
            assert!(cyclic_delta(expected, query(&map, raw).unwrap()).abs() < 0.001);
        }
        assert_eq!(map.source_fingerprints, [7]);
    }

    #[test]
    fn inverse_query_round_trips_through_the_seam() {
        let (outline, run) = circle();
        let map = fit(&outline, &[run]).unwrap();
        for raw in [0.0, 0.2, 0.5, 0.805, 0.81, 0.99] {
            let outline_pct = query(&map, raw).unwrap();
            let back = inverse_query(&map, outline_pct).unwrap();
            assert!(cyclic_delta(raw, back).abs() < 1e-6, "{raw} -> {back}");
        }
    }

    #[test]
    fn nonlinear_mapping_does_not_treat_native_percent_as_geometry_percent() {
        let (outline, mut run) = circle();
        for pair in &mut run.points {
            let raw = pair.raw_npos;
            let geometry = if raw <= 0.35 {
                0.19 + raw * (0.23 / 0.35)
            } else if raw <= 0.58 {
                0.42 + (raw - 0.35) * (0.21 / 0.23)
            } else {
                0.63 + (raw - 0.58) * (0.56 / 0.42)
            };
            let angle = geometry * std::f64::consts::TAU;
            pair.x_m = (500.0 * angle.cos()) as f32;
            pair.y_m = (500.0 * angle.sin()) as f32;
        }
        let map = fit(&outline, &[run]).unwrap();
        assert!(cyclic_delta(query(&map, 0.35).unwrap(), 0.42).abs() < 0.002);
        assert!(cyclic_delta(query(&map, 0.58).unwrap(), 0.63).abs() < 0.002);
        assert!(cyclic_delta(query(&map, 0.997).unwrap(), 0.186).abs() < 0.002);
    }

    #[test]
    fn sparse_and_reversed_runs_never_produce_a_map() {
        let (outline, mut run) = circle();
        run.points.drain(50..70);
        assert!(fit(&outline, &[run]).is_none());
        let (outline, mut run) = circle();
        run.points.swap(100, 101);
        assert!(fit(&outline, &[run]).is_none());
    }

    #[test]
    fn run_including_both_exact_lap_boundaries_can_be_fitted() {
        let (outline, mut run) = circle();
        for (i, pair) in run.points.iter_mut().enumerate() {
            let raw = i as f64 / 255.0;
            let angle = (raw + 0.19) * std::f64::consts::TAU;
            pair.raw_npos = raw;
            pair.x_m = (500.0 * angle.cos()) as f32;
            pair.y_m = (500.0 * angle.sin()) as f32;
        }
        let map = fit(&outline, &[run]).unwrap();
        assert!(cyclic_delta(query(&map, 0.997).unwrap(), 0.187).abs() < 0.002);
    }

    #[test]
    fn ambiguous_parallel_branch_does_not_choose_an_arbitrary_road() {
        let (mut outline, run) = circle();
        for i in 0..50 {
            outline.x[500 + i] = outline.x[190 + i];
            outline.y[500 + i] = outline.y[190 + i];
        }
        assert!(fit(&outline, &[run]).is_none());
    }
}
