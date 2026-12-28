//! Finds the way of buses along the roads from stop to stop, for trips without a shape.
//!
//! Without a shape, only the stops tell where a bus goes. In between it takes the fastest way,
//! and it prefers roads that buses are known to use.
//!
//! Costs are metres on a main road.

use super::{Network, Piece, SHARP, STEP_M, Stop, Xy, cell};
use crate::course::{self, Course, Place};
use crate::shapes::LatLon;

/// A stop belongs to the roads that are at most this far away.
const REACH_M: f64 = 60.0;
/// If there are none, the feed's position is rough, and it belongs to those within this distance.
const FAR_M: f64 = 250.0;
/// Every metre between a stop and the road costs this much. Stops are at the edge of the road,
/// so the closest one is usually right.
const ACCESS: f64 = 20.0;
/// Having a stop on the side without doors costs this much. This has to be less than turning
/// back, because feeds often have one position for both directions.
const WRONG_SIDE_M: f64 = 300.0;
/// A right angle costs this much, a sharper turn up to twice that.
const CORNER_M: f64 = 30.0;
/// Turning back on the spot costs this much more. Buses only do that where they have to.
const U_TURN_M: f64 = 1000.0;
/// Making a forbidden turn costs this much: often the map does not say that buses are exempt.
const FORBIDDEN_M: f64 = 300.0;
/// How many times as much roads cost that are on a route of the line, and on any other route.
const OWN_ROUTE: f64 = 0.6;
const ANY_ROUTE: f64 = 0.85;
/// The slowest that a road on a route can be, see `Way::pace`: it is good enough for buses.
const ROUTE_PACE: f64 = 1.3;
/// How many times longer the way between two stops may be than the straight line, not counting
/// `DETOUR_M`. Without a limit, a road that is missing in the map leads to a detour through
/// other towns.
const DETOUR: f64 = 3.0;
const DETOUR_M: f64 = 3000.0;
/// The search goes on until the way costs this many times as much: small roads cost more than
/// their length.
const SLOWEST: f64 = 2.0;

/// How long a plausible way between two stops can be.
fn longest(from: LatLon, to: LatLon) -> f64 {
    DETOUR * from.metres_to(to) + DETOUR_M
}

/// The roads for the buses of a line.
struct OfLine<'a> {
    network: &'a Network,
    /// The ways on the routes of the line, if the map has any.
    own: Option<Vec<bool>>,
}

impl Network {
    /// The fastest way that passes all stops in this order, or `None` if there is none that is
    /// plausible. `name` is the name of the line.
    pub fn connect(&self, stops: &[usize], name: &str) -> Option<Course> {
        let line = OfLine {
            network: self,
            own: self.own_ways(&[name]),
        };
        let places: Vec<(LatLon, Vec<Place>)> = stops
            .iter()
            .map(|stop| (self.stops[*stop].point, line.places(&self.stops[*stop])))
            .collect();
        let stops: Vec<course::Stop> = places
            .iter()
            .map(|(point, places)| (*point, places.as_slice()))
            .collect();
        let course = course::find(&line, &stops)?;
        let mut hops = course.along.windows(2).zip(stops.windows(2));
        hops.all(|(along, ends)| along[1] - along[0] <= longest(ends[0].0, ends[1].0))
            .then_some(course)
    }

    /// Whether a stop has no road near it.
    pub fn is_far(&self, stop: usize) -> bool {
        self.within(self.stops[stop].platform, FAR_M).is_empty()
    }

    /// The pieces that are at most `reach` metres away, with their distance and the fraction of
    /// the piece that is closest.
    fn within(&self, p: Xy, reach: f64) -> Vec<(usize, f64, f64)> {
        let size = self.reach + STEP_M;
        let [low, high] = [-reach - STEP_M, reach + STEP_M].map(|d| cell(p.map(|v| v + d), size));
        let mut found: Vec<_> = (low.0..=high.0)
            .flat_map(|x| (low.1..=high.1).map(move |y| (x, y)))
            .filter_map(|cell| self.grid.get(&cell))
            .flatten()
            .map(|piece| {
                let (gap, at) = self.nearest(p, *piece);
                (*piece, gap, at)
            })
            .filter(|(_, gap, _)| *gap <= reach)
            .collect();
        found.sort_unstable_by_key(|(piece, ..)| *piece);
        found
    }
}

