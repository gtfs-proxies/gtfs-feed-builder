//! Moves shapes onto the roads and tram tracks of an OpenStreetMap extract.
//!
//! Roads and tracks are cut into short directed pieces. For every shape, `Network::follow`
//! finds the connected path of pieces that stays closest to the shape from its start to its
//! end. Where nothing suitable is near, the path leaves the network and keeps the shape.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use osmpbf::{Element, ElementReader};
use rayon::prelude::*;

use crate::shapes::{LatLon, Plane, Xy, distance, nearest};

/// Pieces, and the steps along a shape, are at most this long.
const STEP_M: f64 = 10.0;
/// Leaving or joining the network is as bad as keeping the shape for this long.
const SWITCH_M: f64 = 25.0;
/// Turning back sharply is as bad as keeping the shape for this long, unless the shape of a
/// bus does the same. Trams rarely turn back on the spot, even if their shape does. Without
/// this, a roundabout that is drawn too wide leads into an exit and back through the entry
/// next to it, because those are closer than the circle.
const U_TURN_M: f64 = 100.0;
/// The shape and the path may turn back this many steps apart.
const TURN_STEPS: usize = 3;
/// The ends of the path should be where the shape ends: their distance counts as if it
/// lasted for this long.
const ENDS_M: f64 = 50.0;
/// The cosine of the angle from which on a turn counts as sharp (140 degrees).
const SHARP: f64 = -0.77;
/// Driveways, yards and private roads have to be clearly nearer than other ways to be used:
/// the square of this is added to the square of their distance.
const MINOR_M: f64 = 8.0;
/// Ways are read if they are in a cell that a shape crosses, or next to one.
const CELL_M: f64 = 250.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
    Road,
    Tram,
}

impl Kind {
    /// How far the path may stray from the shape, and how far away it is as bad as keeping
    /// the shape. Tram shapes are often drawn along the road next to the tracks, and there
    /// is rarely another track to confuse them with.
    fn limits(self) -> (f64, f64) {
        match self {
            Self::Road => (30.0, 20.0),
            Self::Tram => (60.0, 45.0),
        }
    }

    /// Where vehicles of a GTFS `route_type` run, if OpenStreetMap can tell.
    pub fn of(route_type: &str) -> Option<Self> {
        match route_type.parse().ok()? {
            0 | 900..=906 => Some(Self::Tram),
            3 | 11 | 200..=209 | 700..=716 | 800 => Some(Self::Road),
            _ => None,
        }
    }
}

struct Way {
    id: i64,
    nodes: Vec<i64>,
    kind: Kind,
    minor: bool,
    forward: bool,
    backward: bool,
}

