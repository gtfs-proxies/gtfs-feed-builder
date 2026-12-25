//! Finds the way of trains along the railway tracks of an OpenStreetMap extract.
//!
//! Railway feeds often have no shapes at all, or ones that only connect the stations with
//! straight lines. So unlike `osm`, which moves a good shape by a few metres, this looks for
//! the shortest way along the tracks from stop to stop. A shape of the feed is only a guide:
//! tracks away from it have to be clearly shorter to be used.
//!
//! Trains cannot turn sharply, and they only turn back at a stop. That is what makes the
//! shortest way the right one, even in large stations.
//!
//! Costs are metres.

use std::collections::{BinaryHeap, HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result};
use osmpbf::{Element, ElementReader};
use rayon::prelude::*;

use crate::osm::{Cell, Open, around, cell};
use crate::shapes::{LatLon, Plane, Xy, distance, nearest};

/// A stop belongs to tracks that are at most this far away. Feeds often have one position for
/// a whole station.
const REACH_M: f64 = 250.0;
/// Every metre between a stop and the track costs this much, so that the track at the
/// platform is chosen if the feed knows the platform. This has to be more than going there and
/// back, even on a siding away from the feed's shape: a train that turns back at a stop would
/// otherwise do so before it reaches it.
const ACCESS: f64 = 3.0 * OFF_GUIDE;
/// Turning back at a stop costs this much.
const TURN_BACK_M: f64 = 3000.0;
/// The cosine of the sharpest angle between two pieces of track that a train can follow
/// (40 degrees). Switches are much flatter, but curves can be drawn roughly.
const SHARPEST: f64 = 0.77;
/// A right angle would cost this much. It keeps trains from changing tracks for no reason.
const BEND_M: f64 = 100.0;
/// How many times longer the way between two stops may be than the straight line, not counting
/// `DETOUR_M`. Mountain railways need almost four times the distance for a few kilometres.
/// Without a limit, a track that is missing in the map leads to a detour through other towns.
const DETOUR: f64 = 3.0;
const DETOUR_M: f64 = 5000.0;
/// Other ways to a stop are kept if they cost at most this much more than the best one: they
/// can be better for the rest of the trip. This has to be more than turning back.
const SPARE_M: f64 = 4000.0;
/// Tracks away from the feed's own shape cost this many times as much.
const OFF_GUIDE: f64 = 2.0;
/// Tracks are near the feed's shape if they are in a cell of this size that it crosses, or in
/// one next to it.
const GUIDE_CELL_M: f64 = 100.0;
/// How many times as much tracks cost that are not for passenger trains, and those next to the
/// main ones.
const YARD: f64 = 3.0;
const SIDING: f64 = 1.3;
const CROSSOVER: f64 = 1.1;
/// Driving against the usual direction, if the map knows it.
const WRONG_WAY: f64 = 1.1;
/// Otherwise trains keep to the right, as in Poland and its neighbours: a track with a
/// parallel one at about this distance on its right side costs a little more.
const LEFT_TRACK: f64 = 1.05;
const TRACK_SPACING_M: f64 = 4.5;
const SPACING_SLACK_M: f64 = 2.0;
/// The cosine from which on two tracks count as parallel (6 degrees).
const PARALLEL: f64 = 0.995;
/// The size of the grid's cells. A piece of track is entered in every cell that has one of the
/// points along it, which are at most `REACH_M / 4` apart. So all pieces within reach of a
/// place are in the cell of that place or in one next to it.
const CELL_M: f64 = 1.25 * REACH_M;

/// Whether vehicles of a GTFS `route_type` are trains.
pub fn is_train(route_type: &str) -> bool {
    matches!(route_type.parse(), Ok(2 | 100..=117))
}

/// A way of the map, with what a metre costs along its nodes and against them.
struct Way {
    id: i64,
    nodes: Vec<i64>,
    costs: [f64; 2],
    /// Whether the map says in which direction trains usually run.
    directed: bool,
}

