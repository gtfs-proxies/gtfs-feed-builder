//! Shape geometry: simplify lines, share equal ones, and place stops along them.
//!
//! Distances along a line are measured on the original geometry, so simplifying a
//! line does not shorten it.

use std::collections::HashMap;

const EARTH_RADIUS_M: f64 = 6_371_008.8;
/// A stop may match any pass of the line that is at most this much further than the nearest.
const PASS_MARGIN_M: f64 = 50.0;
/// Passing a stop in the wrong direction is as bad as being this much further away.
const AGAINST_M: f64 = 50.0;
/// Source distances are rounded and measured differently; ignore smaller mismatches.
const HINT_SLACK_M: f64 = 150.0;

/// Metres east and north on a `Plane`.
pub type Xy = [f64; 2];

/// Latitude and longitude in degrees.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LatLon(pub f64, pub f64);

impl LatLon {
    /// Rounded to the six decimals that are written to the feed.
    fn rounded(self) -> (i64, i64) {
        ((self.0 * 1e6).round() as i64, (self.1 * 1e6).round() as i64)
    }

    /// The point at a fraction of the way to another one nearby.
    pub fn towards(self, other: Self, fraction: f64) -> Self {
        Self(
            self.0 + (other.0 - self.0) * fraction,
            self.1 + (other.1 - self.1) * fraction,
        )
    }

    pub fn metres_to(self, other: Self) -> f64 {
        let (lat1, lat2) = (self.0.to_radians(), other.0.to_radians());
        let half_lat = (lat2 - lat1) / 2.0;
        let half_lon = (other.1 - self.1).to_radians() / 2.0;
        let h = half_lat.sin().powi(2) + lat1.cos() * lat2.cos() * half_lon.sin().powi(2);
        2.0 * EARTH_RADIUS_M * h.sqrt().min(1.0).asin()
    }
}

/// A flat map in metres, accurate enough within one metropolitan area.
#[derive(Clone, Copy)]
pub struct Plane {
    cos_lat: f64,
}

impl Plane {
    pub fn at(latitude: f64) -> Self {
        Self {
            cos_lat: latitude.to_radians().cos(),
        }
    }

    pub fn project(self, p: LatLon) -> Xy {
        [
            p.1.to_radians() * EARTH_RADIUS_M * self.cos_lat,
            p.0.to_radians() * EARTH_RADIUS_M,
        ]
    }
}

pub fn distance(a: Xy, b: Xy) -> f64 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}

/// The closest point of segment `a`-`b` to `p`, as distance and fraction of the segment.
/// Fractions below `from` are not considered.
pub fn nearest(p: Xy, a: Xy, b: Xy, from: f64) -> (f64, f64) {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let length2 = dx * dx + dy * dy;
    let t = if length2 > 0.0 {
        (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / length2).clamp(from, 1.0)
    } else {
        from
    };
    (distance(p, [a[0] + t * dx, a[1] + t * dy]), t)
}

pub struct Line {
    pub points: Vec<LatLon>,
    /// Centimetres from the start of the line, strictly increasing.
    pub along: Vec<i64>,
    xy: Vec<Xy>,
}

impl Line {
    /// Build a simplified line. Returns `None` if fewer than two distinct points remain.
    pub fn new(points: &[LatLon], plane: Plane, tolerance: f64) -> Option<Self> {
        let mut distinct: Vec<LatLon> = Vec::with_capacity(points.len());
        for point in points {
            if distinct.last().map(|p| p.rounded()) != Some(point.rounded()) {
                distinct.push(*point);
            }
        }
        if distinct.len() < 2 {
            return None;
        }
        let xy: Vec<Xy> = distinct.iter().map(|p| plane.project(*p)).collect();
        let mut metres = 0.0;
        let mut along = vec![0];
        for pair in distinct.windows(2) {
            metres += pair[0].metres_to(pair[1]);
            along.push((metres * 100.0).round() as i64);
        }
        let mut line = Self {
            points: Vec::new(),
            along: Vec::new(),
            xy: Vec::new(),
        };
        for index in simplify(&xy, tolerance) {
            if line.along.last().is_none_or(|last| *last < along[index]) {
                line.points.push(distinct[index]);
                line.along.push(along[index]);
                line.xy.push(xy[index]);
            }
        }
        (line.points.len() >= 2).then_some(line)
    }

    fn length(&self) -> i64 {
        self.along.last().copied().unwrap_or(0)
    }

    /// Whether every vertex of `self` lies near `other`, visited in the same order.
    fn follows(&self, other: &Self, tolerance: f64) -> bool {
        let mut segment = 0;
        let mut from = 0.0;
        self.xy.iter().all(|p| {
            while segment + 1 < other.xy.len() {
                let (gap, t) = nearest(*p, other.xy[segment], other.xy[segment + 1], from);
                if gap <= tolerance {
                    from = t;
                    return true;
                }
                segment += 1;
                from = 0.0;
            }
            false
        })
    }