impl OfLine<'_> {
    /// How many times as much a metre costs as on a main road.
    fn pace(&self, piece: usize) -> f64 {
        let way = self.network.pieces[piece].way;
        let traits = &self.network.ways[way];
        if self.own.as_ref().is_some_and(|own| own[way]) {
            OWN_ROUTE
        } else if traits.on_route || traits.buses_only {
            ANY_ROUTE * traits.pace.min(ROUTE_PACE)
        } else {
            traits.pace
        }
    }

    /// Where buses can stop, and what that costs.
    fn places(&self, stop: &Stop) -> Vec<Place> {
        let place = |piece: usize, at: f64, gap: f64| {
            let wrong_side = self.network.on_the_left(stop.platform, piece);
            let side = if wrong_side { WRONG_SIDE_M } else { 0.0 };
            Place {
                piece,
                at,
                cost: ACCESS * gap + side,
            }
        };
        let near = |p: &Xy, reach| self.network.within(*p, reach);
        let on_road = stop.on_road.iter().flat_map(|p| near(p, 1.0));
        let exact: Vec<Place> = on_road
            .map(|(piece, _, at)| place(piece, at, 0.0))
            .collect();
        if !exact.is_empty() {
            return exact;
        }
        // Side roads have to be clearly closer to be the ones with the stop.
        let of_road = |(piece, gap, at)| place(piece, at, gap * self.pace(piece).max(1.0));
        [REACH_M, FAR_M]
            .map(|reach| near(&stop.platform, reach))
            .into_iter()
            .find(|found| !found.is_empty())
            .map(|found| found.into_iter().map(of_road).collect())
            .unwrap_or_default()
    }
}