fn read_way(id: i64, nodes: Vec<i64>, tags: &HashMap<&str, &str>) -> Option<Way> {
    let tag = |key: &str| tags.get(key).copied().unwrap_or_default();
    if !matches!(tag("railway"), "rail" | "light_rail" | "narrow_gauge") {
        return None;
    }
    let mut cost = match tag("service") {
        "yard" | "spur" => YARD,
        "siding" => SIDING,
        "crossover" => CROSSOVER,
        _ => 1.0,
    };
    if matches!(tag("usage"), "industrial" | "military" | "test") {
        cost *= YARD;
    }
    let (along, against) = match tag("railway:preferred_direction") {
        "forward" => (1.0, WRONG_WAY),
        "backward" => (WRONG_WAY, 1.0),
        _ => (1.0, 1.0),
    };
    Some(Way {
        id,
        nodes,
        costs: [cost * along, cost * against],
        directed: along != against,
    })
}

/// A straight piece of track in one direction. The same piece in the other direction has the
/// next number if this one is even, and the previous one if it is odd.
struct Piece {
    from: usize,
    to: usize,
    length: f64,
    /// What it costs to drive along all of it.
    cost: f64,
    /// Unit vector in the direction of travel.
    heading: Xy,
}

/// The same piece of track in the other direction.
fn reverse(piece: usize) -> usize {
    piece ^ 1
}

/// A place on a track next to a stop.
#[derive(Clone, Copy)]
struct Place {
    piece: usize,
    /// The fraction of the piece before it.
    at: f64,
    /// Metres to the stop.
    gap: f64,
}

/// The cells that a shape crosses, and those next to them.
pub struct Guide(HashSet<Cell>);

impl Guide {
    /// Returns `None` if the shape only connects the stops: then it does not tell which way
    /// the train takes between them, and would only favour tracks near the straight line.
    pub fn new(shape: &[LatLon], stops: &[LatLon], plane: Plane) -> Option<Self> {
        let is_at_stop = |p: &LatLon| stops.iter().any(|stop| p.metres_to(*stop) <= REACH_M);
        if shape.iter().all(is_at_stop) {
            return None;
        }
        let mut cells = HashSet::new();
        for ends in shape.windows(2) {
            let [a, b] = [0, 1].map(|end| plane.project(ends[end]));
            let count = (distance(a, b) / (GUIDE_CELL_M / 2.0)).ceil().max(1.0) as usize;
            cells.extend((0..=count).map(|i| {
                let t = i as f64 / count as f64;
                cell(
                    [a[0] + t * (b[0] - a[0]), a[1] + t * (b[1] - a[1])],
                    GUIDE_CELL_M,
                )
            }));
        }
        Some(Self(cells.into_iter().flat_map(around).collect()))
    }

    fn is_near(&self, p: Xy) -> bool {
        self.0.contains(&cell(p, GUIDE_CELL_M))
    }
}

/// All railway tracks of an extract, and the places on them where trains stop.
pub struct Network {
    points: Vec<(LatLon, Xy)>,
    pieces: Vec<Piece>,
    /// For each point, the pieces that start there.
    next: Vec<Vec<usize>>,
    grid: HashMap<Cell, Vec<usize>>,
    /// The position of each stop and the places on tracks near it, by the caller's number.
    stops: HashMap<usize, (LatLon, Vec<Place>)>,
}

impl Network {
    fn new(
        ways: &[Way],
        nodes: &HashMap<i64, LatLon>,
        plane: Plane,
        stops: &[(usize, LatLon)],
    ) -> Self {
        let mut network = Self {
            points: Vec::new(),
            pieces: Vec::new(),
            next: Vec::new(),
            grid: HashMap::new(),
            stops: HashMap::new(),
        };
        let mut known: HashMap<i64, usize> = HashMap::new();
        let mut directed = Vec::new();
        for way in ways {
            for pair in way.nodes.windows(2) {
                // An extract can end in the middle of a way.
                let [Some(a), Some(b)] = [0, 1].map(|end| nodes.get(&pair[end])) else {
                    continue;
                };
                let [from, to] = [(pair[0], *a), (pair[1], *b)].map(|(id, point)| {
                    *known.entry(id).or_insert_with(|| {
                        network.points.push((point, plane.project(point)));
                        network.next.push(Vec::new());
                        network.points.len() - 1
                    })
                });
                if distance(network.points[from].1, network.points[to].1) > 0.0 {
                    network.add_piece(from, to, way.costs);
                    directed.extend([way.directed; 2]);
                }
            }
        }
        let left: Vec<bool> = (0..network.pieces.len())
            .into_par_iter()
            .map(|piece| !directed[piece] && network.is_left_track(piece))
            .collect();
        for (piece, left) in network.pieces.iter_mut().zip(left) {
            if left {
                piece.cost *= LEFT_TRACK;
            }
        }
        network.stops = stops
            .par_iter()
            .map(|(stop, point)| {
                let places = network.near(plane.project(*point), REACH_M);
                (*stop, (*point, places))
            })
            .collect();
        network
    }