    fn matches(&self, other: &Self, tolerance: f64) -> bool {
        distance(self.xy[0], other.xy[0]) <= tolerance
            && distance(self.xy[self.xy.len() - 1], other.xy[other.xy.len() - 1]) <= tolerance
            && self.follows(other, tolerance)
            && other.follows(self, tolerance)
    }
}

/// Douglas-Peucker: the indexes of the points to keep.
fn simplify(xy: &[Xy], tolerance: f64) -> Vec<usize> {
    let last = xy.len() - 1;
    let mut keep = vec![false; xy.len()];
    keep[0] = true;
    keep[last] = true;
    let mut open = vec![(0, last)];
    while let Some((a, b)) = open.pop() {
        let furthest = (a + 1..b)
            .map(|i| (nearest(xy[i], xy[a], xy[b], 0.0).0, i))
            .max_by(|x, y| x.0.total_cmp(&y.0).then(y.1.cmp(&x.1)));
        if let Some((gap, i)) = furthest
            && gap > tolerance
        {
            keep[i] = true;
            open.push((a, i));
            open.push((i, b));
        }
    }
    (0..xy.len()).filter(|i| keep[*i]).collect()
}

/// For every line, the index of the first line with the same geometry (often itself).
pub fn share(lines: &[Line], tolerance: f64) -> Vec<usize> {
    let cell = tolerance.max(0.01);
    let key = |p: Xy| ((p[0] / cell).floor() as i64, (p[1] / cell).floor() as i64);
    let mut by_start: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
    let mut result = Vec::with_capacity(lines.len());
    for (index, line) in lines.iter().enumerate() {
        let (x, y) = key(line.xy[0]);
        let same = (x - 1..=x + 1)
            .flat_map(|x| (y - 1..=y + 1).map(move |y| (x, y)))
            .filter_map(|cell| by_start.get(&cell))
            .flatten()
            .copied()
            .filter(|other| line.matches(&lines[*other], tolerance))
            .min();
        if same.is_none() {
            by_start.entry((x, y)).or_default().push(index);
        }
        result.push(same.unwrap_or(index));
    }
    result
}

pub struct Placement {
    /// Centimetres along the line for every stop, strictly increasing.
    pub along: Vec<i64>,
    /// The largest distance in metres between a stop and its place on the line. Counts
    /// how far a stop had to be moved along the line to keep the distances increasing.
    pub worst_gap: f64,
}

struct Pass {
    gap: f64,
    /// Metres along the line.
    at: f64,
    /// The direction of the line, of any length.
    heading: Xy,
}

/// All places where the line passes close to a stop: the points where walking on in
/// either direction leads away from it.
fn passes(line: &Line, stop: Xy) -> Vec<Pass> {
    let nearest: Vec<(f64, f64)> = line
        .xy
        .windows(2)
        .map(|ends| nearest(stop, ends[0], ends[1], 0.0))
        .collect();
    let limit = nearest.iter().map(|n| n.0).fold(f64::INFINITY, f64::min) + PASS_MARGIN_M;
    let mut passes = Vec::new();
    for (i, &(gap, t)) in nearest.iter().enumerate() {
        // At a corner the next segment must lead away too. Its own `t` is then 0, which
        // is not counted again.
        let turns_away = match t {
            0.0 => i == 0,
            1.0 => nearest.get(i + 1).is_none_or(|next| next.1 == 0.0),
            _ => true,
        };
        if turns_away && gap <= limit {
            let (from, to) = (
                line.along[i] as f64 / 100.0,
                line.along[i + 1] as f64 / 100.0,
            );
            let (a, b) = (line.xy[i], line.xy[i + 1]);
            passes.push(Pass {
                gap,
                at: from + t * (to - from),
                heading: [b[0] - a[0], b[1] - a[1]],
            });
        }
    }
    passes
}