impl course::Network for OfLine<'_> {
    /// More than reaching the stop on the other side of the road. Turning back before a stop is
    /// never better than turning back after it.
    const SPARE: f64 = 1200.0;

    fn ends(&self, piece: usize) -> [LatLon; 2] {
        let Piece { from, to, .. } = self.network.pieces[piece];
        [from, to].map(|vertex| self.network.vertices[vertex].0)
    }

    fn cost(&self, piece: usize) -> f64 {
        self.network.pieces[piece].length * self.pace(piece)
    }

    fn after(&self, piece: usize) -> impl Iterator<Item = (usize, f64)> {
        let Network {
            pieces,
            next,
            forbidden,
            ..
        } = self.network;
        let Piece {
            to,
            heading: [ax, ay],
            restricted,
            ..
        } = pieces[piece];
        next[to].iter().map(move |next| {
            let [bx, by] = pieces[*next].heading;
            let cosine = ax * bx + ay * by;
            let mut cost = (1.0 - cosine) * CORNER_M;
            if cosine < SHARP {
                cost += U_TURN_M;
            }
            if restricted && forbidden.contains(&(piece, *next)) {
                cost += FORBIDDEN_M;
            }
            (*next, cost)
        })
    }

    fn leave(&self, place: Place) -> impl Iterator<Item = Place> {
        std::iter::once(Place { cost: 0.0, ..place })
    }

    fn ahead(&self, piece: usize, stop: LatLon) -> f64 {
        (self.ends(piece)[0].metres_to(stop) - FAR_M).max(0.0) * OWN_ROUTE.min(ANY_ROUTE)
    }

    fn limit(&self, from: LatLon, to: LatLon) -> f64 {
        SLOWEST * longest(from, to)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{network_with, node, whole_metres};
    use super::super::{Kind, Map, Object, Restriction, Route, read_road};

    type Drawn<'a> = (&'a [(&'a str, &'a str)], &'a [(f64, f64)]);

    const MAIN: &[(&str, &str)] = &[("highway", "secondary")];
    const STREET: &[(&str, &str)] = &[("highway", "residential")];

    /// The points of a way, and how far along it the stops are, in whole metres.
    type Driven = (Vec<(i32, i32)>, Vec<i32>);

    /// The way of line 7 past some stops.
    fn connect_on(ways: &[Drawn], add: impl Fn(&mut Map), stops: &[(f64, f64)]) -> Option<Driven> {
        const IDS: [&str; 4] = ["1", "2", "3", "4"];
        let named: Vec<_> = IDS.into_iter().zip(stops.iter().copied()).collect();
        let roads = network_with(Kind::Road, ways, add, &named);
        let course = roads.connect(&Vec::from_iter(0..stops.len()), "7")?;
        let along = course.along.iter().map(|m| m.round() as i32).collect();
        Some((whole_metres(&course.points), along))
    }

    fn connect(ways: &[Drawn], stops: &[(f64, f64)]) -> Vec<(i32, i32)> {
        connect_on(ways, |_| {}, stops).expect("a way").0
    }

    #[test]
    fn a_bus_follows_the_road_between_its_stops() {
        let road = [(0.0, 0.0), (500.0, 0.0), (500.0, 400.0), (900.0, 400.0)];
        let stops = [(100.0, -4.0), (504.0, 200.0), (800.0, 396.0)];
        let (path, along) = connect_on(&[(MAIN, &road)], |_| {}, &stops).unwrap();
        assert_eq!(path, [(100, 0), (500, 0), (500, 400), (800, 400)]);
        assert_eq!(along, [0, 600, 1100]);
    }

    #[test]
    fn a_main_road_is_better_than_a_slightly_shorter_street() {
        let main = [(0.0, 0.0), (0.0, 100.0), (1000.0, 100.0), (1000.0, 0.0)];
        let street = [(0.0, 0.0), (1000.0, 0.0)];
        let ends: [Drawn; 2] = [
            (MAIN, &[(-300.0, 0.0), (0.0, 0.0)]),
            (MAIN, &[(1000.0, 0.0), (1300.0, 0.0)]),
        ];
        let stops = [(-200.0, -4.0), (1200.0, -4.0)];
        let path = connect(
            &[ends[0], ends[1], (MAIN, &main), (STREET, &street)],
            &stops,
        );
        assert!(path.contains(&(0, 100)), "{path:?}");
        // But a stop there leads the bus into it.
        let stops = [stops[0], (500.0, -4.0), stops[1]];
        let path = connect(
            &[ends[0], ends[1], (MAIN, &main), (STREET, &street)],
            &stops,
        );
        assert_eq!(path, [(-200, 0), (1200, 0)]);
    }

    #[test]
    fn a_line_prefers_the_roads_on_its_route() {
        let north = [(0.0, 0.0), (0.0, 150.0), (900.0, 150.0), (900.0, 0.0)];
        let south = [(0.0, 0.0), (900.0, 0.0)];
        let ways: [Drawn; 4] = [
            (MAIN, &[(-300.0, 0.0), (0.0, 0.0)]),
            (MAIN, &north),
            (MAIN, &south),
            (MAIN, &[(900.0, 0.0), (1200.0, 0.0)]),
        ];
        let stops = [(-200.0, -4.0), (1100.0, -4.0)];
        let on_route = |line: &'static str| {
            let route = move |map: &mut Map| {
                map.routes.push(Route {
                    kind: Kind::Road,
                    line: line.into(),
                    members: vec![(Object::Way(2), String::new())],
                });
            };
            let (path, _) = connect_on(&ways, route, &stops).unwrap();
            path.contains(&(0, 150))
        };
        assert!(on_route("7"));
        assert!(!on_route("8"));
    }

    #[test]
    fn a_bus_turns_back_only_where_it_has_to() {
        // A village at the end of a road, with a loop after the stop or without one.
        let road: Drawn = (MAIN, &[(0.0, 0.0), (300.0, 0.0), (600.0, 0.0)]);
        let village: Drawn = (MAIN, &[(300.0, 0.0), (300.0, 500.0)]);
        let lane = [
            (300.0, 500.0),
            (300.0, 600.0),
            (400.0, 600.0),
            (400.0, 500.0),
            (300.0, 500.0),
        ];
        let stops = [(100.0, -4.0), (304.0, 450.0), (500.0, -4.0)];
        let path = connect(&[road, village], &stops);
        let [(100, 0), (300, 0), (300, end), (300, 0), (500, 0)] = path[..] else {
            panic!("{path:?}");
        };
        assert!((450..=460).contains(&end), "{path:?}");
        let path = connect(&[road, village, (STREET, &lane)], &stops);
        assert!(path.contains(&(400, 600)), "{path:?}");
    }

    #[test]
    fn stops_are_on_the_right_if_that_is_not_far() {
        // Around a block, the only stop is on the south side of the street in the north.
        let block = [
            (0.0, 0.0),
            (200.0, 0.0),
            (200.0, 100.0),
            (0.0, 100.0),
            (0.0, 0.0),
        ];
        let before = [(-300.0, 0.0), (0.0, 0.0)];
        let ways: [Drawn; 2] = [(MAIN, &before), (MAIN, &block)];
        let path = connect(&ways, &[(-200.0, -4.0), (100.0, 96.0)]);
        // The short way, with the stop on the right when going east.
        assert_eq!(path, [(-200, 0), (0, 0), (0, 100), (100, 100)]);
        let path = connect(&ways, &[(-200.0, -4.0), (100.0, 104.0)]);
        // Going west has it on the right, and is not much longer.
        assert_eq!(path, [(-200, 0), (200, 0), (200, 100), (100, 100)]);
    }

    #[test]
    fn closed_roads_are_the_last_resort() {
        let closed: &[(&str, &str)] = &[("highway", "construction"), ("construction", "primary")];
        let short = [(0.0, 0.0), (400.0, 0.0)];
        let around = [(0.0, 0.0), (0.0, 200.0), (400.0, 200.0), (400.0, 0.0)];
        let ends: [Drawn; 2] = [
            (MAIN, &[(-300.0, 0.0), (0.0, 0.0)]),
            (MAIN, &[(400.0, 0.0), (700.0, 0.0)]),
        ];
        let stops = [(-200.0, -4.0), (600.0, -4.0)];
        let path = connect(
            &[ends[0], ends[1], (closed, &short), (MAIN, &around)],
            &stops,
        );
        assert!(path.contains(&(0, 200)), "{path:?}");
        let path = connect(&[ends[0], ends[1], (closed, &short)], &stops);
        assert_eq!(path, [(-200, 0), (600, 0)]);
    }

    #[test]
    fn forbidden_turns_are_avoided() {
        // The way around the block is allowed.
        let ways: [Drawn; 4] = [
            (MAIN, &[(0.0, 0.0), (300.0, 0.0)]),
            (MAIN, &[(300.0, 0.0), (300.0, 100.0)]),
            (MAIN, &[(300.0, 100.0), (300.0, 500.0)]),
            (
                MAIN,
                &[(300.0, 0.0), (400.0, 0.0), (400.0, 100.0), (300.0, 100.0)],
            ),
        ];
        let stops = [(100.0, -4.0), (304.0, 400.0)];
        let no_left = |map: &mut Map| {
            map.restrictions.push(Restriction {
                from: 1,
                via: node((300.0, 0.0)),
                to: 2,
                only: false,
                u_turn: false,
            });
        };
        assert_eq!(connect(&ways, &stops), [(100, 0), (300, 0), (300, 400)]);
        let (path, _) = connect_on(&ways, no_left, &stops).unwrap();
        assert!(path.contains(&(400, 100)), "{path:?}");
    }

    #[test]
    fn there_is_no_way_without_a_road_or_with_a_very_long_detour() {
        let road: Drawn = (MAIN, &[(0.0, 0.0), (1000.0, 0.0)]);
        let way = |stop| connect_on(&[road], |_| {}, &[(100.0, -4.0), stop]);
        assert!(way((900.0, 240.0)).is_some());
        assert!(way((900.0, 260.0)).is_none());
        // Two villages on both sides of a river, and the next bridge is far away.
        let is_near = |bridge: f64, tags| {
            let around = [(0.0, 0.0), (bridge, 0.0), (bridge, 300.0), (0.0, 300.0)];
            connect_on(&[(tags, &around)], |_| {}, &[(10.0, -4.0), (10.0, 304.0)]).is_some()
        };
        for tags in [MAIN, STREET] {
            assert!(is_near(1700.0, tags));
            assert!(!is_near(2000.0, tags));
        }
    }

    #[test]
    fn small_roads_are_slower() {
        let pace = |tags: &[(&str, &str)]| {
            let road = read_road(&tags.iter().copied().collect()).unwrap();
            road.pace
        };
        let of = |highway| pace(&[("highway", highway)]);
        let order = [
            "primary",
            "tertiary",
            "unclassified",
            "residential",
            "service",
        ];
        assert!(order.map(of).is_sorted_by(|a, b| a < b));
        assert_eq!(pace(&[("highway", "primary"), ("access", "no")]), 3.0);
        let busway = [("highway", "service"), ("access", "no"), ("bus", "yes")];
        assert_eq!(pace(&busway), of("service"));
        let rebuilt = [("highway", "construction"), ("construction", "primary")];
        assert_eq!(pace(&rebuilt), 3.0);
    }
}