    fn add_piece(&mut self, from: usize, to: usize, costs: [f64; 2]) {
        let [(start, a), (end, b)] = [self.points[from], self.points[to]];
        let (flat, length) = (distance(a, b), start.metres_to(end));
        let heading = [(b[0] - a[0]) / flat, (b[1] - a[1]) / flat];
        let first = self.pieces.len();
        for (from, to, cost, heading) in [
            (from, to, costs[0], heading),
            (to, from, costs[1], heading.map(|x| -x)),
        ] {
            self.next[from].push(self.pieces.len());
            self.pieces.push(Piece {
                from,
                to,
                length,
                cost: length * cost,
                heading,
            });
        }
        let count = (flat / (REACH_M / 4.0)).ceil().max(1.0) as usize;
        for i in 0..=count {
            let entries = self
                .grid
                .entry(cell(self.point(first, i as f64 / count as f64), CELL_M))
                .or_default();
            // Both directions are entered together, so the last entry is the second one.
            if entries.last() != Some(&reverse(first)) {
                entries.extend([first, reverse(first)]);
            }
        }
    }

    fn point(&self, piece: usize, fraction: f64) -> Xy {
        let piece = &self.pieces[piece];
        let (a, b) = (self.points[piece.from].1, self.points[piece.to].1);
        [
            a[0] + fraction * (b[0] - a[0]),
            a[1] + fraction * (b[1] - a[1]),
        ]
    }

    /// The nearest place on every piece that is at most `reach` metres away.
    fn near(&self, p: Xy, reach: f64) -> Vec<Place> {
        let mut pieces: Vec<usize> = around(cell(p, CELL_M))
            .filter_map(|cell| self.grid.get(&cell))
            .flatten()
            .copied()
            .collect();
        pieces.sort_unstable();
        pieces.dedup();
        let place = |piece: usize| {
            let Piece { from, to, .. } = self.pieces[piece];
            let (gap, at) = nearest(p, self.points[from].1, self.points[to].1, 0.0);
            Place { piece, at, gap }
        };
        let places = pieces.into_iter().map(place);
        places.filter(|place| place.gap <= reach).collect()
    }

    /// Whether another track runs next to this one on its right side.
    fn is_left_track(&self, piece: usize) -> bool {
        let [x, y] = self.pieces[piece].heading;
        let middle = self.point(piece, 0.5);
        let right = [
            middle[0] + y * TRACK_SPACING_M,
            middle[1] - x * TRACK_SPACING_M,
        ];
        self.near(right, SPACING_SLACK_M).iter().any(|other| {
            let [ox, oy] = self.pieces[other.piece].heading;
            other.piece / 2 != piece / 2 && (x * ox + y * oy).abs() > PARALLEL
        })
    }

    /// Whether a stop has no track near it.
    pub fn is_far(&self, stop: usize) -> bool {
        self.stops[&stop].1.is_empty()
    }

    /// The shortest way that passes all stops in this order, or `None` if there is none that
    /// is plausible.
    pub fn follow(&self, stops: &[usize], guide: Option<&Guide>) -> Option<Course> {
        let mut layers: Vec<Layer> = Vec::with_capacity(stops.len());
        for stop in stops {
            let layer = match layers.last() {
                Some(before) => {
                    let from = self.stops[&stops[layers.len() - 1]].0;
                    self.reach(&before.states, from, *stop, guide)
                }
                None => {
                    let places = self.stops[stop].1.iter();
                    let states = places.map(|place| State {
                        place: *place,
                        cost: ACCESS * place.gap,
                        direct: None,
                    });
                    Layer {
                        states: states.collect(),
                        before: HashMap::new(),
                    }
                }
            };
            if layer.states.is_empty() {
                return None;
            }
            layers.push(layer);
        }
        self.trace(&layers, guide)
    }