/// Place stops along a line in travel order. `hints` are the source's own distances in
/// metres; only the differences between them are used, to choose between passes of a loop.
/// `against` tells whether a stop is only served in the opposite of a direction. Passes in
/// such a direction are avoided if another one is at most `detour` metres further away.
pub fn place(
    line: &Line,
    stops: &[Xy],
    hints: &[Option<f64>],
    against: impl Fn(usize, Xy) -> bool,
    detour: f64,
) -> Placement {
    // The cheapest way to reach each pass of the current stop, and where it came from.
    let mut table: Vec<Vec<(f64, usize)>> = Vec::with_capacity(stops.len());
    let candidates: Vec<Vec<Pass>> = stops.iter().map(|stop| passes(line, *stop)).collect();
    for (i, options) in candidates.iter().enumerate() {
        let nearest_gap = options.iter().map(|p| p.gap).fold(f64::INFINITY, f64::min);
        let step_hint = match (i.checked_sub(1).and_then(|j| hints[j]), hints[i]) {
            (Some(before), Some(now)) => Some(now - before),
            _ => None,
        };
        // How close the line comes to the stop in a direction in which it can be served.
        let served = options
            .iter()
            .filter(|pass| !against(i, pass.heading))
            .map(|pass| pass.gap)
            .fold(f64::INFINITY, f64::min);
        let row = options
            .iter()
            .map(|pass| {
                let mut own = ((pass.gap - nearest_gap) / 10.0).powi(2);
                if served <= pass.gap + detour && against(i, pass.heading) {
                    own += (AGAINST_M / 10.0).powi(2);
                }
                let Some(previous) = i.checked_sub(1) else {
                    return (own, 0);
                };
                let (cost, from) = candidates[previous]
                    .iter()
                    .zip(&table[previous])
                    .enumerate()
                    .map(|(j, (before, (cost, _)))| {
                        let step = pass.at - before.at;
                        // Going backwards is only plausible for a few metres of noise.
                        let backwards = (-step).max(0.0).powi(2);
                        let mismatch = step_hint.map_or(0.0, |hint| {
                            (((step - hint).abs() - HINT_SLACK_M).max(0.0) / 50.0).powi(2)
                        });
                        // With nothing else to go by, prefer the earlier pass.
                        (cost + backwards + mismatch + step.max(0.0) * 1e-6, j)
                    })
                    .min_by(|a, b| a.0.total_cmp(&b.0))
                    .unwrap_or((0.0, 0));
                (cost + own, from)
            })
            .collect();
        table.push(row);
    }

    let mut along = vec![0; stops.len()];
    let mut gaps = vec![0.0; stops.len()];
    let mut choice = table.last().and_then(|row| {
        let best = row
            .iter()
            .enumerate()
            .min_by(|a, b| a.1.0.total_cmp(&b.1.0));
        best.map(|(index, _)| index)
    });
    for i in (0..stops.len()).rev() {
        let Some(index) = choice else { break };
        let pass = &candidates[i][index];
        along[i] = (pass.at * 100.0).round() as i64;
        gaps[i] = pass.gap;
        choice = Some(table[i][index].1);
    }

    // Consumers require strictly increasing distances that stay within the line.
    let wanted = along.clone();
    for i in 1..along.len() {
        along[i] = along[i].max(along[i - 1] + 1);
    }
    let mut limit = line.length();
    for value in along.iter_mut().rev() {
        *value = (*value).min(limit).max(0);
        limit = *value - 1;
    }
    let worst_gap = (0..along.len())
        .map(|i| gaps[i] + (along[i] - wanted[i]).abs() as f64 / 100.0)
        .fold(0.0, f64::max);
    Placement { along, worst_gap }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LAT: f64 = 50.0;

    /// A point given in metres east and north of a fixed origin.
    fn at(x: f64, y: f64) -> LatLon {
        let metres_per_degree = EARTH_RADIUS_M.to_radians();
        LatLon(
            LAT + y / metres_per_degree,
            19.0 + x / (metres_per_degree * LAT.to_radians().cos()),
        )
    }

    fn line(points: &[(f64, f64)]) -> Line {
        let points: Vec<LatLon> = points.iter().map(|(x, y)| at(*x, *y)).collect();
        Line::new(&points, Plane::at(LAT), 0.64).unwrap()
    }

    fn metres(line: &Line, stops: &[(f64, f64)], hints: &[Option<f64>]) -> Vec<f64> {
        let xy: Vec<Xy> = stops
            .iter()
            .map(|(x, y)| Plane::at(LAT).project(at(*x, *y)))
            .collect();
        let placed = place(line, &xy, hints, |_, _| false, 0.0).along;
        placed
            .iter()
            .map(|cm| (*cm as f64 / 100.0).round())
            .collect()
    }

    #[test]
    fn a_road_driven_out_and_back_is_passed_twice() {
        // One straight segment each way, so the two passes are neighbours in the line.
        let l = line(&[(0.0, 0.0), (1000.0, 0.0), (0.0, 0.0)]);
        let stops = [(0.0, 5.0), (500.0, -4.0), (1000.0, 5.0), (400.0, 5.0)];
        assert_eq!(metres(&l, &stops, &[None; 4]), [0.0, 500.0, 1000.0, 1600.0]);
    }

    #[test]
    fn a_stop_that_does_not_fit_the_travel_order_is_reported() {
        let l = line(&[(0.0, 0.0), (1000.0, 0.0)]);
        let xy = [(800.0, 3.0), (200.0, 3.0)].map(|(x, y)| Plane::at(LAT).project(at(x, y)));
        let placed = place(&l, &xy, &[None; 2], |_, _| false, 0.0);
        assert!(placed.along[0] < placed.along[1]);
        assert!(
            (600.0..610.0).contains(&placed.worst_gap),
            "{}",
            placed.worst_gap
        );
    }

    #[test]
    fn simplifying_drops_only_points_within_tolerance() {
        let l = line(&[
            (0.0, 0.0),
            (50.0, 0.3),
            (100.0, 0.0),
            (150.0, 5.0),
            (200.0, 0.0),
        ]);
        assert_eq!(l.points.len(), 4);
        assert!(l.along.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn length_is_measured_before_simplifying() {
        let zigzag: Vec<(f64, f64)> = (0..=100)
            .map(|i| (f64::from(i), if i % 2 == 0 { 0.0 } else { 0.5 }))
            .collect();
        let l = line(&zigzag);
        assert_eq!(l.points.len(), 2);
        assert!(l.length() > 11_000, "{}", l.length());
    }

    #[test]
    fn repeated_points_do_not_make_a_line() {
        assert!(Line::new(&[at(0.0, 0.0); 3], Plane::at(LAT), 0.64).is_none());
    }

    #[test]
    fn equal_lines_are_shared_but_detours_and_reversals_are_not() {
        let base = [(0.0, 0.0), (500.0, 0.0), (1000.0, 0.0)];
        let shifted = [(0.0, 0.4), (700.0, 0.4), (1000.0, 0.4)];
        let detour = [
            (0.0, 0.0),
            (500.0, 0.0),
            (500.0, 80.0),
            (500.0, 0.0),
            (1000.0, 0.0),
        ];
        let reversed = [(1000.0, 0.0), (0.0, 0.0)];
        let lines = [line(&base), line(&shifted), line(&detour), line(&reversed)];
        assert_eq!(share(&lines, 0.64), [0, 0, 2, 3]);
    }

    #[test]
    fn a_loop_driven_twice_is_not_the_same_line() {
        let lap = [
            (0.0, 0.0),
            (100.0, 0.0),
            (100.0, 100.0),
            (0.0, 100.0),
            (0.0, 0.0),
        ];
        let twice: Vec<_> = lap.iter().chain(&lap[1..]).copied().collect();
        assert_eq!(share(&[line(&lap), line(&twice)], 0.64), [0, 1]);
    }

    #[test]
    fn stops_on_an_out_and_back_line_follow_travel_order() {
        let l = line(&[(0.0, 0.0), (1000.0, 0.0), (1000.0, 8.0), (0.0, 8.0)]);
        let stops = [(100.0, 4.0), (900.0, 4.0), (850.0, 4.0), (100.0, 4.0)];
        let placed = metres(&l, &stops, &[None; 4]);
        assert_eq!(placed, [100.0, 900.0, 1158.0, 1908.0]);
    }

    #[test]
    fn hints_choose_the_pass_when_order_alone_cannot() {
        let l = line(&[(0.0, 0.0), (1000.0, 0.0), (1000.0, 8.0), (0.0, 8.0)]);
        let stops = [(0.0, 0.0), (400.0, 4.0)];
        assert_eq!(metres(&l, &stops, &[None; 2]), [0.0, 400.0]);
        assert_eq!(
            metres(&l, &stops, &[Some(0.0), Some(1600.0)]),
            [0.0, 1608.0]
        );
    }

    #[test]
    fn the_direction_decides_between_passes_that_are_about_as_close() {
        // Out and back, with the way back 8 m (or 30 m) further north.
        for (width, expected) in [(8.0, 1608.0), (30.0, 400.0)] {
            let l = line(&[(0.0, 0.0), (1000.0, 0.0), (1000.0, width), (0.0, width)]);
            let stop = [Plane::at(LAT).project(at(400.0, 1.0))];
            let eastbound = |_, heading: Xy| heading[0] > 0.0;
            let placed = place(&l, &stop, &[None], eastbound, 10.0).along;
            assert_eq!((placed[0] as f64 / 100.0).round(), expected);
        }
    }

    #[test]
    fn positions_strictly_increase_and_stay_on_the_line() {
        let l = line(&[(0.0, 0.0), (100.0, 0.0)]);
        let xy: Vec<Xy> = [(100.0, 0.0), (100.0, 0.0), (99.0, 0.0), (100.0, 0.0)]
            .iter()
            .map(|(x, y)| Plane::at(LAT).project(at(*x, *y)))
            .collect();
        let placed = place(&l, &xy, &[None; 4], |_, _| false, 0.0).along;
        assert!(placed.windows(2).all(|w| w[0] < w[1]), "{placed:?}");
        assert!(*placed.last().unwrap() <= l.length());
    }
}