/// Read the tags of a way. Returns `None` if neither buses nor trams run there. Whether
/// other traffic may is not checked, nor are turn restrictions: the shape shows that the
/// vehicle does run there.
fn read_way(id: i64, nodes: Vec<i64>, tags: &HashMap<&str, &str>) -> Option<Way> {
    let tag = |key: &str| tags.get(key).copied().unwrap_or_default();
    let either = |keys: [&'static str; 2]| keys.map(tag).into_iter().find(|v| !v.is_empty());
    let closed = |value: &str| matches!(value, "no" | "private");
    let (kind, minor, one_way) = if tag("railway") == "tram" {
        let one_way = either(["oneway:tram", "oneway"]).unwrap_or_default();
        (Kind::Tram, tag("service") == "yard", one_way)
    } else {
        let for_buses = ["bus", "psv"]
            .iter()
            .any(|key| matches!(tag(key), "yes" | "designated" | "official"));
        let access = either(["motor_vehicle", "access"]).unwrap_or_default();
        let minor = match tag("highway") {
            "motorway" | "motorway_link" | "trunk" | "trunk_link" | "primary" | "primary_link"
            | "secondary" | "secondary_link" | "tertiary" | "tertiary_link" | "unclassified"
            | "residential" | "living_street" | "road" | "busway" | "bus_guideway" => {
                closed(access)
            }
            "service" => true,
            "pedestrian" | "track" | "footway" | "cycleway" | "path" if for_buses => false,
            _ => return None,
        };
        let round = matches!(tag("junction"), "roundabout" | "circular");
        let implied = round || tag("highway") == "motorway";
        let against = tag("busway").starts_with("opposite")
            || ["bus:lanes:backward", "psv:lanes:backward"]
                .iter()
                .any(|key| tag(key).contains("designated"))
            || !matches!(tag("lanes:bus:backward"), "" | "0")
            || !matches!(tag("lanes:psv:backward"), "" | "0");
        let one_way = match either(["oneway:bus", "oneway:psv"]) {
            Some(value) => value,
            None if against => "no",
            None if implied && tag("oneway").is_empty() => "yes",
            None => tag("oneway"),
        };
        (Kind::Road, minor && !for_buses, one_way)
    };
    if tag("area") == "yes" {
        return None;
    }
    Some(Way {
        id,
        nodes,
        kind,
        minor,
        forward: one_way != "-1",
        backward: !matches!(one_way, "yes" | "true" | "1"),
    })
}

type Cell = (i32, i32);

fn cell(p: Xy, size: f64) -> Cell {
    ((p[0] / size).floor() as i32, (p[1] / size).floor() as i32)
}

fn around((x, y): Cell) -> impl Iterator<Item = Cell> {
    (x - 1..=x + 1).flat_map(move |x| (y - 1..=y + 1).map(move |y| (x, y)))
}

/// The points along a line, close enough together for matching.
fn steps(line: &[LatLon], plane: Plane) -> Vec<(LatLon, Xy)> {
    let mut points = Vec::new();
    for pair in line.windows(2) {
        let (a, b) = (plane.project(pair[0]), plane.project(pair[1]));
        let count = (distance(a, b) / STEP_M).ceil().max(1.0) as usize;
        points.extend((0..count).map(|i| {
            let point = pair[0].towards(pair[1], i as f64 / count as f64);
            (point, plane.project(point))
        }));
    }
    points.extend(line.last().map(|p| (*p, plane.project(*p))));
    points
}

/// For every step, whether the line itself turns back sharply close to it.
fn turns_back(steps: &[(LatLon, Xy)]) -> Vec<bool> {
    let mut result = vec![false; steps.len()];
    for (i, turn) in steps.windows(3).enumerate() {
        let [a, b, c] = [turn[0].1, turn[1].1, turn[2].1];
        let dot = (b[0] - a[0]) * (c[0] - b[0]) + (b[1] - a[1]) * (c[1] - b[1]);
        if dot < SHARP * distance(a, b) * distance(b, c) {
            let to = (i + 1 + TURN_STEPS).min(steps.len() - 1);
            result[(i + 1).saturating_sub(TURN_STEPS)..=to].fill(true);
        }
    }
    result
}

/// A short stretch of a road or track, in one direction.
struct Piece {
    from: usize,
    to: usize,
    length: f64,
    /// Unit vector in the direction of travel.
    heading: Xy,
    minor: bool,
}

/// All roads or all tracks near the shapes.
pub struct Network {
    kind: Kind,
    /// See `Kind::limits`.
    reach: f64,
    off: f64,
    vertices: Vec<(LatLon, Xy)>,
    pieces: Vec<Piece>,
    /// For each vertex, the pieces that start there.
    next: Vec<Vec<usize>>,
    /// Pieces by the cell of their middle. Everything within reach is in the same cell or
    /// in one next to it.
    grid: HashMap<Cell, Vec<usize>>,
}

impl Network {
    fn vertex(&mut self, point: LatLon, plane: Plane) -> usize {
        self.vertices.push((point, plane.project(point)));
        self.next.push(Vec::new());
        self.vertices.len() - 1
    }

    fn piece(&mut self, from: usize, to: usize, minor: bool) {
        let (a, b) = (self.vertices[from].1, self.vertices[to].1);
        let (index, length) = (self.pieces.len(), distance(a, b));
        self.pieces.push(Piece {
            from,
            to,
            length,
            heading: [(b[0] - a[0]) / length, (b[1] - a[1]) / length],
            minor,
        });
        self.next[from].push(index);
        let middle = [(a[0] + b[0]) / 2.0, (a[1] + b[1]) / 2.0];
        let cell = self.cell(middle);
        self.grid.entry(cell).or_default().push(index);
    }

    fn cell(&self, p: Xy) -> Cell {
        cell(p, self.reach + STEP_M)
    }

    fn new(kind: Kind, ways: &[&Way], nodes: &HashMap<i64, LatLon>, plane: Plane) -> Self {
        let (reach, off) = kind.limits();
        let mut network = Self {
            kind,
            reach,
            off,
            vertices: Vec::new(),
            pieces: Vec::new(),
            next: Vec::new(),
            grid: HashMap::new(),
        };
        let mut known: HashMap<i64, usize> = HashMap::new();
        for way in ways {
            for pair in way.nodes.windows(2) {
                let (Some(a), Some(b)) = (nodes.get(&pair[0]), nodes.get(&pair[1])) else {
                    continue;
                };
                let mut ends = [(pair[0], *a), (pair[1], *b)].map(|(id, point)| {
                    *known
                        .entry(id)
                        .or_insert_with(|| network.vertex(point, plane))
                });
                let last = ends[1];
                let length = distance(network.vertices[ends[0]].1, network.vertices[last].1);
                let count = (length / STEP_M).ceil() as usize;
                for i in 1..=count {
                    ends[1] = if i == count {
                        last
                    } else {
                        network.vertex(a.towards(*b, i as f64 / count as f64), plane)
                    };
                    if way.forward {
                        network.piece(ends[0], ends[1], way.minor);
                    }
                    if way.backward {
                        network.piece(ends[1], ends[0], way.minor);
                    }
                    ends[0] = ends[1];
                }
            }
        }
        network
    }

    /// The pieces within reach of a point, sorted by piece, and how badly they fit there:
    /// the squared distance, plus something for minor ways.
    fn near(&self, p: Xy) -> Vec<(usize, f64)> {
        let mut found: Vec<(usize, f64)> = around(self.cell(p))
            .filter_map(|cell| self.grid.get(&cell))
            .flatten()
            .map(|piece| (*piece, self.nearest(p, *piece).0))
            .filter(|(_, gap)| *gap <= self.reach)
            .map(|(piece, gap)| {
                let minor = if self.pieces[piece].minor {
                    MINOR_M * MINOR_M
                } else {
                    0.0
                };
                (piece, gap * gap + minor)
            })
            .collect();
        found.sort_unstable_by_key(|(piece, _)| *piece);
        found
    }

    /// Distance to a piece, and the fraction of the piece that is closest.
    fn nearest(&self, p: Xy, piece: usize) -> (f64, f64) {
        let Piece { from, to, .. } = self.pieces[piece];
        nearest(p, self.vertices[from].1, self.vertices[to].1, 0.0)
    }

    fn place(&self, p: Xy, piece: usize) -> LatLon {
        let Piece { from, to, .. } = self.pieces[piece];
        let (from, to) = (self.vertices[from].0, self.vertices[to].0);
        from.towards(to, self.nearest(p, piece).1)
    }

    /// What it costs if an end of the path fits this badly to the end of the line.
    fn end_cost(&self, misfit: f64) -> f64 {
        2.0 * misfit * ENDS_M
    }

    /// The path through the network that stays closest to a line.
    pub fn follow(&self, line: &[LatLon], plane: Plane) -> Followed {
        let steps = steps(line, plane);
        let layers = self.search(&steps);
        self.trace(&steps, &layers)
    }

    /// For every step along the line, the cheapest way to be on each piece near it. Every
    /// metre along the line and every metre along the network costs what `near` says about
    /// the two. Off the network, both are the same metre.
    fn search(&self, steps: &[(LatLon, Xy)]) -> Vec<Layer> {
        let off_cost = 2.0 * self.off * self.off;
        let switch_cost = off_cost * SWITCH_M;
        let u_turn_cost = off_cost * U_TURN_M;
        let turns_back = match self.kind {
            Kind::Road => turns_back(steps),
            Kind::Tram => vec![false; steps.len()],
        };
        let mut layers: Vec<Layer> = Vec::with_capacity(steps.len());
        let mut open = BinaryHeap::new();
        for (i, (_, here)) in steps.iter().enumerate() {
            let near = self.near(*here);
            let mut on: Vec<State> = near
                .iter()
                .map(|(piece, misfit)| State {
                    piece: *piece,
                    misfit: *misfit,
                    cost: f64::INFINITY,
                    from: From::Off,
                })
                .collect();
            let find = |on: &[State], piece: usize| on.binary_search_by_key(&piece, |s| s.piece);
            // What it costs to enter a piece from the one before it.
            let enter = |before: usize, state: &State| {
                let (before, piece) = (&self.pieces[before], &self.pieces[state.piece]);
                let ([ax, ay], [bx, by]) = (before.heading, piece.heading);
                let turn = if ax * bx + ay * by < SHARP && !turns_back[i] {
                    u_turn_cost
                } else {
                    0.0
                };
                turn + state.misfit * piece.length
            };
            let off;
            if let Some(last) = layers.last() {
                let walked = distance(steps[i - 1].1, *here);
                let best =
                    (0..last.on.len()).min_by(|a, b| last.on[*a].cost.total_cmp(&last.on[*b].cost));
                let leave = best.map(|b| (last.on[b].cost + switch_cost, From::Before(b)));
                off = [Some((last.off.0, From::Off)), leave]
                    .into_iter()
                    .flatten()
                    .min_by(|a, b| a.0.total_cmp(&b.0))
                    .map(|(cost, from)| (cost + off_cost * walked, from))
                    .unwrap_or((f64::INFINITY, From::Off));
                for state in &mut on {
                    state.cost = last.off.0 + switch_cost + state.misfit * walked;
                }
                for (b, before) in last.on.iter().enumerate() {
                    if let Ok(same) = find(&on, before.piece) {
                        let cost = before.cost + on[same].misfit * walked;
                        on[same].improve(cost, From::Before(b));
                    }
                    for piece in &self.next[self.pieces[before.piece].to] {
                        if let Ok(next) = find(&on, *piece) {
                            let cost = before.cost
                                + enter(before.piece, &on[next])
                                + on[next].misfit * walked;
                            on[next].improve(cost, From::Before(b));
                        }
                    }
                }
            } else {
                off = (self.end_cost(self.off * self.off), From::Off);
                for state in &mut on {
                    state.cost = self.end_cost(state.misfit);
                }
            }
            // Walk on along the network while the line stands still.
            open.extend(on.iter().enumerate().map(|(s, state)| Open(state.cost, s)));
            while let Some(Open(cost, s)) = open.pop() {
                if cost > on[s].cost {
                    continue;
                }
                for piece in &self.next[self.pieces[on[s].piece].to] {
                    if let Ok(next) = find(&on, *piece) {
                        let cost = cost + enter(on[s].piece, &on[next]);
                        if on[next].improve(cost, From::Here(s)) {
                            open.push(Open(cost, next));
                        }
                    }
                }
            }
            layers.push(Layer { on, off });
        }
        layers
    }

    /// Walk back through the layers and collect the points of the path.
    fn trace(&self, steps: &[(LatLon, Xy)], layers: &[Layer]) -> Followed {
        let last = &layers[layers.len() - 1];
        let cost = |s: &usize| last.on[*s].cost + self.end_cost(last.on[*s].misfit);
        let mut at = (0..last.on.len())
            .min_by(|a, b| cost(a).total_cmp(&cost(b)))
            .filter(|best| cost(best) <= last.off.0 + self.end_cost(self.off * self.off));
        // Pairs of a step and the piece that the path is on, or none if it is off.
        let mut path = Vec::new();
        let mut i = layers.len() - 1;
        loop {
            path.push((i, at.map(|s| layers[i].on[s].piece)));
            let from = at.map_or(layers[i].off.1, |s| layers[i].on[s].from);
            if let From::Here(s) = from {
                at = Some(s);
                continue;
            }
            if i == 0 {
                break;
            }
            i -= 1;
            at = match from {
                From::Before(s) => Some(s),
                _ => None,
            };
        }
        path.reverse();

        let mut followed = Followed::default();
        let mut before: Option<(usize, usize)> = None;
        for (i, piece) in path {
            let (point, here) = steps[i];
            match (before, piece) {
                (None, Some(piece)) => followed.points.push(self.place(here, piece)),
                (Some((_, old)), Some(new)) if old != new => {
                    let from = self.pieces[new].from;
                    followed.points.push(self.vertices[from].0);
                }
                (Some((i, old)), None) => {
                    followed.points.push(self.place(steps[i].1, old));
                    followed.points.push(point);
                }
                (None, None) => followed.points.push(point),
                _ => {}
            }
            if before.is_none_or(|(old, _)| old != i) && i > 0 {
                let walked = distance(steps[i - 1].1, here);
                match piece {
                    Some(_) => followed.on_m += walked,
                    None => followed.off_m += walked,
                }
            }
            before = piece.map(|piece| (i, piece));
        }
        if let Some((i, piece)) = before {
            followed.points.push(self.place(steps[i].1, piece));
        }
        followed
    }
}

/// A line that was moved onto the network.
#[derive(Default)]
pub struct Followed {
    pub points: Vec<LatLon>,
    /// Metres of the original line that were moved onto the network.
    pub on_m: f64,
    /// Metres that were kept, because nothing suitable is near.
    pub off_m: f64,
}

#[derive(Clone, Copy)]
enum From {
    /// A state at the previous step.
    Before(usize),
    /// A state at the same step.
    Here(usize),
    /// Off the network, at the previous step.
    Off,
}

struct State {
    piece: usize,
    misfit: f64,
    cost: f64,
    from: From,
}

impl State {
    fn improve(&mut self, cost: f64, from: From) -> bool {
        let better = cost < self.cost;
        if better {
            (self.cost, self.from) = (cost, from);
        }
        better
    }
}

struct Layer {
    on: Vec<State>,
    off: (f64, From),
}

/// An entry of the search queue; the cheapest one comes out first.
struct Open(f64, usize);

impl Ord for Open {
    fn cmp(&self, other: &Self) -> Ordering {
        other.0.total_cmp(&self.0).then(other.1.cmp(&self.1))
    }
}

impl PartialOrd for Open {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Open {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Open {}

type Nodes = Vec<(i64, LatLon)>;

/// Read a `.osm.pbf` file: the nodes that are wanted, and all roads and tracks. Its blocks
/// are read in any order.
fn read(path: &Path, wanted: impl Fn(i64, LatLon) -> bool + Sync) -> Result<(Nodes, Vec<Way>)> {
    let node = |id: i64, lat: f64, lon: f64| {
        let point = LatLon(lat, lon);
        Vec::from_iter(wanted(id, point).then_some((id, point)))
    };
    let context = || format!("cannot read {}", path.display());
    ElementReader::from_path(path)
        .with_context(context)?
        .par_map_reduce(
            |element| match element {
                Element::Node(n) => (node(n.id(), n.lat(), n.lon()), vec![]),
                Element::DenseNode(n) => (node(n.id(), n.lat(), n.lon()), vec![]),
                Element::Way(way) => {
                    let way = read_way(way.id(), way.refs().collect(), &way.tags().collect());
                    (vec![], Vec::from_iter(way))
                }
                Element::Relation(_) => (vec![], vec![]),
            },
            || (Vec::new(), Vec::new()),
            |(mut nodes, mut ways), (more_nodes, more_ways)| {
                nodes.extend(more_nodes);
                ways.extend(more_ways);
                (nodes, ways)
            },
        )
        .with_context(context)
}

/// Read the roads and tracks near the given lines from a `.osm.pbf` file.
pub fn load(path: &Path, plane: Plane, lines: &[&[LatLon]]) -> Result<HashMap<Kind, Network>> {
    let crossed: HashSet<Cell> = lines
        .par_iter()
        .flat_map_iter(|line| steps(line, plane))
        .map(|(_, p)| cell(p, CELL_M))
        .collect();
    let near: HashSet<Cell> = crossed.into_iter().flat_map(around).collect();
    let (nodes, mut ways) = read(path, |_, point| {
        near.contains(&cell(plane.project(point), CELL_M))
    })?;
    ways.sort_unstable_by_key(|way| way.id);
    let mut nodes: HashMap<i64, LatLon> = nodes.into_iter().collect();
    // On a long straight road the next node can be far away.
    let far: HashSet<i64> = ways
        .iter()
        .flat_map(|way| way.nodes.windows(2))
        .filter_map(
            |ends| match [0, 1].map(|end| nodes.contains_key(&ends[end])) {
                [true, false] => Some(ends[1]),
                [false, true] => Some(ends[0]),
                _ => None,
            },
        )
        .collect();
    if !far.is_empty() {
        nodes.extend(read(path, |id, _| far.contains(&id))?.0);
    }
    let networks: HashMap<Kind, Network> = [Kind::Road, Kind::Tram]
        .into_par_iter()
        .map(|kind| {
            let ways: Vec<&Way> = ways.iter().filter(|way| way.kind == kind).collect();
            (kind, Network::new(kind, &ways, &nodes, plane))
        })
        .collect();
    ensure!(
        networks.values().any(|network| !network.pieces.is_empty()),
        "{} has no roads or tram tracks near the shapes",
        path.display()
    );
    Ok(networks)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tags and points of a way.
    type Drawn<'a> = (&'a [(&'a str, &'a str)], &'a [(f64, f64)]);

    const LAT: f64 = 50.0;

    /// A point given in metres east and north of a fixed origin.
    fn at((x, y): (f64, f64)) -> LatLon {
        let origin = Plane::at(LAT).project(LatLon(LAT, 19.0));
        let step = Plane::at(LAT).project(LatLon(LAT + 1.0, 20.0));
        LatLon(
            LAT + y / (step[1] - origin[1]),
            19.0 + x / (step[0] - origin[0]),
        )
    }

    /// Ways are given by their tags and points; equal points are the same node.
    fn network(kind: Kind, ways: &[Drawn]) -> Network {
        let mut nodes = HashMap::new();
        let ways: Vec<Way> = ways
            .iter()
            .zip(1..)
            .map(|((tags, points), id)| {
                let points = points.iter().map(|(x, y)| {
                    let node = (x * 10.0) as i64 * 1_000_000 + (y * 10.0) as i64;
                    nodes.insert(node, at((*x, *y)));
                    node
                });
                read_way(id, points.collect(), &tags.iter().copied().collect()).unwrap()
            })
            .collect();
        Network::new(
            kind,
            &ways.iter().collect::<Vec<_>>(),
            &nodes,
            Plane::at(LAT),
        )
    }

    /// The path in whole metres, without points in the middle of straight stretches.
    fn follow(network: &Network, shape: &[(f64, f64)]) -> (Vec<(i32, i32)>, f64) {
        let shape: Vec<LatLon> = shape.iter().map(|p| at(*p)).collect();
        let plane = Plane::at(LAT);
        let origin = plane.project(at((0.0, 0.0)));
        let followed = network.follow(&shape, plane);
        let line = crate::shapes::Line::new(&followed.points, plane, 0.5).unwrap();
        let points = line.points.iter().map(|p| {
            let [x, y] = plane.project(*p);
            (
                (x - origin[0]).round() as i32,
                (y - origin[1]).round() as i32,
            )
        });
        (points.collect(), followed.off_m.round())
    }

    const STREET: &[(&str, &str)] = &[("highway", "residential")];
    const ONE_WAY: &[(&str, &str)] = &[("highway", "residential"), ("oneway", "yes")];
    const TRACK: &[(&str, &str)] = &[("railway", "tram"), ("oneway", "yes")];

    #[test]
    fn a_shape_moves_onto_the_street_and_around_its_corners() {
        let streets = network(
            Kind::Road,
            &[
                (STREET, &[(0.0, 0.0), (300.0, 0.0), (300.0, 200.0)]),
                (STREET, &[(300.0, 0.0), (500.0, 0.0)]),
            ],
        );
        let (path, off) = follow(&streets, &[(50.0, 9.0), (290.0, 7.0), (308.0, 150.0)]);
        assert_eq!(path, [(50, 0), (300, 0), (300, 150)]);
        assert_eq!(off, 0.0);
    }

    #[test]
    fn trams_use_the_track_of_their_direction() {
        let tracks = network(
            Kind::Tram,
            &[
                (TRACK, &[(0.0, 0.0), (400.0, 0.0)]),
                (TRACK, &[(400.0, 3.0), (0.0, 3.0)]),
            ],
        );
        // Both shapes are drawn closer to the other track.
        let (path, _) = follow(&tracks, &[(20.0, 5.0), (380.0, 5.0)]);
        assert_eq!(path, [(20, 0), (380, 0)]);
        let (path, _) = follow(&tracks, &[(380.0, -2.0), (20.0, -2.0)]);
        assert_eq!(path, [(380, 3), (20, 3)]);
    }

    #[test]
    fn a_shape_is_kept_where_a_street_is_missing() {
        let streets = network(
            Kind::Road,
            &[
                (STREET, &[(0.0, 0.0), (300.0, 0.0)]),
                (STREET, &[(700.0, 0.0), (1000.0, 0.0)]),
            ],
        );
        let (path, off) = follow(&streets, &[(0.0, 5.0), (1000.0, 5.0)]);
        // Joining the network takes up to the reach of 30 m on both sides.
        let kept = [(0, 0), (300, 0), (337, 5), (663, 5), (700, 0), (1000, 0)];
        assert_eq!(path, kept);
        assert_eq!(off, 337.0);
    }

    #[test]
    fn a_roundabout_that_is_drawn_too_wide_does_not_lead_into_an_exit() {
        let ring: Vec<(f64, f64)> = (0..=24)
            .map(|i| f64::from(i % 24) * std::f64::consts::TAU / 24.0)
            .map(|angle| ((20.0 * angle.cos()).round(), (20.0 * angle.sin()).round()))
            .collect();
        let round = [("highway", "primary"), ("junction", "roundabout")];
        let streets = network(
            Kind::Road,
            &[
                (&round, &ring),
                (STREET, &[(150.0, 0.0), (20.0, 0.0)]),
                (STREET, &[(-20.0, 0.0), (-150.0, 0.0)]),
                // The exit to the north and the entry from there meet at a sharp angle.
                (ONE_WAY, &[(5.0, 19.0), (0.0, 45.0)]),
                (ONE_WAY, &[(0.0, 45.0), (-5.0, 19.0)]),
                (STREET, &[(0.0, 45.0), (0.0, 200.0)]),
            ],
        );
        let wide = [
            (150.0, 0.0),
            (34.0, 0.0),
            (24.0, 26.0),
            (0.0, 36.0),
            (-24.0, 26.0),
            (-34.0, 0.0),
            (-150.0, 0.0),
        ];
        let (path, off) = follow(&streets, &wide);
        assert!(path.iter().all(|(_, y)| (0..=20).contains(y)), "{path:?}");
        assert_eq!(off, 0.0);
    }

    #[test]
    fn a_street_driven_out_and_back_is_followed_twice() {
        let streets = network(Kind::Road, &[(STREET, &[(0.0, 0.0), (600.0, 0.0)])]);
        let (path, _) = follow(&streets, &[(0.0, 4.0), (400.0, 4.0), (0.0, 4.0)]);
        assert_eq!(path.len(), 3, "{path:?}");
        assert_eq!((path[0], path[2]), ((0, 0), (0, 0)));
        assert!((390..=410).contains(&path[1].0));
    }

    #[test]
    fn driveways_are_only_used_if_the_street_is_much_further_away() {
        let driveway: &[(&str, &str)] = &[("highway", "service")];
        let ways: [Drawn; 2] = [
            (STREET, &[(0.0, 0.0), (400.0, 0.0)]),
            (
                driveway,
                &[(0.0, 0.0), (10.0, 12.0), (390.0, 12.0), (400.0, 0.0)],
            ),
        ];
        let streets = network(Kind::Road, &ways);
        let highest = |y: f64| {
            let (path, _) = follow(&streets, &[(50.0, y), (350.0, y)]);
            path.iter().map(|(_, y)| *y).max()
        };
        assert_eq!(highest(7.0), Some(0));
        assert_eq!(highest(12.0), Some(12));
    }

    #[test]
    fn trams_may_be_drawn_further_from_their_tracks_than_buses_from_streets() {
        let shape = [(50.0, 38.0), (550.0, 38.0)];
        let line = [(0.0, 0.0), (600.0, 0.0)];
        let tracks = network(Kind::Tram, &[(TRACK, &line)]);
        let (path, off) = follow(&tracks, &shape);
        assert!(path.iter().all(|(_, y)| *y == 0), "{path:?}");
        assert_eq!(off, 0.0);
        let streets = network(Kind::Road, &[(STREET, &line)]);
        assert_eq!(follow(&streets, &shape), (vec![(50, 38), (550, 38)], 500.0));
    }

    #[test]
    fn tags_say_who_may_use_a_way_and_in_which_direction() {
        let read = |tags: &[(&str, &str)]| {
            let way = read_way(1, vec![], &tags.iter().copied().collect())?;
            Some((way.kind, way.minor, way.forward, way.backward))
        };
        let road = |minor, forward, backward| Some((Kind::Road, minor, forward, backward));
        let street = ("highway", "residential");
        let cases: &[(&[(&str, &str)], _)] = &[
            (&[street], road(false, true, true)),
            (&[street, ("oneway", "yes")], road(false, true, false)),
            (&[street, ("oneway", "-1")], road(false, false, true)),
            (
                &[street, ("oneway", "yes"), ("oneway:bus", "no")],
                road(false, true, true),
            ),
            (
                &[street, ("oneway", "yes"), ("lanes:psv:backward", "1")],
                road(false, true, true),
            ),
            (&[street, ("access", "private")], road(true, true, true)),
            (
                &[street, ("access", "no"), ("bus", "yes")],
                road(false, true, true),
            ),
            (&[street, ("area", "yes")], None),
            (&[("highway", "motorway")], road(false, true, false)),
            (
                &[("highway", "tertiary"), ("junction", "roundabout")],
                road(false, true, false),
            ),
            (&[("highway", "service")], road(true, true, true)),
            (
                &[("highway", "service"), ("psv", "designated")],
                road(false, true, true),
            ),
            (&[("highway", "footway")], None),
            (
                &[("highway", "pedestrian"), ("bus", "yes")],
                road(false, true, true),
            ),
            (&[("highway", "construction")], None),
            (&[("building", "yes")], None),
            (
                &[("railway", "tram")],
                Some((Kind::Tram, false, true, true)),
            ),
            (
                &[("railway", "tram"), ("oneway", "yes")],
                Some((Kind::Tram, false, true, false)),
            ),
            (
                &[("railway", "tram"), ("service", "yard")],
                Some((Kind::Tram, true, true, true)),
            ),
            (&[("railway", "rail")], None),
        ];
        for (tags, expected) in cases {
            assert_eq!(read(tags), *expected, "{tags:?}");
        }
    }
}