    /// The cheapest ways to the places near a stop, from the states at the stop before it.
    fn reach(&self, origins: &[State], from: LatLon, stop: usize, guide: Option<&Guide>) -> Layer {
        let (goal, places) = &self.stops[&stop];
        let goals: HashMap<usize, Place> = places.iter().map(|p| (p.piece, *p)).collect();
        let cost_of = |piece: usize| self.cost(piece, guide);
        // The way that is still ahead is never longer than what this expects.
        let ahead = |piece: usize| {
            let start = self.points[self.pieces[piece].from].0;
            (start.metres_to(*goal) - REACH_M).max(0.0)
        };
        let mut search = Search {
            costs: HashMap::new(),
            before: HashMap::new(),
            open: BinaryHeap::new(),
        };
        let enter = |search: &mut Search, before: Before, last: usize, cost: f64| {
            for next in &self.next[self.pieces[last].to] {
                let ([ax, ay], [bx, by]) = (self.pieces[last].heading, self.pieces[*next].heading);
                let cosine = ax * bx + ay * by;
                if cosine >= SHARPEST && *next != reverse(last) {
                    let cost = cost + BEND_M * (1.0 - cosine);
                    search.improve(*next, cost, before, cost + ahead(*next));
                }
            }
        };
        let mut reached: HashMap<usize, State> = HashMap::new();
        let mut arrive = |place: Place, cost: f64, direct: Option<usize>| {
            let cost = cost + ACCESS * place.gap;
            let known = reached.get(&place.piece);
            if known.is_none_or(|state| cost < state.cost) {
                let state = State {
                    place,
                    cost,
                    direct,
                };
                reached.insert(place.piece, state);
            }
            cost
        };
        let (mut cheapest, mut best) = (f64::INFINITY, f64::INFINITY);
        for (index, state) in origins.iter().enumerate() {
            cheapest = cheapest.min(state.cost);
            for turned in [false, true] {
                let (piece, at, cost) = if turned {
                    let Place { piece, at, .. } = state.place;
                    (reverse(piece), 1.0 - at, state.cost + TURN_BACK_M)
                } else {
                    (state.place.piece, state.place.at, state.cost)
                };
                if let Some(place) = goals.get(&piece).filter(|place| place.at >= at) {
                    let cost = cost + (place.at - at) * cost_of(piece);
                    best = best.min(arrive(*place, cost, Some(index)));
                }
                let cost = cost + (1.0 - at) * cost_of(piece);
                enter(&mut search, Before::Stop(index), piece, cost);
            }
        }
        let longest = DETOUR * from.metres_to(*goal) + DETOUR_M;
        let limit = cheapest + longest * guide.map_or(1.0, |_| OFF_GUIDE);
        while let Some(Open(expected, piece)) = search.open.pop() {
            if expected > limit.min(best + SPARE_M) {
                break;
            }
            let cost = search.costs[&piece];
            if expected > cost + ahead(piece) {
                continue;
            }
            if let Some(place) = goals.get(&piece) {
                best = best.min(arrive(*place, cost + place.at * cost_of(piece), None));
            }
            let cost = cost + cost_of(piece);
            enter(&mut search, Before::Piece(piece), piece, cost);
        }
        let mut states: Vec<State> = reached.into_values().collect();
        states.sort_unstable_by_key(|state| state.place.piece);
        Layer {
            states,
            before: search.before,
        }
    }

    fn cost(&self, piece: usize, guide: Option<&Guide>) -> f64 {
        let away = self.is_away(piece, guide);
        self.pieces[piece].cost * if away { OFF_GUIDE } else { 1.0 }
    }

    fn is_away(&self, piece: usize, guide: Option<&Guide>) -> bool {
        guide.is_some_and(|guide| !guide.is_near(self.point(piece, 0.5)))
    }

    /// Walk back from the cheapest state at the last stop and collect the points of the way.
    fn trace(&self, layers: &[Layer], guide: Option<&Guide>) -> Option<Course> {
        let last = layers.last()?.states.iter().enumerate();
        let mut state = last.min_by(|a, b| a.1.cost.total_cmp(&b.1.cost))?.0;
        // The points, and which of them are stops, in reverse order.
        let (mut points, mut stops) = (Vec::new(), Vec::new());
        let mut away = 0.0;
        for layer in layers.iter().rev() {
            let State { place, direct, .. } = layer.states[state];
            let Piece { from, to, .. } = self.pieces[place.piece];
            stops.push(points.len());
            points.push(self.points[from].0.towards(self.points[to].0, place.at));
            let mut origin = direct;
            let mut piece = place.piece;
            while origin.is_none() {
                // The first layer has no way that leads to it.
                let Some(before) = layer.before.get(&piece) else {
                    break;
                };
                points.push(self.points[self.pieces[piece].from].0);
                match before {
                    Before::Stop(stop) => origin = Some(*stop),
                    Before::Piece(before) => {
                        piece = *before;
                        if self.is_away(piece, guide) {
                            away += self.pieces[piece].length;
                        }
                    }
                }
            }
            state = origin.unwrap_or(0);
        }
        points.reverse();
        let mut metres = vec![0.0];
        for ends in points.windows(2) {
            metres.push(metres[metres.len() - 1] + ends[0].metres_to(ends[1]));
        }
        let end = points.len() - 1;
        let along = stops.iter().rev().map(|stop| metres[end - stop]).collect();
        Some(Course {
            points,
            along,
            away_m: away,
        })
    }
}

/// The way of a train.
pub struct Course {
    pub points: Vec<LatLon>,
    /// Metres from the start for every stop.
    pub along: Vec<f64>,
    /// Metres that are not near the guide.
    pub away_m: f64,
}

/// A place where the train can be at a stop.
struct State {
    place: Place,
    cost: f64,
    /// The state at the stop before, if that is on the same piece of track. Otherwise
    /// `Layer::before` has the way that leads to the piece.
    direct: Option<usize>,
}

/// What leads to a piece of track.
#[derive(Clone, Copy)]
enum Before {
    /// A state at the stop before.
    Stop(usize),
    Piece(usize),
}

struct Layer {
    states: Vec<State>,
    before: HashMap<usize, Before>,
}

struct Search {
    /// The cost of the cheapest known way to the start of each piece.
    costs: HashMap<usize, f64>,
    before: HashMap<usize, Before>,
    open: BinaryHeap<Open>,
}

impl Search {
    fn improve(&mut self, piece: usize, cost: f64, before: Before, expected: f64) {
        if self.costs.get(&piece).is_none_or(|known| cost < *known) {
            self.costs.insert(piece, cost);
            self.before.insert(piece, before);
            self.open.push(Open(expected, piece));
        }
    }
}

/// Read the railway tracks of a `.osm.pbf` file and find the ones near the stops, which are
/// given by a number of the caller and their position.
pub fn load(path: &Path, plane: Plane, stops: &[(usize, LatLon)]) -> Result<Network> {
    let context = || format!("cannot read {}", path.display());
    let read = || ElementReader::from_path(path).with_context(context);
    let mut ways: Vec<Way> = read()?
        .par_map_reduce(
            |element| match element {
                Element::Way(way) => {
                    let tags = way.tags().collect();
                    Vec::from_iter(read_way(way.id(), way.refs().collect(), &tags))
                }
                _ => Vec::new(),
            },
            Vec::new,
            |mut all, more| {
                all.extend(more);
                all
            },
        )
        .with_context(context)?;
    // Blocks are read in any order.
    ways.sort_unstable_by_key(|way| way.id);
    let wanted: HashSet<i64> = ways.iter().flat_map(|way| &way.nodes).copied().collect();
    let node = |id: i64, lat: f64, lon: f64| {
        Vec::from_iter(wanted.contains(&id).then_some((id, LatLon(lat, lon))))
    };
    let nodes: Vec<(i64, LatLon)> = read()?
        .par_map_reduce(
            |element| match element {
                Element::Node(n) => node(n.id(), n.lat(), n.lon()),
                Element::DenseNode(n) => node(n.id(), n.lat(), n.lon()),
                _ => Vec::new(),
            },
            Vec::new,
            |mut all, more| {
                all.extend(more);
                all
            },
        )
        .with_context(context)?;
    let nodes = nodes.into_iter().collect();
    Ok(Network::new(&ways, &nodes, plane, stops))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tags and points of a way.
    type Drawn<'a> = (&'a [(&'a str, &'a str)], &'a [(f64, f64)]);

    const LAT: f64 = 51.0;
    const RAIL: &[(&str, &str)] = &[("railway", "rail")];
    const YARD: &[(&str, &str)] = &[("railway", "rail"), ("service", "yard")];

    /// The points of a way, and how far along it the stops are, in whole metres.
    type Walked = (Vec<(i32, i32)>, Vec<i32>);

    /// A point given in metres east and north of a fixed origin.
    fn at((x, y): (f64, f64)) -> LatLon {
        let origin = Plane::at(LAT).project(LatLon(LAT, 17.0));
        let step = Plane::at(LAT).project(LatLon(LAT + 1.0, 18.0));
        LatLon(
            LAT + y / (step[1] - origin[1]),
            17.0 + x / (step[0] - origin[0]),
        )
    }

    /// Ways are connected where they have a point in common. Stops are numbered from 0.
    fn network(ways: &[Drawn], stops: &[(f64, f64)]) -> Network {
        let node = |(x, y): (f64, f64)| (x * 10.0) as i64 * 1_000_000 + (y * 10.0) as i64;
        let mut nodes = HashMap::new();
        let ways: Vec<Way> = (0..)
            .zip(ways)
            .filter_map(|(id, (tags, points))| {
                nodes.extend(points.iter().map(|p| (node(*p), at(*p))));
                let points = points.iter().map(|p| node(*p)).collect();
                read_way(id, points, &tags.iter().copied().collect())
            })
            .collect();
        let stops: Vec<(usize, LatLon)> = (0..).zip(stops.iter().map(|p| at(*p))).collect();
        Network::new(&ways, &nodes, Plane::at(LAT), &stops)
    }

    fn follow(network: &Network, stops: &[usize], guide: Option<&Guide>) -> Option<Walked> {
        let origin = Plane::at(LAT).project(LatLon(LAT, 17.0));
        let course = network.follow(stops, guide)?;
        let whole = |p: &LatLon| {
            let [x, y] = Plane::at(LAT).project(*p);
            let metres = [x - origin[0], y - origin[1]].map(|m| m.round() as i32);
            (metres[0], metres[1])
        };
        let mut points: Vec<(i32, i32)> = course.points.iter().map(whole).collect();
        points.dedup();
        let along = course.along.iter().map(|m| m.round() as i32).collect();
        Some((points, along))
    }

    #[test]
    fn a_train_follows_the_track_between_its_stops() {
        let track = [
            (-500.0, 0.0),
            (1000.0, 0.0),
            (1800.0, 600.0),
            (3000.0, 600.0),
        ];
        let network = network(
            &[(RAIL, &track)],
            &[(0.0, 10.0), (1000.0, -20.0), (2800.0, 610.0)],
        );
        let (points, along) = follow(&network, &[0, 1, 2], None).unwrap();
        assert_eq!(points, [(0, 0), (1000, 0), (1800, 600), (2800, 600)]);
        assert_eq!(along, [0, 1000, 3000]);
        let (points, along) = follow(&network, &[2, 0], None).unwrap();
        assert_eq!(points, [(2800, 600), (1800, 600), (1000, 0), (0, 0)]);
        assert_eq!(along, [0, 3000]);
    }

    #[test]
    fn a_train_does_not_take_a_short_cut_through_a_yard() {
        let main = [
            (-500.0, 0.0),
            (0.0, 0.0),
            (300.0, 100.0),
            (700.0, 100.0),
            (1000.0, 0.0),
        ];
        let yard = [(0.0, 0.0), (1000.0, 0.0)];
        let after = [(1000.0, 0.0), (1500.0, 0.0)];
        let ways = [(RAIL, &main[..]), (YARD, &yard), (RAIL, &after)];
        let network = network(&ways, &[(-400.0, 0.0), (1400.0, 0.0)]);
        let (points, _) = follow(&network, &[0, 1], None).unwrap();
        assert!(points.contains(&(300, 100)), "{points:?}");
    }

    #[test]
    fn a_train_turns_back_only_at_a_stop_and_not_before_it() {
        // Two lines from the west join at 0 and go on to a station in the east.
        let north = [(-1000.0, 200.0), (0.0, 0.0)];
        let south = [(-1000.0, -200.0), (0.0, 0.0)];
        let east = [(0.0, 0.0), (1500.0, 0.0)];
        let ways = [(RAIL, &north[..]), (RAIL, &south), (RAIL, &east)];
        let stops = [(-1000.0, 200.0), (1000.0, 0.0), (-1000.0, -200.0)];
        let network = network(&ways, &stops);
        assert_eq!(follow(&network, &[0, 2], None), None);
        let (points, along) = follow(&network, &[0, 1, 2], None).unwrap();
        assert_eq!(
            points,
            [(-1000, 200), (0, 0), (1000, 0), (0, 0), (-1000, -200)]
        );
        assert_eq!(along, [0, 2020, 4040]);
    }

    #[test]
    fn a_shape_decides_between_two_lines_even_if_it_is_rough() {
        let before = [(-1000.0, 0.0), (0.0, 0.0)];
        let short = [(0.0, 0.0), (2000.0, 0.0)];
        let long = [(0.0, 0.0), (600.0, 450.0), (1400.0, 450.0), (2000.0, 0.0)];
        let after = [(2000.0, 0.0), (3000.0, 0.0)];
        let ways = [
            (RAIL, &before[..]),
            (RAIL, &short),
            (RAIL, &long),
            (RAIL, &after),
        ];
        let ends = [(-900.0, 0.0), (2900.0, 0.0)];
        let network = network(&ways, &ends);
        let is_long = |shape: Option<&[(f64, f64)]>| {
            let points = |points: &[(f64, f64)]| points.iter().map(|p| at(*p)).collect::<Vec<_>>();
            let stops = points(&ends);
            let guide = shape.and_then(|s| Guide::new(&points(s), &stops, Plane::at(LAT)));
            let (points, _) = follow(&network, &[0, 1], guide.as_ref()).unwrap();
            points.contains(&(600, 450))
        };
        assert!(!is_long(None));
        assert!(is_long(Some(&[
            (-900.0, 40.0),
            (50.0, 60.0),
            (1000.0, 520.0),
            (1950.0, -30.0),
            (2900.0, -40.0),
        ])));
        // A straight line between the stops says nothing about the way.
        assert!(!is_long(Some(&ends)));
        let straight = ends.map(at);
        assert!(Guide::new(&straight, &straight, Plane::at(LAT)).is_none());
    }

    #[test]
    fn trains_keep_to_the_right_unless_the_map_says_otherwise() {
        let south = [(-1000.0, 0.0), (1000.0, 0.0)];
        let north = [(-1000.0, 5.0), (1000.0, 5.0)];
        let stops = [(-900.0, 2.5), (900.0, 2.5)];
        let tracks = |tags: [&[(&str, &str)]; 2]| {
            let network = network(&[(tags[0], &south), (tags[1], &north)], &stops);
            [[0, 1], [1, 0]].map(|calls| follow(&network, &calls, None).unwrap().0[0].1)
        };
        assert_eq!(tracks([RAIL, RAIL]), [0, 5]);
        let usual = |way| [RAIL, &[("railway:preferred_direction", way)]].concat();
        assert_eq!(tracks([&usual("backward"), &usual("forward")]), [5, 0]);
    }

    #[test]
    fn a_way_that_is_far_too_long_is_not_used() {
        // Around a circle that is not closed, the wrong way to a stop close by.
        let around = |radius: f64| {
            let point = |degrees: f64| {
                let (y, x) = degrees.to_radians().sin_cos();
                (radius * x, radius * y)
            };
            let track: Vec<_> = (0..=34).map(|i| point(f64::from(i) * 10.0)).collect();
            let network = network(&[(RAIL, &track)], &[track[0], track[34]]);
            follow(&network, &[0, 1], None)
        };
        assert!(around(900.0).is_some());
        assert!(around(2000.0).is_none());
    }

    #[test]
    fn a_stop_without_a_track_has_no_way() {
        let stops = [(0.0, 0.0), (900.0, 240.0), (900.0, 260.0)];
        let network = network(&[(RAIL, &[(0.0, 0.0), (1000.0, 0.0)])], &stops);
        assert!(follow(&network, &[0, 1], None).is_some());
        assert!(follow(&network, &[0, 2], None).is_none());
        assert_eq!(
            [0, 1, 2].map(|stop| network.is_far(stop)),
            [false, false, true]
        );
    }

    #[test]
    fn tags_say_which_tracks_are_for_passenger_trains() {
        let costs = |tags: &[(&str, &str)]| {
            read_way(1, vec![1, 2], &tags.iter().copied().collect()).map(|way| way.costs)
        };
        assert_eq!(costs(RAIL), Some([1.0, 1.0]));
        assert_eq!(costs(&[("railway", "light_rail")]), Some([1.0, 1.0]));
        assert_eq!(costs(YARD), Some([3.0, 3.0]));
        assert_eq!(costs(&[("railway", "disused")]), None);
        assert_eq!(costs(&[("railway", "tram")]), None);
        let types = ["0", "2", "3", "100", "109", "117", "200", ""];
        let trains: Vec<&str> = types.into_iter().filter(|t| is_train(t)).collect();
        assert_eq!(trains, ["2", "100", "109", "117"]);
    }
}
