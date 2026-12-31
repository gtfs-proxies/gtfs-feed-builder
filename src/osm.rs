//! Moves shapes onto the roads and tram tracks of an OpenStreetMap extract.
//!
//! Roads and tracks are cut into short directed pieces. For every shape, `Network::follow`
//! finds the connected path of pieces that stays closest to the shape from its start to its
//! end. Where nothing suitable is near, the path leaves the network and keeps the shape.
//!
//! Shapes are often drawn too roughly to tell a road from the one next to it. So the path
//! also has to pass the stops of the trip, with the doors on their side, and it prefers
//! roads that buses are known to use: those on a route of the same line first, then those on
//! any route and those that are open to buses only.
//!
//! Buses without a shape are different: `connect` finds their way from stop to stop.
//!
//! Costs are squared metres (how badly a piece fits) times metres (for how long).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet};
use std::iter;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use osmpbf::{Element, ElementReader, RelMemberType};
use rayon::prelude::*;

use crate::shapes::{LatLon, Line, Plane, Xy, distance, nearest};

mod connect;

/// Pieces, and the steps along a shape, are at most this long.
const STEP_M: f64 = 10.0;
/// Leaving or joining the network is as bad as keeping the shape for this long.
const SWITCH_M: f64 = 70.0;
/// Turning back sharply is as bad as keeping the shape for this long, unless the shape of a
/// bus does the same. Trams rarely turn back on the spot, even if their shape does. Without
/// this, a roundabout that is drawn too wide leads into an exit and back through the entry
/// next to it, because those are closer than the circle.
const U_TURN_M: f64 = 200.0;
/// The same for a forbidden turn. This has to be less than leaving and joining the network
/// again: often the map does not say that buses are exempt, and the shape turns there too.
const FORBIDDEN_M: f64 = 50.0;
/// Where the shape goes on but the path does not, every metre counts as if it was this far
/// away, on top of the distance. Otherwise the path skips loops of the shape.
const SKIPPED_M: f64 = 20.0;
/// The shape and the path may turn back this many steps apart.
const TURN_STEPS: usize = 3;
/// The ends of the path should be where the shape ends: their distance counts as if it
/// lasted for this long.
const ENDS_M: f64 = 50.0;
/// The cosine of the angle from which on a turn counts as sharp (140 degrees).
const SHARP: f64 = -0.77;
/// The cosine of the angle from which on two directions count as opposite (120 degrees).
const AGAINST: f64 = -0.5;
/// Driveways, yards and private roads have to be clearly nearer than other ways to be used:
/// the square of this is added to the square of their distance.
const MINOR_M: f64 = 8.0;
/// The same for roads that are on no route of the line, though it has routes in the map.
const OTHER_LINE_M: f64 = 7.0;
/// The same for roads that are on no route at all and not made for buses.
const NO_ROUTE_M: f64 = 7.0;
/// A gap in the path is closed along the line's own route if the path is off that route for at
/// most this long. The gap says nothing about roads further away.
const AROUND_GAP_M: f64 = 500.0;
/// The same along the routes of other lines, which say less about where this line runs.
const AROUND_GAP_OTHERS_M: f64 = 300.0;
/// The way around a gap may be this much longer, for example around a new junction, but it
/// has to be at least this share of what it replaces. Otherwise it only turns back earlier.
const LONGER_M: f64 = 300.0;
const SHORTER: f64 = 0.5;
/// A shape runs along a road in the wrong direction if it is this close to it.
const AGAINST_M: f64 = 10.0;
/// Every metre of the path costs at least as much as if it was this far away, so that a
/// detour is not taken only because it is a little closer to the shape.
const LENGTH_M: f64 = 7.0;
/// A right angle costs as much as keeping the shape for this long, a sharper turn up to
/// twice that and a gentle bend next to nothing.
const CORNER_M: f64 = 5.0;
/// Passing a stop on the wrong road is as bad as if the path was away from its road for
/// this long.
const STOP_M: f64 = 500.0;
/// The same if only the platform is known, and with it only the most likely road.
const PLATFORM_M: f64 = 125.0;
/// The path passes the place of a stop on the road if it is this close.
const ON_ROAD_M: f64 = STEP_M / 2.0;
/// Beyond this distance, one wrong road is as bad as the other.
const STOP_REACH_M: f64 = 15.0;
/// Having a stop on the side without doors is as bad as being this much further away.
const WRONG_SIDE_M: f64 = 10.0;
/// Stops this close to the middle of the road can be on either side of it.
const SIDE_SLACK_M: f64 = 2.0;
/// An object in the map is only believed to be the stop with its ID if it is this close.
const SAME_STOP_M: f64 = 100.0;
/// A stop position belongs to the platform after it in a route if it is this close.
const PLATFORM_ROAD_M: f64 = 60.0;
/// Ways are read if they are in a cell that a shape crosses, or next to one.
const CELL_M: f64 = 250.0;
/// Where there is no shape, they are read if they are this close to the straight line between
/// two stops, plus this share of its length.
const BETWEEN_M: f64 = 1000.0;
const BETWEEN: f64 = 0.25;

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
            Self::Road => (50.0, 20.0),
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

/// The name of a line without what feeds and maps write differently: "830 n" is "830N".
fn line_name(name: &str) -> String {
    let letters = name.chars().filter(|c| c.is_alphanumeric());
    letters.flat_map(char::to_uppercase).collect()
}

struct Way {
    id: i64,
    nodes: Vec<i64>,
    kind: Kind,
    minor: bool,
    /// Open to buses, but not to other traffic.
    buses_only: bool,
    roundabout: bool,
    /// Closed now, but the timetable can still have buses there.
    under_construction: bool,
    /// How many times as long a bus takes for a metre as on a main road.
    pace: f64,
    forward: bool,
    backward: bool,
}

impl Way {
    /// `one_way` is the value of the `oneway` tag that counts.
    fn new(kind: Kind, one_way: &str) -> Self {
        Self {
            id: 0,
            nodes: Vec::new(),
            kind,
            minor: false,
            buses_only: false,
            roundabout: false,
            under_construction: false,
            pace: 1.0,
            forward: one_way != "-1",
            backward: !matches!(one_way, "yes" | "true" | "1"),
        }
    }
}

/// Read the tags of a way: the road for buses and the track for trams, which can be the same
/// way. Ways that are closed to traffic are only marked as minor: the shape shows that the
/// vehicle does run there.
fn read_way(id: i64, nodes: &[i64], tags: &HashMap<&str, &str>) -> Vec<Way> {
    if tags.get("area") == Some(&"yes") {
        return Vec::new();
    }
    let ways = [read_road(tags), read_track(tags)].into_iter().flatten();
    ways.map(|way| Way {
        id,
        nodes: nodes.to_vec(),
        ..way
    })
    .collect()
}

/// The first of these tags that a way has.
fn first<'a>(tags: &HashMap<&str, &'a str>, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| tags.get(key).copied())
}

fn read_track(tags: &HashMap<&str, &str>) -> Option<Way> {
    let one_way = first(tags, &["oneway:tram", "oneway"]).unwrap_or_default();
    (tags.get("railway") == Some(&"tram")).then(|| Way {
        minor: tags.get("service") == Some(&"yard"),
        ..Way::new(Kind::Tram, one_way)
    })
}

fn read_road(tags: &HashMap<&str, &str>) -> Option<Way> {
    let tag = |key: &str| tags.get(key).copied().unwrap_or_default();
    let busway = matches!(tag("highway"), "busway" | "bus_guideway");
    let for_buses = busway
        || ["bus", "psv"]
            .iter()
            .any(|key| matches!(tag(key), "yes" | "designated" | "official"));
    let access = first(tags, &["motor_vehicle", "vehicle", "access"]).unwrap_or_default();
    let under_construction = tag("highway") == "construction";
    let class = tag(if under_construction {
        "construction"
    } else {
        "highway"
    });
    let closed = under_construction || matches!(access, "no" | "private");
    let mut buses_only = busway || (for_buses && closed && !under_construction);
    let minor = match class {
        "motorway" | "motorway_link" | "trunk" | "trunk_link" | "primary" | "primary_link"
        | "secondary" | "secondary_link" | "tertiary" | "tertiary_link" | "unclassified"
        | "residential" | "living_street" | "road" | "busway" | "bus_guideway" => closed,
        "service" => true,
        "pedestrian" | "track" | "footway" | "cycleway" | "path" if for_buses => {
            buses_only = true;
            false
        }
        _ => return None,
    };
    let mut pace = match class {
        "tertiary" | "tertiary_link" => 1.1,
        "unclassified" => 1.4,
        "residential" | "road" | "pedestrian" | "track" | "footway" | "cycleway" | "path" => 1.7,
        "living_street" | "service" => 2.0,
        _ => 1.0,
    };
    if closed && !buses_only {
        pace *= 3.0;
    }
    // Unlike roundabouts, other circular junctions can have traffic in both directions.
    let implied = tag("junction") == "roundabout" || tag("highway") == "motorway";
    let one_way = match tag("oneway") {
        "" if implied => "yes",
        value => value,
    };
    // Lanes for buses against the direction of the other traffic.
    let against = if one_way == "-1" {
        "forward"
    } else {
        "backward"
    };
    let both_ways = tag("busway").starts_with("opposite")
        || ["bus", "psv"].iter().any(|who| {
            tag(&format!("{who}:lanes:{against}")).contains("designated")
                || !matches!(tag(&format!("lanes:{who}:{against}")), "" | "0")
        });
    let one_way = match first(tags, &["oneway:bus", "oneway:psv"]) {
        Some(value) => value,
        None if both_ways => "no",
        None => one_way,
    };
    Some(Way {
        minor: minor && !for_buses,
        buses_only,
        roundabout: matches!(tag("junction"), "roundabout" | "circular"),
        under_construction,
        pace,
        ..Way::new(Kind::Road, one_way)
    })
}

/// A node or a way.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Object {
    Node(i64),
    Way(i64),
}

/// A stop of the feed.
#[derive(Clone, Copy)]
pub struct Place<'a> {
    pub id: &'a str,
    pub code: &'a str,
    pub point: LatLon,
}

impl Default for Place<'_> {
    fn default() -> Self {
        Self {
            id: "",
            code: "",
            point: LatLon(0.0, 0.0),
        }
    }
}

/// A stop position or a platform.
struct Marker {
    object: Object,
    /// The IDs that the stop has in GTFS feeds.
    ids: Vec<String>,
    /// The codes that the stop has in GTFS feeds, by tag, the most important tag first.
    codes: Vec<Vec<String>>,
    /// Whether this is where the vehicle stops, not where passengers wait.
    on_road: bool,
    /// The nodes around a platform that is drawn as a way.
    outline: Vec<i64>,
}

/// `code_tags` are the tags that have the `stop_code`, if any, the most important first.
fn read_marker(
    object: Object,
    outline: Vec<i64>,
    tags: &HashMap<&str, &str>,
    code_tags: &[String],
) -> Option<Marker> {
    let on_road = tags.get("public_transport") == Some(&"stop_position");
    let list = |tag: &str| -> Vec<String> {
        let values = tags.get(tag).into_iter().flat_map(|all| all.split(';'));
        values.map(|value| value.trim().to_owned()).collect()
    };
    let ids = list("gtfs:stop_id");
    // Roads and many other things have tags such as `ref` too.
    let is_stop = [
        ("public_transport", &["stop_position", "platform"]),
        ("highway", &["bus_stop", "platform"]),
        ("railway", &["tram_stop", "platform"]),
    ]
    .iter()
    .any(|(key, kinds)| tags.get(key).is_some_and(|kind| kinds.contains(kind)));
    let codes: Vec<Vec<String>> = match is_stop {
        true => code_tags.iter().map(|tag| list(tag)).collect(),
        false => vec![],
    };
    let is_named = !ids.is_empty() || codes.iter().any(|codes| !codes.is_empty());
    (on_road || is_named).then_some(Marker {
        object,
        ids,
        codes,
        on_road,
        outline,
    })
}

/// One direction or variant of a line.
struct Route {
    kind: Kind,
    /// See `line_name`.
    line: String,
    /// The ways, and the stops in travel order, with their roles.
    members: Vec<(Object, String)>,
}

/// Turns from one way into another that are forbidden, or the only ones allowed.
struct Restriction {
    from: i64,
    via: i64,
    to: i64,
    only: bool,
    /// Whether this is about turning back.
    u_turn: bool,
}

enum Relation {
    Route(Route),
    Restriction(Restriction),
}

fn read_relation(
    tags: &HashMap<&str, &str>,
    members: impl Iterator<Item = (Object, String)>,
) -> Option<Relation> {
    let tag = |key: &str| tags.get(key).copied().unwrap_or_default();
    match tag("type") {
        "route" => {
            let kind = match tag("route") {
                "bus" | "trolleybus" => Kind::Road,
                "tram" => Kind::Tram,
                _ => return None,
            };
            Some(Relation::Route(Route {
                kind,
                line: line_name(tag("ref")),
                members: members.collect(),
            }))
        }
        "restriction" => {
            let exempt = tag("except")
                .split(';')
                .any(|who| matches!(who.trim(), "bus" | "psv"));
            let rule = ["restriction:bus", "restriction"]
                .iter()
                .map(|key| tag(key))
                .find(|rule| !rule.is_empty())?;
            let only = rule.starts_with("only_");
            if exempt || !(only || rule.starts_with("no_")) {
                return None;
            }
            let (mut from, mut via, mut to) = (None, None, None);
            for (object, role) in members {
                match (object, role.as_str()) {
                    (Object::Way(id), "from") => from = Some(id),
                    (Object::Node(id), "via") => via = Some(id),
                    (Object::Way(id), "to") => to = Some(id),
                    _ => {}
                }
            }
            Some(Relation::Restriction(Restriction {
                from: from?,
                via: via?,
                to: to?,
                only,
                u_turn: rule.ends_with("_u_turn"),
            }))
        }
        _ => None,
    }
}

pub type Cell = (i32, i32);

pub fn cell(p: Xy, size: f64) -> Cell {
    ((p[0] / size).floor() as i32, (p[1] / size).floor() as i32)
}

pub fn around((x, y): Cell) -> impl Iterator<Item = Cell> {
    (x - 1..=x + 1).flat_map(move |x| (y - 1..=y + 1).map(move |y| (x, y)))
}

/// The points along a line, close enough together for matching, and how many centimetres
/// they are from its start.
fn steps(line: &Line, plane: Plane) -> (Vec<(LatLon, Xy)>, Vec<i64>) {
    let (mut points, mut along) = (Vec::new(), Vec::new());
    for (pair, ends) in line.points.windows(2).zip(line.along.windows(2)) {
        let (a, b) = (plane.project(pair[0]), plane.project(pair[1]));
        let count = (distance(a, b) / STEP_M).ceil().max(1.0) as usize;
        for i in 0..count {
            let fraction = i as f64 / count as f64;
            let point = pair[0].towards(pair[1], fraction);
            points.push((point, plane.project(point)));
            along.push(ends[0] + ((ends[1] - ends[0]) as f64 * fraction) as i64);
        }
    }
    points.extend(line.points.last().map(|p| (*p, plane.project(*p))));
    along.extend(line.along.last());
    (points, along)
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
    /// Index of its way in the network.
    way: usize,
    /// Whether some turns at its end are forbidden.
    restricted: bool,
}

/// What the choice between two ways next to each other depends on.
struct Traits {
    minor: bool,
    buses_only: bool,
    roundabout: bool,
    one_way: bool,
    /// See `Way::pace`.
    pace: f64,
    /// Whether any route runs here.
    on_route: bool,
}

/// Where vehicles pass a stop.
#[derive(Default)]
struct Stop {
    /// Where the feed has it.
    point: LatLon,
    /// Where passengers wait.
    platform: Xy,
    /// Where vehicles stop on the road or track, if the map says so.
    on_road: Vec<Xy>,
    /// The directions in which they may drive there with the doors on the right side.
    headings: Vec<Xy>,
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
    ways: Vec<Traits>,
    /// The ways on the routes of each line.
    lines: HashMap<String, Vec<usize>>,
    /// Pairs of pieces that may not follow each other.
    forbidden: HashSet<(usize, usize)>,
    stops: Vec<Stop>,
}

impl Network {
    fn vertex(&mut self, point: LatLon, plane: Plane) -> usize {
        self.vertices.push((point, plane.project(point)));
        self.next.push(Vec::new());
        self.vertices.len() - 1
    }

    fn piece(&mut self, from: usize, to: usize, way: usize) {
        let (a, b) = (self.vertices[from].1, self.vertices[to].1);
        let (index, length) = (self.pieces.len(), distance(a, b));
        self.pieces.push(Piece {
            from,
            to,
            length,
            heading: [(b[0] - a[0]) / length, (b[1] - a[1]) / length],
            way,
            restricted: false,
        });
        self.next[from].push(index);
        let middle = [(a[0] + b[0]) / 2.0, (a[1] + b[1]) / 2.0];
        let cell = self.cell(middle);
        self.grid.entry(cell).or_default().push(index);
    }

    fn cell(&self, p: Xy) -> Cell {
        cell(p, self.reach + STEP_M)
    }

    fn new(kind: Kind, map: &Map, plane: Plane, stops: &[Place]) -> Self {
        let (reach, off) = kind.limits();
        let ways: Vec<&Way> = map.ways.iter().filter(|way| way.kind == kind).collect();
        let numbers: HashMap<i64, usize> = ways.iter().map(|way| way.id).zip(0..).collect();
        let routes: Vec<&Route> = map.routes.iter().filter(|r| r.kind == kind).collect();
        let mut lines: HashMap<String, Vec<usize>> = HashMap::new();
        for route in &routes {
            let ways = route.members.iter().filter_map(|(object, _)| match object {
                Object::Way(id) => numbers.get(id).copied(),
                Object::Node(_) => None,
            });
            lines.entry(route.line.clone()).or_default().extend(ways);
        }
        let on_route: HashSet<usize> = lines.values().flatten().copied().collect();
        let mut network = Self {
            kind,
            reach,
            off,
            vertices: Vec::new(),
            pieces: Vec::new(),
            next: Vec::new(),
            grid: HashMap::new(),
            ways: ways
                .iter()
                .enumerate()
                .map(|(number, way)| Traits {
                    minor: way.minor,
                    buses_only: way.buses_only,
                    roundabout: way.roundabout,
                    one_way: way.forward != way.backward,
                    pace: way.pace,
                    on_route: on_route.contains(&number),
                })
                .collect(),
            lines,
            forbidden: HashSet::new(),
            stops: Vec::new(),
        };
        let mut known: HashMap<i64, usize> = HashMap::new();
        for (number, way) in ways.iter().enumerate() {
            for pair in way.nodes.windows(2) {
                let ends = [0, 1].map(|end| map.nodes.get(&pair[end]));
                let [Some(a), Some(b)] = ends else {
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
                        network.piece(ends[0], ends[1], number);
                    }
                    if way.backward {
                        network.piece(ends[1], ends[0], number);
                    }
                    ends[0] = ends[1];
                }
            }
        }
        network.forbid(&map.restrictions, &known, &numbers);
        network.stops = find_stops(map, &routes, stops, &known, &network.vertices, plane);
        network.find_headings();
        network
    }

    /// Note which turns are forbidden.
    fn forbid(
        &mut self,
        restrictions: &[Restriction],
        vertices: &HashMap<i64, usize>,
        ways: &HashMap<i64, usize>,
    ) {
        let mut arriving: HashMap<usize, Vec<usize>> = HashMap::new();
        let via: HashSet<usize> = restrictions
            .iter()
            .filter_map(|r| vertices.get(&r.via).copied())
            .collect();
        for (index, piece) in self.pieces.iter().enumerate() {
            if via.contains(&piece.to) {
                arriving.entry(piece.to).or_default().push(index);
            }
        }
        for Restriction {
            from,
            via,
            to,
            only,
            u_turn,
        } in restrictions
        {
            let same_way = from == to;
            let (Some(from), Some(via), Some(to)) =
                (ways.get(from), vertices.get(via), ways.get(to))
            else {
                continue;
            };
            for before in arriving.get(via).into_iter().flatten() {
                if self.pieces[*before].way != *from {
                    continue;
                }
                for next in &self.next[*via] {
                    let (arriving, leaving) = (&self.pieces[*before], &self.pieces[*next]);
                    // Within one way, going on and turning back both lead into it.
                    let turns_back = leaving.to == arriving.from;
                    let named = leaving.way == *to && (!same_way || turns_back == *u_turn);
                    if named != *only {
                        self.forbidden.insert((*before, *next));
                        self.pieces[*before].restricted = true;
                    }
                }
            }
        }
    }

    fn find_headings(&mut self) {
        let mut stops = std::mem::take(&mut self.stops);
        stops.par_iter_mut().for_each(|stop| {
            for p in &stop.on_road {
                let here = around(self.cell(*p)).filter_map(|cell| self.grid.get(&cell));
                let headings = here
                    .flatten()
                    .filter(|piece| self.nearest(*p, **piece).0 < 0.1)
                    .filter(|piece| !self.on_the_left(stop.platform, **piece))
                    .map(|piece| self.pieces[*piece].heading);
                stop.headings.extend(headings);
            }
        });
        self.stops = stops;
    }

    pub fn is_empty(&self) -> bool {
        self.pieces.is_empty()
    }

    /// Whether a stop is known to be served only in about the opposite of a direction.
    pub fn is_against(&self, stop: usize, heading: Xy) -> bool {
        let headings = &self.stops[stop].headings;
        let length = heading[0].hypot(heading[1]);
        !headings.is_empty()
            && headings
                .iter()
                .all(|[x, y]| x * heading[0] + y * heading[1] < AGAINST * length)
    }

    /// The place where a stop should be looked for along a line.
    pub fn stop(&self, stop: usize) -> Xy {
        let Stop {
            platform, on_road, ..
        } = &self.stops[stop];
        *on_road.first().unwrap_or(platform)
    }

    /// Whether the map says where on the road or track vehicles stop.
    pub fn is_exact(&self, stop: usize) -> bool {
        !self.stops[stop].on_road.is_empty()
    }

    /// The ways on the routes of the lines with these names, if there are any.
    fn own_ways(&self, names: &[&str]) -> Option<Vec<bool>> {
        let mut own = vec![false; self.ways.len()];
        let routes = names
            .iter()
            .filter_map(|name| self.lines.get(&line_name(name)));
        let mut found = false;
        for way in routes.flatten() {
            own[*way] = true;
            found = true;
        }
        found.then_some(own)
    }

    /// How unlikely it is that a line runs on a way, in squared metres. `own` says whether the
    /// way is on a route of the line, if it has any.
    fn unlikely(&self, way: usize, own: Option<bool>) -> f64 {
        let mut cost = match own {
            Some(true) => return 0.0,
            Some(false) => OTHER_LINE_M * OTHER_LINE_M,
            None => 0.0,
        };
        let way = &self.ways[way];
        if !way.on_route && !way.buses_only {
            cost += NO_ROUTE_M * NO_ROUTE_M;
            if way.minor {
                cost += MINOR_M * MINOR_M;
            }
        }
        cost
    }

    /// The pieces within reach of a point, sorted by piece, and how badly they fit there:
    /// the squared distance, plus something for ways where the line is unlikely to run.
    fn near(&self, p: Xy, own: Option<&Vec<bool>>) -> Vec<Fit> {
        let mut found: Vec<Fit> = around(self.cell(p))
            .filter_map(|cell| self.grid.get(&cell))
            .flatten()
            .map(|piece| (*piece, self.nearest(p, *piece)))
            .filter(|(_, (gap, _))| *gap <= self.reach)
            .map(|(piece, (gap, t))| {
                let way = self.pieces[piece].way;
                let own = own.map(|own| own[way]);
                // The line is known to run on its own route, even if the shape is far off. And
                // shapes cut through roundabouts or go around them the wrong way.
                let gap = if self.ways[way].roundabout || own == Some(true) {
                    gap.min(self.off)
                } else {
                    gap
                };
                Fit {
                    piece,
                    misfit: gap * gap + self.unlikely(way, own),
                    at: t * self.pieces[piece].length,
                }
            })
            .collect();
        found.sort_unstable_by_key(|fit| fit.piece);
        found
    }

    /// Whether a point is on the left of a piece, where vehicles have no doors.
    fn on_the_left(&self, p: Xy, piece: usize) -> bool {
        let Piece { from, heading, .. } = self.pieces[piece];
        let from = self.vertices[from].1;
        heading[0] * (p[1] - from[1]) - heading[1] * (p[0] - from[0]) > SIDE_SLACK_M
    }

    /// What it costs to pass a stop on each of these pieces, and on none of them.
    fn stop_costs(&self, stop: usize, on: &[State]) -> (Vec<f64>, f64) {
        let Stop {
            platform, on_road, ..
        } = &self.stops[stop];
        let side = |piece: usize| {
            if self.on_the_left(*platform, piece) {
                WRONG_SIDE_M
            } else {
                0.0
            }
        };
        let square = |gap: f64| gap.min(STOP_REACH_M).powi(2);
        if !on_road.is_empty() {
            let cost = |state: &State| {
                let gaps = on_road.iter().map(|p| self.nearest(*p, state.piece).0);
                let gap = gaps.fold(f64::INFINITY, f64::min);
                STOP_M * (square(gap) + side(state.piece).powi(2))
            };
            return (on.iter().map(cost).collect(), STOP_M * square(f64::MAX));
        }
        // The next best guess is the closest road, unless nothing but the stop speaks for it.
        let gaps: Vec<f64> = on
            .iter()
            .map(|state| {
                let way = &self.ways[self.pieces[state.piece].way];
                let minor = way.minor && !way.on_route;
                let doubt = if minor { MINOR_M } else { 0.0 };
                self.nearest(*platform, state.piece).0 + side(state.piece) + doubt
            })
            .collect();
        let least = gaps.iter().copied().fold(f64::INFINITY, f64::min);
        let costs = gaps.iter().map(|gap| PLATFORM_M * square(gap - least));
        (costs.collect(), 0.0)
    }

    /// Distance to a piece, and the fraction of the piece that is closest.
    fn nearest(&self, p: Xy, piece: usize) -> (f64, f64) {
        let Piece { from, to, .. } = self.pieces[piece];
        nearest(p, self.vertices[from].1, self.vertices[to].1, 0.0)
    }

    /// The point after this fraction of a piece.
    fn point(&self, piece: usize, fraction: f64) -> LatLon {
        let Piece { from, to, .. } = self.pieces[piece];
        self.vertices[from].0.towards(self.vertices[to].0, fraction)
    }

    /// How far a path that ends on this piece is from the end that it should have, and after
    /// which fraction of the piece it ends. This should be where the line ends or where the vehicle stops for the
    /// last time (or first, at the other end), if the map says where that is.
    fn end(&self, piece: usize, line_end: Xy, stops: Option<&Vec<usize>>) -> (f64, f64) {
        let stops = stops
            .into_iter()
            .flatten()
            .flat_map(|stop| &self.stops[*stop].on_road);
        let mut end = line_end;
        for stop in stops {
            if self.nearest(*stop, piece).0 < self.nearest(end, piece).0 {
                end = *stop;
            }
        }
        self.nearest(end, piece)
    }

    /// What it costs if an end of the path is this far from where it should be.
    fn end_cost(&self, gap: f64) -> f64 {
        2.0 * gap * gap * ENDS_M
    }

    /// The path through the network that stays closest to a line. `calls` are the stops along
    /// the line, with their distance from its start in centimetres, and `names` are the names
    /// of the lines that run there.
    pub fn follow(
        &self,
        line: &Line,
        calls: &[(usize, i64)],
        names: &[&str],
        plane: Plane,
    ) -> Followed {
        let (steps, along) = steps(line, plane);
        let mut stops: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for (stop, at) in calls {
            let after = along.partition_point(|a| a < at).min(along.len() - 1);
            let before = after.saturating_sub(1);
            let step = if at - along[before] < along[after] - at {
                before
            } else {
                after
            };
            stops.entry(step).or_default().push(*stop);
        }
        let own = self.own_ways(names);
        let layers = self.search(&steps, &stops, own.as_ref());
        let mut path = self.trace(&steps, &layers, &stops);
        if let Some(own) = &own {
            let is_short = |part: &[_]| length(part, &steps) <= AROUND_GAP_M;
            self.close_gaps(&mut path, &steps, &stops, &|way| own[way], is_short);
        }
        // Routes of other lines only help where the shape shows no road that is still there.
        let on_route = |way: usize| self.ways[way].on_route;
        let may_replace = |part: &[_]| {
            length(part, &steps) <= AROUND_GAP_OTHERS_M && !self.is_against_traffic(part, &steps)
        };
        self.close_gaps(&mut path, &steps, &stops, &on_route, may_replace);
        self.collect(&steps, path, &stops)
    }

    /// For every step along the line, the cheapest way to be on each piece near it. Every
    /// metre along the line and every metre along the network costs what `near` says about
    /// the two. Off the network, both are the same metre.
    fn search(
        &self,
        steps: &[(LatLon, Xy)],
        stops: &BTreeMap<usize, Vec<usize>>,
        own: Option<&Vec<bool>>,
    ) -> Vec<Layer> {
        let length_cost = LENGTH_M * LENGTH_M;
        let off_cost = 2.0 * self.off * self.off;
        let switch_cost = off_cost * SWITCH_M;
        let skipped_cost = SKIPPED_M * SKIPPED_M;
        let u_turn_cost = off_cost * U_TURN_M;
        let turns_back = match self.kind {
            Kind::Road => turns_back(steps),
            Kind::Tram => vec![false; steps.len()],
        };
        let mut layers: Vec<Layer> = Vec::with_capacity(steps.len());
        let mut open = BinaryHeap::new();
        for (i, (_, here)) in steps.iter().enumerate() {
            let near = self.near(*here, own);
            let mut on: Vec<State> = near
                .iter()
                .map(|Fit { piece, misfit, at }| State {
                    piece: *piece,
                    misfit: *misfit,
                    at: *at,
                    cost: f64::INFINITY,
                    from: From::Off,
                })
                .collect();
            let find = |on: &[State], piece: usize| on.binary_search_by_key(&piece, |s| s.piece);
            // What it costs to enter a piece from the one before it.
            let enter = |before_index: usize, state: &State| {
                let before = &self.pieces[before_index];
                let piece = &self.pieces[state.piece];
                let ([ax, ay], [bx, by]) = (before.heading, piece.heading);
                let cosine = ax * bx + ay * by;
                let mut turn = (1.0 - cosine) * CORNER_M * off_cost;
                if cosine < SHARP && !turns_back[i] {
                    turn += u_turn_cost;
                }
                if before.restricted && self.forbidden.contains(&(before_index, state.piece)) {
                    turn += FORBIDDEN_M * off_cost;
                }
                turn + (state.misfit + length_cost) * piece.length
            };
            let mut off;
            if let Some(last) = layers.last() {
                let walked = distance(steps[i - 1].1, *here);
                let best =
                    (0..last.on.len()).min_by(|a, b| last.on[*a].cost.total_cmp(&last.on[*b].cost));
                let leave = best.map(|b| (last.on[b].cost + switch_cost, From::Before(b)));
                off = [Some((last.off.0, From::Off)), leave]
                    .into_iter()
                    .flatten()
                    .min_by(|a, b| a.0.total_cmp(&b.0))
                    .map(|(cost, from)| (cost + (off_cost + length_cost) * walked, from))
                    .unwrap_or((f64::INFINITY, From::Off));
                for state in &mut on {
                    state.cost = last.off.0 + switch_cost + state.misfit * walked;
                }
                for (b, before) in last.on.iter().enumerate() {
                    if let Ok(same) = find(&on, before.piece) {
                        let progress = (on[same].at - before.at).clamp(0.0, walked);
                        let skipped = skipped_cost * (walked - progress);
                        let cost = before.cost + on[same].misfit * walked + skipped;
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
                off = (self.end_cost(self.off), From::Off);
                for state in &mut on {
                    let (gap, _) = self.end(state.piece, *here, stops.values().next());
                    state.cost = self.end_cost(gap);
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
            for stop in stops.get(&i).into_iter().flatten() {
                let (costs, off_cost) = self.stop_costs(*stop, &on);
                for (state, cost) in on.iter_mut().zip(costs) {
                    state.cost += cost;
                }
                off.0 += off_cost;
            }
            layers.push(Layer { on, off });
        }
        layers
    }

    /// Walk back through the layers to find the path.
    fn trace(
        &self,
        steps: &[(LatLon, Xy)],
        layers: &[Layer],
        stops: &BTreeMap<usize, Vec<usize>>,
    ) -> Driven {
        let last = &layers[layers.len() - 1];
        let line_end = steps[layers.len() - 1].1;
        let last_stops = stops.values().next_back();
        let cost = |s: &usize| {
            let state = &last.on[*s];
            state.cost + self.end_cost(self.end(state.piece, line_end, last_stops).0)
        };
        let mut at = (0..last.on.len())
            .min_by(|a, b| cost(a).total_cmp(&cost(b)))
            .filter(|best| cost(best) <= last.off.0 + self.end_cost(self.off));
        let mut path = Driven::new();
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
        path
    }

    /// Where the path leaves the network although a route goes on, use the ways of the route.
    /// Shapes can show a road that is gone, such as the one that a roundabout has replaced. The
    /// roads that are there now can be too far from the shape for the search to find them.
    /// `may_replace` says which parts of the path can be replaced.
    fn close_gaps(
        &self,
        path: &mut Driven,
        steps: &[(LatLon, Xy)],
        stops: &BTreeMap<usize, Vec<usize>>,
        route: &impl Fn(usize) -> bool,
        may_replace: impl Fn(&[(usize, Option<usize>)]) -> bool,
    ) {
        let on_route = |(_, piece): &(usize, Option<usize>)| {
            piece.is_some_and(|piece| route(self.pieces[piece].way))
        };
        let mut from = 0;
        while let Some(gap) = path[from..].iter().position(|(_, piece)| piece.is_none()) {
            let gap = from + gap;
            let Some(after) = path[gap..].iter().position(on_route) else {
                return;
            };
            let after = gap + after;
            from = after;
            // A gap at the start of the path has nothing before it.
            let Some(before) = path[..gap].iter().rposition(on_route) else {
                continue;
            };
            let part = &path[before..=after];
            if !may_replace(part) {
                continue;
            }
            if let Some(way) = self.along_route(part, steps, stops, route) {
                from = before + way.len() - 1;
                path.splice(before..=after, way);
            }
        }
    }

    /// The way along a route from the first to the last piece of a part of the path, if there
    /// is one that can replace this part.
    fn along_route(
        &self,
        part: &[(usize, Option<usize>)],
        steps: &[(LatLon, Xy)],
        stops: &BTreeMap<usize, Vec<usize>>,
        route: &impl Fn(usize) -> bool,
    ) -> Option<Driven> {
        let [(first, Some(start)), .., (last, Some(end))] = *part else {
            return None;
        };
        let replaced = length(part, steps);
        let way = self.shortest(start, end, route, replaced + LONGER_M)?;
        // Metres from the start of the way to the end of each piece.
        let along = way.iter().scan(0.0, |along, piece| {
            *along += self.pieces[*piece].length;
            Some(*along)
        });
        let along: Vec<f64> = along.collect();
        let goal = way.len() - 1;
        if along[goal] < SHORTER * replaced {
            return None;
        }
        // The steps with stops, and the last one, with the index of the piece that is there.
        let mut fixed = Vec::new();
        let mut from = 0;
        for (step, stops) in stops.range(first..last) {
            let gap = |index: &usize| {
                let gaps = stops.iter().map(|stop| self.beside(*stop, way[*index]));
                gaps.fold(0.0, f64::max)
            };
            from = (from..=goal).min_by(|a, b| gap(a).total_cmp(&gap(b)))?;
            if gap(&from) > 1.0 {
                return None;
            }
            fixed.push((*step, from));
        }
        fixed.push((last, goal));
        // Spread the other pieces evenly between them, so that every step has at least one.
        let mut path = vec![(first, Some(way[0]))];
        let (mut step, mut index) = (first, 0);
        for (to_step, to_index) in fixed {
            let (before, length) = (along[index], along[to_index] - along[index]);
            let steps = (to_step - step) as f64;
            for next in index + 1..=to_index {
                let at = step + ((along[next] - before) / length * steps).ceil() as usize;
                fill(&mut path, at.min(to_step).saturating_sub(1));
                path.push((at.min(to_step), Some(way[next])));
            }
            fill(&mut path, to_step);
            (step, index) = (to_step, to_index);
        }
        Some(path)
    }

    /// Whether a part of the path is off the network because the line runs along a one-way road of
    /// some route in the wrong direction. Then the road is there, and the line is probably right:
    /// for example, roadworks can put both directions on one side of a street.
    fn is_against_traffic(&self, part: &[(usize, Option<usize>)], steps: &[(LatLon, Xy)]) -> bool {
        let off = part.iter().filter(|(_, piece)| piece.is_none());
        let (mut all, mut against) = (0, 0);
        for (step, _) in off {
            let here = steps[*step].1;
            let (from, to) = (steps[step - 1].1, steps[step + 1].1);
            let [x, y] = [to[0] - from[0], to[1] - from[1]];
            let opposite = |piece: &&usize| {
                let Piece { heading, way, .. } = &self.pieces[**piece];
                let way = &self.ways[*way];
                way.on_route
                    && way.one_way
                    && heading[0] * x + heading[1] * y < -0.9 * x.hypot(y)
                    && self.nearest(here, **piece).0 <= AGAINST_M
            };
            let cells = around(self.cell(here)).filter_map(|cell| self.grid.get(&cell));
            all += 1;
            against += usize::from(cells.flatten().any(|piece| opposite(&piece)));
        }
        2 * against > all
    }

    /// How far a stop is from a piece, as a share of what is still at the stop.
    fn beside(&self, stop: usize, piece: usize) -> f64 {
        let Stop {
            platform, on_road, ..
        } = &self.stops[stop];
        if on_road.is_empty() {
            return self.nearest(*platform, piece).0 / STOP_REACH_M;
        }
        let gaps = on_road.iter().map(|p| self.nearest(*p, piece).0);
        gaps.fold(f64::INFINITY, f64::min) / ON_ROAD_M
    }

    /// The shortest way from one piece to another along a route, with both of them. It does not
    /// turn back and has no forbidden turns.
    fn shortest(
        &self,
        start: usize,
        end: usize,
        route: &impl Fn(usize) -> bool,
        limit: f64,
    ) -> Option<Vec<usize>> {
        let mut found: HashMap<usize, (f64, usize)> = HashMap::from([(start, (0.0, start))]);
        let mut open = BinaryHeap::from([Open(0.0, start)]);
        while let Some(Open(walked, piece)) = open.pop() {
            if piece == end && walked > 0.0 {
                break;
            }
            if walked > found[&piece].0 {
                continue;
            }
            let Piece { to, heading, .. } = &self.pieces[piece];
            for next in &self.next[*to] {
                let Piece {
                    length,
                    heading: [x, y],
                    way,
                    ..
                } = &self.pieces[*next];
                let walked = walked + length;
                if route(*way)
                    && walked <= limit
                    && heading[0] * x + heading[1] * y >= SHARP
                    && !self.forbidden.contains(&(piece, *next))
                    && found.get(next).is_none_or(|(known, _)| walked < *known)
                {
                    found.insert(*next, (walked, piece));
                    open.push(Open(walked, *next));
                }
            }
        }
        let mut way = vec![end];
        while way[way.len() - 1] != start {
            way.push(found.get(&way[way.len() - 1])?.1);
        }
        way.reverse();
        Some(way)
    }

    /// Collect the points of the path, and count what it covers.
    fn collect(
        &self,
        steps: &[(LatLon, Xy)],
        path: Driven,
        stops: &BTreeMap<usize, Vec<usize>>,
    ) -> Followed {
        let line_end = steps[steps.len() - 1].1;
        let last_stops = stops.values().next_back();
        let mut followed = Followed::default();
        // The last piece of a step is the one that has to fit to the stops there.
        let last_pieces: HashMap<usize, Option<usize>> = path.iter().copied().collect();
        for (step, stops) in stops {
            for stop in stops.iter().filter(|stop| self.is_exact(**stop)) {
                let near = |p: &Xy| {
                    last_pieces[step].is_some_and(|piece| self.nearest(*p, piece).0 <= ON_ROAD_M)
                };
                followed.exact_stops += 1;
                if !self.stops[*stop].on_road.iter().any(near) {
                    followed.missed_stops += 1;
                }
            }
        }
        // The step before, its piece, and after which fraction of the piece the path entered it.
        // The path never goes back from there, even if the line does.
        let mut before: Option<(usize, usize, f64)> = None;
        for (i, piece) in path {
            let (point, here) = steps[i];
            let mut entered = 0.0;
            match (before, piece) {
                (None, Some(piece)) => {
                    entered = if i == 0 {
                        self.end(piece, here, stops.values().next()).1
                    } else {
                        self.nearest(here, piece).1
                    };
                    followed.points.push(self.point(piece, entered));
                }
                (Some((_, old, _)), Some(new)) if old != new => {
                    let from = self.pieces[new].from;
                    followed.points.push(self.vertices[from].0);
                }
                (Some((.., same)), Some(_)) => entered = same,
                (Some((i, old, entered)), None) => {
                    let left = self.nearest(steps[i].1, old).1.max(entered);
                    followed.points.push(self.point(old, left));
                    followed.points.push(point);
                }
                (None, None) => followed.points.push(point),
            }
            if before.is_none_or(|(old, ..)| old != i) && i > 0 {
                let walked = distance(steps[i - 1].1, here);
                match piece {
                    Some(_) => followed.on_m += walked,
                    None => followed.off_m += walked,
                }
            }
            before = piece.map(|piece| (i, piece, entered));
        }
        if let Some((_, piece, entered)) = before {
            let left = self.end(piece, line_end, last_stops).1.max(entered);
            followed.points.push(self.point(piece, left));
        }
        followed
    }
}

/// Pairs of a step along the line and the piece that the path is on, or none if it is off the
/// network. Every step has at least one.
type Driven = Vec<(usize, Option<usize>)>;

/// How long the line is from the first to the last step of a part of the path.
fn length(part: &[(usize, Option<usize>)], steps: &[(LatLon, Xy)]) -> f64 {
    let steps = &steps[part[0].0..=part[part.len() - 1].0];
    let pairs = steps.windows(2);
    pairs.map(|pair| distance(pair[0].1, pair[1].1)).sum()
}

/// Stay on the last piece of the path up to a step.
fn fill(path: &mut Driven, step: usize) {
    while let Some((before, piece)) = path.last().copied().filter(|(at, _)| *at < step) {
        path.push((before + 1, piece));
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
    /// Stops whose place on the road or track is in the map.
    pub exact_stops: usize,
    /// Those of them that the path does not pass there.
    pub missed_stops: usize,
}

/// What the map has for a stop, found by the same tag.
#[derive(Default)]
struct Marked {
    on_road: Vec<Xy>,
    platforms: Vec<(Object, Xy)>,
}

/// Find the stops of the feed in the map. A platform and the place on the road next to it are
/// connected by the routes, which list the two after each other.
///
/// `gtfs:stop_id` is the most important tag, and the tags with codes follow in their order.
/// For a stop or platform in the map, the first tag that names a stop of the feed near it
/// counts. For a stop of the feed, what was found by a less important tag is only used if
/// there is nothing better.
fn find_stops(
    map: &Map,
    routes: &[&Route],
    stops: &[Place],
    known: &HashMap<i64, usize>,
    vertices: &[(LatLon, Xy)],
    plane: Plane,
) -> Vec<Stop> {
    let mut found: Vec<Stop> = stops
        .iter()
        .map(|stop| Stop {
            point: stop.point,
            platform: plane.project(stop.point),
            ..Stop::default()
        })
        .collect();
    let numbers: HashMap<&str, usize> = stops.iter().map(|stop| stop.id).zip(0..).collect();
    // A code that several stops share does not tell which of them it is.
    let mut codes: HashMap<&str, Option<usize>> = HashMap::new();
    for (stop, number) in stops.iter().zip(0..) {
        codes
            .entry(stop.code)
            .and_modify(|known| *known = None)
            .or_insert(Some(number));
    }
    codes.remove("");
    let mut marked: BTreeMap<usize, BTreeMap<usize, Marked>> = BTreeMap::new();
    for marker in &map.markers {
        let outline = match marker.object {
            Object::Node(id) => vec![id],
            Object::Way(_) => marker.outline.clone(),
        };
        let points: Vec<Xy> = outline
            .iter()
            .filter_map(|id| map.nodes.get(id))
            .map(|point| plane.project(*point))
            .collect();
        if points.is_empty() {
            continue;
        }
        let sum = points
            .iter()
            .fold([0.0; 2], |s, p| [s[0] + p[0], s[1] + p[1]]);
        let middle = sum.map(|s| s / points.len() as f64);
        let is_near =
            |stop: &usize| distance(middle, plane.project(stops[*stop].point)) <= SAME_STOP_M;
        let by_id = |id: &String| numbers.get(id.as_str()).copied();
        let by_code = |code: &String| *codes.get(code.as_str())?;
        let meant = iter::once(marker.ids.iter().filter_map(by_id).collect())
            .chain(
                marker
                    .codes
                    .iter()
                    .map(|tag| tag.iter().filter_map(by_code).collect()),
            )
            .map(|stops: BTreeSet<usize>| stops.into_iter().filter(is_near).collect())
            .enumerate()
            .find(|(_, stops): &(usize, Vec<usize>)| !stops.is_empty());
        let Some((tag, meant)) = meant else {
            continue;
        };
        for stop in meant {
            let marked = marked.entry(stop).or_default().entry(tag).or_default();
            if !marker.on_road {
                marked.platforms.push((marker.object, middle));
            } else if let Object::Node(id) = marker.object
                && known.contains_key(&id)
            {
                marked.on_road.push(middle);
            }
        }
    }
    let on_road: HashSet<i64> = map
        .markers
        .iter()
        .filter(|marker| marker.on_road)
        .filter_map(|marker| match marker.object {
            Object::Node(id) if known.contains_key(&id) => Some(id),
            _ => None,
        })
        .collect();
    let mut pairs: HashMap<Object, BTreeMap<i64, usize>> = HashMap::new();
    for route in routes {
        for pair in route.members.windows(2) {
            if let [(Object::Node(stop), _), (platform, role)] = pair
                && role.starts_with("platform")
                && on_road.contains(stop)
            {
                *pairs
                    .entry(*platform)
                    .or_default()
                    .entry(*stop)
                    .or_default() += 1;
            }
        }
    }
    let on_road = |marked: Marked| {
        if !marked.on_road.is_empty() {
            return marked.on_road;
        }
        let mut votes: BTreeMap<i64, usize> = BTreeMap::new();
        for (object, middle) in &marked.platforms {
            for (node, count) in pairs.get(object).into_iter().flatten() {
                if distance(vertices[known[node]].1, *middle) <= PLATFORM_ROAD_M {
                    *votes.entry(*node).or_default() += count;
                }
            }
        }
        // The one that most routes agree on; `max_by_key` alone would take the last of equals.
        let best = votes.into_iter().rev().max_by_key(|(_, count)| *count);
        Vec::from_iter(best.map(|(node, _)| vertices[known[&node]].1))
    };
    for (stop, by_tag) in marked {
        if let Some((_, middle)) = by_tag.values().flat_map(|marked| &marked.platforms).next() {
            found[stop].platform = *middle;
        }
        let mut places = by_tag.into_values().map(on_road);
        found[stop].on_road = places.find(|places| !places.is_empty()).unwrap_or_default();
    }
    found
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

/// How well a piece fits to a point of the line.
struct Fit {
    piece: usize,
    /// In squared metres, see `Network::near`.
    misfit: f64,
    /// Metres from the start of the piece to the place closest to the point.
    at: f64,
}

struct State {
    piece: usize,
    misfit: f64,
    at: f64,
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
pub struct Open(pub f64, pub usize);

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

/// What is read from an extract.
#[derive(Default)]
struct Map {
    nodes: HashMap<i64, LatLon>,
    ways: Vec<Way>,
    markers: Vec<Marker>,
    routes: Vec<Route>,
    restrictions: Vec<Restriction>,
}

impl Map {
    /// Blocks are read in any order, so sort everything whose order could matter.
    fn sort(&mut self) {
        self.ways.sort_unstable_by_key(|way| (way.id, way.kind));
        self.markers.sort_unstable_by_key(|marker| marker.object);
    }
}

/// The parts of a `Map` that were found in some elements.
#[derive(Default)]
struct Found {
    nodes: Vec<(i64, LatLon)>,
    ways: Vec<Way>,
    markers: Vec<Marker>,
    relations: Vec<Relation>,
}

/// Read a `.osm.pbf` file: the nodes that are wanted, and all roads, tracks, stops and routes.
fn read(
    path: &Path,
    code_tags: &[String],
    wanted: impl Fn(i64, LatLon) -> bool + Sync,
) -> Result<Found> {
    let node = |id: i64, lat: f64, lon: f64, tags: HashMap<&str, &str>| {
        let point = LatLon(lat, lon);
        if !wanted(id, point) {
            return Found::default();
        }
        Found {
            nodes: vec![(id, point)],
            markers: Vec::from_iter(read_marker(Object::Node(id), vec![], &tags, code_tags)),
            ..Found::default()
        }
    };
    let context = || format!("cannot read {}", path.display());
    ElementReader::from_path(path)
        .with_context(context)?
        .par_map_reduce(
            |element| match element {
                Element::Node(n) => node(n.id(), n.lat(), n.lon(), n.tags().collect()),
                Element::DenseNode(n) => node(n.id(), n.lat(), n.lon(), n.tags().collect()),
                Element::Way(way) => {
                    let (id, tags) = (way.id(), way.tags().collect());
                    let marker = read_marker(Object::Way(id), vec![], &tags, code_tags);
                    let nodes: Vec<i64> = way.refs().collect();
                    Found {
                        ways: read_way(id, &nodes, &tags),
                        markers: Vec::from_iter(marker.map(|marker| Marker {
                            outline: nodes,
                            ..marker
                        })),
                        ..Found::default()
                    }
                }
                Element::Relation(relation) => {
                    let members = relation.members().filter_map(|member| {
                        let object = match member.member_type {
                            RelMemberType::Node => Object::Node(member.member_id),
                            RelMemberType::Way => Object::Way(member.member_id),
                            RelMemberType::Relation => return None,
                        };
                        Some((object, member.role().unwrap_or_default().to_owned()))
                    });
                    let relation = read_relation(&relation.tags().collect(), members);
                    Found {
                        relations: Vec::from_iter(relation),
                        ..Found::default()
                    }
                }
            },
            Found::default,
            |mut all, more| {
                all.nodes.extend(more.nodes);
                all.ways.extend(more.ways);
                all.markers.extend(more.markers);
                all.relations.extend(more.relations);
                all
            },
        )
        .with_context(context)
}

/// The cells in which a bus may drive from one stop to the next.
fn cells_between(a: Xy, b: Xy) -> impl Iterator<Item = Cell> {
    let reach = BETWEEN_M + BETWEEN * distance(a, b);
    let low = cell([0, 1].map(|i| a[i].min(b[i]) - reach), CELL_M);
    let high = cell([0, 1].map(|i| a[i].max(b[i]) + reach), CELL_M);
    (low.0..=high.0)
        .flat_map(move |x| (low.1..=high.1).map(move |y| (x, y)))
        .filter(move |(x, y)| {
            let middle = [x, y].map(|i| (f64::from(*i) + 0.5) * CELL_M);
            nearest(middle, a, b, 0.0).0 <= reach
        })
}

/// Read the roads and tracks near the given lines from a `.osm.pbf` file, and find the stops
/// there. `hops` are pairs of stops that have to be connected without a line. `code_tags` are the tags that have their `stop_code`, the most important first.
pub fn load(
    path: &Path,
    plane: Plane,
    lines: &[&Line],
    hops: &BTreeSet<(usize, usize)>,
    stops: &[Place],
    code_tags: &[String],
) -> Result<HashMap<Kind, Network>> {
    let crossed: HashSet<Cell> = lines
        .par_iter()
        .flat_map_iter(|line| steps(line, plane).0)
        .map(|(_, p)| cell(p, CELL_M))
        .collect();
    let between = hops.iter().flat_map(|(from, to)| {
        let [a, b] = [from, to].map(|stop| plane.project(stops[*stop].point));
        cells_between(a, b)
    });
    let near: HashSet<Cell> = crossed
        .into_iter()
        .flat_map(around)
        .chain(between)
        .collect();
    let found = read(path, code_tags, |_, point| {
        near.contains(&cell(plane.project(point), CELL_M))
    })?;
    let mut map = Map {
        nodes: found.nodes.into_iter().collect(),
        ways: found.ways,
        markers: found.markers,
        ..Map::default()
    };
    if hops.is_empty() {
        // A shape can already avoid a closed road, so it does not have to be on the map.
        map.ways.retain(|way| !way.under_construction);
    }
    for relation in found.relations {
        match relation {
            Relation::Route(route) => map.routes.push(route),
            Relation::Restriction(restriction) => map.restrictions.push(restriction),
        }
    }
    map.sort();
    // On a long straight road the next node can be far away. If both are, the road is missed,
    // but only a trip that starts and ends between two nodes could use it.
    let far: HashSet<i64> = map
        .ways
        .iter()
        .flat_map(|way| way.nodes.windows(2))
        .filter_map(
            |ends| match [0, 1].map(|end| map.nodes.contains_key(&ends[end])) {
                [true, false] => Some(ends[1]),
                [false, true] => Some(ends[0]),
                _ => None,
            },
        )
        .collect();
    if !far.is_empty() {
        map.nodes
            .extend(read(path, code_tags, |id, _| far.contains(&id))?.nodes);
    }
    let networks: HashMap<Kind, Network> = [Kind::Road, Kind::Tram]
        .into_par_iter()
        .map(|kind| (kind, Network::new(kind, &map, plane, stops)))
        .collect();
    ensure!(
        lines.is_empty() || networks.values().any(|network| !network.is_empty()),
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
    pub fn at((x, y): (f64, f64)) -> LatLon {
        let origin = Plane::at(LAT).project(LatLon(LAT, 19.0));
        let step = Plane::at(LAT).project(LatLon(LAT + 1.0, 20.0));
        LatLon(
            LAT + y / (step[1] - origin[1]),
            19.0 + x / (step[0] - origin[0]),
        )
    }

    /// Ways are given by their tags and points; equal points are the same node.
    fn network(kind: Kind, ways: &[Drawn]) -> Network {
        network_with(kind, ways, |_| {}, &[])
    }

    /// The node at a point.
    pub fn node((x, y): (f64, f64)) -> i64 {
        (x * 10.0) as i64 * 1_000_000 + (y * 10.0) as i64
    }

    /// `add` can add stops, routes and restrictions. Ways are numbered from 1.
    pub fn network_with(
        kind: Kind,
        ways: &[Drawn],
        add: impl Fn(&mut Map),
        stops: &[(&'static str, (f64, f64))],
    ) -> Network {
        let mut nodes = HashMap::new();
        let ways: Vec<Way> = ways
            .iter()
            .zip(1..)
            .flat_map(|((tags, points), id)| {
                let points = points.iter().map(|point| {
                    nodes.insert(node(*point), at(*point));
                    node(*point)
                });
                let points: Vec<i64> = points.collect();
                read_way(id, &points, &tags.iter().copied().collect())
            })
            .collect();
        let mut map = Map {
            nodes,
            ways,
            ..Map::default()
        };
        add(&mut map);
        let place = |(id, p): &(&'static str, _)| Place {
            id,
            code: id,
            point: at(*p),
        };
        let stops: Vec<Place> = stops.iter().map(place).collect();
        Network::new(kind, &map, Plane::at(LAT), &stops)
    }

    /// The path in whole metres, without points in the middle of straight stretches.
    fn follow(network: &Network, shape: &[(f64, f64)]) -> (Vec<(i32, i32)>, f64) {
        follow_trip(network, shape, &[], &[])
    }

    /// The same for a trip of the lines `names` with stops at some metres along the shape.
    fn follow_trip(
        network: &Network,
        shape: &[(f64, f64)],
        calls: &[(usize, i64)],
        names: &[&str],
    ) -> (Vec<(i32, i32)>, f64) {
        let plane = Plane::at(LAT);
        let shape: Vec<LatLon> = shape.iter().map(|p| at(*p)).collect();
        let shape = Line::new(&shape, plane, 0.01).unwrap();
        let calls: Vec<(usize, i64)> = calls.iter().map(|(s, m)| (*s, m * 100)).collect();
        let followed = network.follow(&shape, &calls, names, plane);
        (whole_metres(&followed.points), followed.off_m.round())
    }

    /// A path in whole metres, without points in the middle of straight stretches.
    pub fn whole_metres(points: &[LatLon]) -> Vec<(i32, i32)> {
        let plane = Plane::at(LAT);
        let origin = plane.project(at((0.0, 0.0)));
        let line = Line::new(points, plane, 0.5).unwrap();
        let points = line.points.iter().map(|p| {
            let [x, y] = plane.project(*p);
            (
                (x - origin[0]).round() as i32,
                (y - origin[1]).round() as i32,
            )
        });
        points.collect()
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
        // The path leaves the network and joins it within a few steps of the gap.
        let kept = [(0, 0), (300, 0), (327, 5), (673, 5), (700, 0), (1000, 0)];
        assert_eq!(path, kept);
        assert_eq!(off, 356.0);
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

    const BUS_LANE: &[(&str, &str)] = &[
        ("highway", "service"),
        ("oneway", "yes"),
        ("access", "no"),
        ("bus", "yes"),
    ];

    fn platform(object: Object, id: &str) -> Marker {
        read_marker(object, vec![], &HashMap::from([("gtfs:stop_id", id)]), &[]).unwrap()
    }

    fn stop_position(point: (f64, f64)) -> Marker {
        let tags = HashMap::from([("public_transport", "stop_position")]);
        read_marker(Object::Node(node(point)), vec![], &tags, &[]).unwrap()
    }

    fn route(line: &str, members: &[(Object, &str)]) -> Route {
        let tags = HashMap::from([("type", "route"), ("route", "bus"), ("ref", line)]);
        let members = members.iter().map(|(o, role)| (*o, (*role).to_owned()));
        match read_relation(&tags, members) {
            Some(Relation::Route(route)) => route,
            _ => panic!("not a route"),
        }
    }

    /// A street, and a lane for buses 10 m to the south of it that runs past a stop.
    const PAST_A_STOP: [Drawn; 2] = [
        (
            ONE_WAY,
            &[(0.0, 0.0), (100.0, 0.0), (300.0, 0.0), (400.0, 0.0)],
        ),
        (
            BUS_LANE,
            &[
                (100.0, 0.0),
                (120.0, -10.0),
                (200.0, -10.0),
                (280.0, -10.0),
                (300.0, 0.0),
            ],
        ),
    ];

    fn lowest(path: &[(i32, i32)]) -> Option<i32> {
        path.iter().map(|(_, y)| *y).min()
    }

    #[test]
    fn only_stops_have_stop_codes() {
        let codes = |tags: &[(&str, &str)], code_tags: &[&str]| {
            let tags = tags.iter().copied().collect();
            let code_tags: Vec<String> = code_tags.iter().map(|tag| (*tag).to_owned()).collect();
            read_marker(Object::Way(1), vec![], &tags, &code_tags).map(|marker| marker.codes)
        };
        let platform = [("highway", "bus_stop"), ("ref", "10101; 10102")];
        let both = vec!["10101".to_owned(), "10102".to_owned()];
        assert_eq!(codes(&platform, &["ref"]), Some(vec![both.clone()]));
        assert_eq!(codes(&platform, &["code", "ref"]), Some(vec![vec![], both]));
        assert_eq!(codes(&platform, &["code"]), None);
        assert_eq!(codes(&platform, &[]), None);
        assert_eq!(codes(&[("highway", "trunk"), ("ref", "5")], &["ref"]), None);
    }

    #[test]
    fn the_first_tag_with_a_stop_nearby_counts() {
        // Stops 7 and 8 are next to each other on the same street, and 9 is far away.
        let stops = [
            ("7", (100.0, 2.0)),
            ("8", (150.0, 2.0)),
            ("9", (900.0, 2.0)),
        ];
        let street: [Drawn; 1] = [(
            &[("highway", "tertiary")],
            &[
                (0.0, 0.0),
                (100.0, 0.0),
                (120.0, 0.0),
                (150.0, 0.0),
                (1000.0, 0.0),
            ],
        )];
        let tags = ["first", "second"].map(str::to_owned);
        // Whether 7, 8 and 9 have a place on the road, and the metres east of 7 if it has one.
        let places = |positions: &[(f64, &[(&str, &str)])]| {
            let add = |map: &mut Map| {
                for (x, codes) in positions {
                    let mut all = HashMap::from([("public_transport", "stop_position")]);
                    all.extend(codes.iter().copied());
                    let object = Object::Node(node((*x, 0.0)));
                    map.markers.extend(read_marker(object, vec![], &all, &tags));
                }
            };
            let network = network_with(Kind::Road, &street, add, &stops);
            let origin = Plane::at(LAT).project(at((0.0, 0.0)));
            let east = |p: &Xy| (p[0] - origin[0]).round() as i32;
            let known = [0, 1, 2].map(|stop| network.is_exact(stop));
            let seven: Vec<i32> = network.stops[0].on_road.iter().map(east).collect();
            (known, seven)
        };

        // The second tag is used where the first is missing,
        let (known, seven) = places(&[(100.0, &[("first", "7")]), (150.0, &[("second", "8")])]);
        assert_eq!((known, seven), ([true, true, false], vec![100]));
        // or has a code that the feed does not have, or one of a stop somewhere else.
        for useless in ["1", "9", ""] {
            let (known, _) = places(&[(100.0, &[("first", useless), ("second", "7")])]);
            assert_eq!(known, [true, false, false], "{useless}");
        }
        // Otherwise the first decides what this is,
        let (known, _) = places(&[(120.0, &[("first", "7"), ("second", "8")])]);
        assert_eq!(known, [true, false, false]);
        // and which of two places is the right one, but `gtfs:stop_id` is better than both.
        let mut claims: Vec<(f64, &[(&str, &str)])> =
            vec![(100.0, &[("second", "7")]), (120.0, &[("first", "7")])];
        assert_eq!(places(&claims).1, [120]);
        claims.push((150.0, &[("gtfs:stop_id", "7"), ("first", "8")]));
        assert_eq!(places(&claims), ([true, false, false], vec![150]));
    }

    #[test]
    fn a_platform_by_a_better_tag_is_followed_to_the_road_first() {
        let street: [Drawn; 1] = [(
            &[("highway", "tertiary")],
            &[(0.0, 0.0), (100.0, 0.0), (120.0, 0.0), (300.0, 0.0)],
        )];
        let tags = ["first", "second"].map(str::to_owned);
        let sign = Object::Node(node((120.0, -4.0)));
        let on_road = |has_route: bool| {
            let add = |map: &mut Map| {
                map.nodes.insert(node((120.0, -4.0)), at((120.0, -4.0)));
                let platform = [("public_transport", "platform"), ("first", "7")].into();
                map.markers
                    .extend(read_marker(sign, vec![], &platform, &tags));
                let other = [("public_transport", "stop_position"), ("second", "7")].into();
                let object = Object::Node(node((100.0, 0.0)));
                map.markers
                    .extend(read_marker(object, vec![], &other, &tags));
                map.markers.push(stop_position((120.0, 0.0)));
                if has_route {
                    let stop = Object::Node(node((120.0, 0.0)));
                    map.routes
                        .push(route("1", &[(stop, "stop"), (sign, "platform")]));
                }
            };
            let network = network_with(Kind::Road, &street, add, &[("7", (110.0, -4.0))]);
            let origin = Plane::at(LAT).project(at((0.0, 0.0)));
            let east = |p: Xy| (p[0] - origin[0]).round() as i32;
            let stop = &network.stops[0];
            assert_eq!(east(stop.platform), 120);
            stop.on_road.iter().map(|p| east(*p)).collect::<Vec<_>>()
        };
        assert_eq!(on_road(true), [120]);
        // Without a route, only the less important tag tells where buses stop.
        assert_eq!(on_road(false), [100]);
    }

    #[test]
    fn a_stop_decides_between_two_roads_next_to_each_other() {
        let shape = [(20.0, 1.0), (380.0, 1.0)];
        let known = |map: &mut Map| {
            let (stop, sign) = ((200.0, -10.0), (200.0, -13.0));
            map.nodes.insert(node(sign), at(sign));
            map.markers.push(platform(Object::Node(node(sign)), "7"));
            map.markers.push(stop_position(stop));
            let members = [
                (Object::Node(node(stop)), "stop"),
                (Object::Node(node(sign)), "platform"),
            ];
            map.routes.push(route("1", &members));
        };
        // The feed has the stop on the other side of the street, but the map knows better.
        let wrong = [("7", (200.0, 6.0))];
        let streets = network_with(Kind::Road, &PAST_A_STOP, known, &wrong);
        assert!(streets.is_exact(0));
        let (path, off) = follow_trip(&streets, &shape, &[(0, 180)], &["1"]);
        assert_eq!((lowest(&path), off), (Some(-10), 0.0), "{path:?}");
        // Trips that do not stop there stay on the street.
        let (path, _) = follow_trip(&streets, &shape, &[], &["1"]);
        assert_eq!(lowest(&path), Some(0));

        // The ID belongs to something else if it is too far away.
        let elsewhere = [("7", (200.0, 130.0))];
        let streets = network_with(Kind::Road, &PAST_A_STOP, known, &elsewhere);
        assert!(!streets.is_exact(0));
        let (path, _) = follow_trip(&streets, &shape, &[(0, 180)], &["1"]);
        assert_eq!(lowest(&path), Some(0));
    }

    #[test]
    fn without_a_known_place_a_stop_is_served_from_the_nearest_road() {
        // The shape runs between the two roads.
        let shape = [(20.0, -4.0), (380.0, -4.0)];
        for (stop, expected) in [((200.0, -14.0), -10), ((200.0, 5.0), 0)] {
            let streets = network_with(Kind::Road, &PAST_A_STOP, |_| {}, &[("7", stop)]);
            let (path, _) = follow_trip(&streets, &shape, &[(0, 180)], &[]);
            assert_eq!(lowest(&path), Some(expected), "{stop:?}");
        }
    }

    #[test]
    fn a_stop_in_a_loop_is_reached_in_the_right_direction() {
        let (stop, sign) = ((100.0, 0.0), (100.0, 5.0));
        let lanes: [Drawn; 2] = [
            (STREET, &[(-200.0, 0.0), (0.0, 0.0)]),
            (
                BUS_LANE,
                &[
                    (0.0, 0.0),
                    (10.0, -20.0),
                    (200.0, -20.0),
                    (210.0, 0.0),
                    (100.0, 0.0),
                    (0.0, 0.0),
                ],
            ),
        ];
        let known = |map: &mut Map| {
            map.nodes.insert(node(sign), at(sign));
            map.markers.push(platform(Object::Node(node(sign)), "7"));
            map.markers.push(stop_position(stop));
            let members = [
                (Object::Node(node(stop)), "stop"),
                (Object::Node(node(sign)), "platform"),
                (Object::Way(1), ""),
                (Object::Way(2), ""),
            ];
            map.routes.push(route("1", &members));
        };
        let streets = network_with(Kind::Road, &lanes, known, &[("7", sign)]);
        assert!(streets.is_against(0, [1.0, 0.0]));
        assert!(!streets.is_against(0, [-1.0, 0.0]));
        // The shape runs the wrong way through the loop. It passes the stop after 290 m, but
        // the bus stops on the way back.
        let shape = [(-190.0, 0.0), (205.0, 0.0), (205.0, -30.0), (100.0, -30.0)];
        let (path, off) = follow_trip(&streets, &shape, &[(0, 530)], &["1"]);
        assert_eq!(off, 0.0, "{path:?}");
        assert_eq!(path.last(), Some(&(100, 0)), "{path:?}");
        assert!(path.contains(&(210, 0)), "{path:?}");

        // It does not matter that the shape goes on for a little.
        let longer = [&shape[..], &[(60.0, -30.0)]].concat();
        let trip = follow_trip(&streets, &longer, &[(0, 530)], &["1"]);
        assert_eq!(trip, (path, 0.0));
    }

    #[test]
    fn a_line_stays_on_its_own_route() {
        let ways: [Drawn; 2] = [
            (STREET, &[(0.0, 0.0), (400.0, 0.0)]),
            (STREET, &[(0.0, 14.0), (400.0, 14.0)]),
        ];
        let routes = |map: &mut Map| {
            map.routes.push(route("1", &[(Object::Way(1), "")]));
            map.routes.push(route("2 b", &[(Object::Way(2), "")]));
        };
        let streets = network_with(Kind::Road, &ways, routes, &[]);
        let height = |names: &[&str], y: f64| {
            let shape = [(20.0, y), (380.0, y)];
            follow_trip(&streets, &shape, &[], names).0[0].1
        };
        // The shape is a little closer to the other street.
        assert_eq!(height(&["1"], 8.0), 0);
        assert_eq!(height(&["2B"], 6.0), 14);
        assert_eq!(height(&["3"], 8.0), 14);
        // Routes can be out of date, so a clear shape still wins.
        assert_eq!(height(&["1"], 14.0), 14);
    }

    #[test]
    fn roads_on_a_route_or_for_buses_only_are_preferred() {
        let other: [(&[(&str, &str)], bool); 3] =
            [(STREET, false), (STREET, true), (BUS_LANE, false)];
        for (tags, on_route) in other {
            let ways: [Drawn; 2] = [
                (STREET, &[(0.0, 0.0), (400.0, 0.0)]),
                (tags, &[(0.0, 14.0), (400.0, 14.0)]),
            ];
            let routes = |map: &mut Map| {
                let ways = [(Object::Way(2), "")];
                map.routes.extend(on_route.then(|| route("9", &ways)));
            };
            let streets = network_with(Kind::Road, &ways, routes, &[]);
            // The shape is a little closer to the first street.
            let (path, _) = follow_trip(&streets, &[(20.0, 6.0), (380.0, 6.0)], &[], &["1"]);
            let expected = if on_route || tags == BUS_LANE { 14 } else { 0 };
            assert_eq!(path[0].1, expected, "{tags:?} {on_route}");
        }
    }

    #[test]
    fn a_stop_belongs_to_the_road_that_has_it_on_the_right() {
        // Two lanes in the same direction, with a stop between them.
        let ways: [Drawn; 2] = [
            (ONE_WAY, &[(0.0, 0.0), (400.0, 0.0)]),
            (ONE_WAY, &[(0.0, 14.0), (400.0, 14.0)]),
        ];
        let streets = network_with(Kind::Road, &ways, |_| {}, &[("7", (200.0, 6.0))]);
        let shape = [(20.0, 6.9), (380.0, 6.9)];
        assert_eq!(follow(&streets, &shape).0[0].1, 0);
        assert_eq!(follow_trip(&streets, &shape, &[(0, 180)], &[]).0[0].1, 14);
    }

    #[test]
    fn a_path_ends_where_the_shape_does() {
        // The route goes on to the north, but the trip ends in a side street.
        let ways: [Drawn; 2] = [
            (STREET, &[(0.0, 0.0), (200.0, 0.0), (200.0, 200.0)]),
            (&[("highway", "service")], &[(200.0, 0.0), (245.0, 0.0)]),
        ];
        let routes = |map: &mut Map| map.routes.push(route("1", &[(Object::Way(1), "")]));
        let streets = network_with(Kind::Road, &ways, routes, &[]);
        let (path, _) = follow_trip(&streets, &[(20.0, 0.0), (240.0, 0.0)], &[], &["1"]);
        assert_eq!(path.last(), Some(&(240, 0)), "{path:?}");
    }

    #[test]
    fn a_path_does_not_leave_the_road_for_side_streets() {
        let streets = network(
            Kind::Road,
            &[
                (
                    STREET,
                    &[(0.0, 0.0), (180.0, 0.0), (210.0, 0.0), (400.0, 0.0)],
                ),
                (STREET, &[(180.0, 0.0), (195.0, 18.0), (210.0, 0.0)]),
            ],
        );
        let (path, _) = follow(&streets, &[(20.0, 10.0), (380.0, 10.0)]);
        assert_eq!(path, [(20, 0), (380, 0)]);
    }

    #[test]
    fn a_roundabout_is_never_driven_the_wrong_way() {
        let ring: Vec<(f64, f64)> = (0..=24)
            .map(|i| f64::from(i % 24) * std::f64::consts::TAU / 24.0)
            .map(|angle| ((20.0 * angle.cos()).round(), (20.0 * angle.sin()).round()))
            .collect();
        let round = [("highway", "secondary"), ("junction", "roundabout")];
        let streets = network(
            Kind::Road,
            &[
                (&round, &ring),
                (STREET, &[(-200.0, 0.0), (-20.0, 0.0)]),
                (STREET, &[(0.0, -20.0), (0.0, -200.0)]),
            ],
        );
        // The shape takes three quarters clockwise instead of one quarter.
        let shape = [
            (-150.0, 0.0),
            (-18.0, 2.0),
            (0.0, 18.0),
            (18.0, 0.0),
            (2.0, -18.0),
            (0.0, -150.0),
        ];
        let (path, off) = follow(&streets, &shape);
        assert_eq!(off, 0.0, "{path:?}");
        assert!(path.iter().all(|(x, y)| x + y <= 0), "{path:?}");
    }

    #[test]
    fn forbidden_turns_are_avoided() {
        let ways: [Drawn; 3] = [
            (ONE_WAY, &[(0.0, 0.0), (150.0, 0.0), (200.0, 0.0)]),
            (ONE_WAY, &[(200.0, 0.0), (200.0, -50.0), (200.0, -200.0)]),
            // The slip lane is further from the shape.
            (ONE_WAY, &[(150.0, 0.0), (185.0, -15.0), (200.0, -50.0)]),
        ];
        let shape = [(20.0, 0.0), (200.0, 0.0), (200.0, -180.0)];
        let through = |tags: &[(&str, &str)], to: i64| {
            let rule = |map: &mut Map| {
                let members = [
                    (Object::Way(1), "from"),
                    (Object::Node(node((200.0, 0.0))), "via"),
                    (Object::Way(to), "to"),
                ];
                let members = members.map(|(object, role)| (object, role.to_owned()));
                let mut tags: HashMap<&str, &str> = tags.iter().copied().collect();
                tags.insert("type", "restriction");
                if let Some(Relation::Restriction(rule)) = read_relation(&tags, members.into_iter())
                {
                    map.restrictions.push(rule);
                }
            };
            let streets = network_with(Kind::Road, &ways, rule, &[]);
            follow(&streets, &shape).0.contains(&(200, 0))
        };
        assert!(!through(&[("restriction", "no_right_turn")], 2));
        assert!(!through(&[("restriction", "only_straight_on")], 3));
        assert!(through(&[("restriction", "only_right_turn")], 2));
        assert!(through(&[], 2));
        let exempt = [("restriction", "no_right_turn"), ("except", "taxi; psv")];
        assert!(through(&exempt, 2));

        // Without another way, the path follows the shape through the junction.
        let rule = |map: &mut Map| {
            map.restrictions.push(Restriction {
                from: 1,
                via: node((200.0, 0.0)),
                to: 2,
                only: false,
                u_turn: false,
            });
        };
        let streets = network_with(Kind::Road, &ways[..2], rule, &[]);
        assert_eq!(
            follow(&streets, &shape),
            (vec![(20, 0), (200, 0), (200, -180)], 0.0)
        );
    }

    #[test]
    fn names_of_lines_are_compared_without_spaces_and_signs() {
        // Cities next to each other can have both a tram T1 and a tram 1.
        for (name, expected) in [("T1", "T1"), ("1", "1"), ("T-13", "T13"), ("830 n", "830N")] {
            assert_eq!(line_name(name), expected);
        }
    }

    #[test]
    fn only_a_line_on_its_own_route_stays_on_a_road_far_from_its_shape() {
        let ways: [Drawn; 1] = [(STREET, &[(0.0, 0.0), (1000.0, 0.0)])];
        let routes = |map: &mut Map| map.routes.push(route("1", &[(Object::Way(1), "")]));
        let streets = network_with(Kind::Road, &ways, routes, &[]);
        let shape = [(20.0, 0.0), (300.0, 0.0), (320.0, 40.0), (700.0, 40.0)];
        let shape = [&shape[..], &[(720.0, 0.0), (980.0, 0.0)]].concat();
        let kept = |name: &str| follow_trip(&streets, &shape, &[], &[name]).1;
        assert_eq!(kept("1"), 0.0);
        // The map has no route for this line, and the street is on one of another line.
        assert!(kept("2") > 350.0);
    }

    /// A road that was straight until a roundabout 60 m to the south replaced a part of it. Only
    /// a dead end is left of that part, and line 1 has the new way on its route.
    fn replaced_by_a_roundabout(stops: &[(&'static str, (f64, f64))]) -> Network {
        let ring = |angles: std::ops::RangeInclusive<i32>| -> Vec<(f64, f64)> {
            let angles = angles.map(|i| f64::from(i % 24) * std::f64::consts::TAU / 24.0);
            let point = |angle: f64| (30.0 * angle.cos(), 30.0 * angle.sin() - 60.0);
            angles
                .map(point)
                .map(|(x, y)| (x.round(), y.round()))
                .collect()
        };
        let round = [("highway", "primary"), ("junction", "roundabout")];
        // West is at 12 of 24 points, and traffic goes around counterclockwise.
        let ways: [Drawn; 5] = [
            (STREET, &[(-500.0, 0.0), (-90.0, 0.0), (-30.0, -60.0)]),
            (STREET, &[(30.0, -60.0), (90.0, 0.0), (500.0, 0.0)]),
            (&round, &ring(0..=12)),
            (&round, &ring(12..=24)),
            (&[("highway", "service")], &[(90.0, 0.0), (-70.0, 0.0)]),
        ];
        let routes = |map: &mut Map| {
            let ways = [1, 2, 3, 4].map(|id| (Object::Way(id), ""));
            map.routes.push(route("1", &ways));
            map.routes.push(route("2", &ways[..1]));
        };
        network_with(Kind::Road, &ways, routes, stops)
    }

    #[test]
    fn a_gap_is_closed_along_the_route_of_the_line() {
        let streets = replaced_by_a_roundabout(&[]);
        let old_road = [(-400.0, 1.0), (400.0, 1.0)];
        let back = [old_road[1], old_road[0]];
        let (east, off) = follow_trip(&streets, &old_road, &[], &["1"]);
        assert_eq!((east[0], east[east.len() - 1]), ((-400, 0), (400, 0)));
        assert_eq!((lowest(&east), off), (Some(-90), 0.0), "{east:?}");
        // The other half of the roundabout is closer to the old road.
        let (west, off) = follow_trip(&streets, &back, &[], &["1"]);
        assert_eq!((west[0], west[west.len() - 1]), ((400, 0), (-400, 0)));
        assert_eq!((lowest(&west), off), (Some(-60), 0.0), "{west:?}");
        // The route of line 2 ends before the roundabout, and line 3 has none. But line 1 shows
        // where buses go.
        for name in ["2", "3"] {
            assert_eq!(
                follow_trip(&streets, &old_road, &[], &[name]),
                (east.clone(), 0.0)
            );
        }
    }

    #[test]
    fn a_shape_against_the_traffic_only_moves_to_the_lines_own_route() {
        // During roadworks, both directions use the northern side of the street.
        let ways: [Drawn; 4] = [
            (STREET, &[(0.0, 0.0), (100.0, 0.0)]),
            (
                ONE_WAY,
                &[(100.0, 0.0), (120.0, -30.0), (280.0, -30.0), (300.0, 0.0)],
            ),
            (ONE_WAY, &[(300.0, 0.0), (100.0, 0.0)]),
            (STREET, &[(300.0, 0.0), (400.0, 0.0)]),
        ];
        let routes = |map: &mut Map| {
            let ways = [1, 2, 3, 4].map(|id| (Object::Way(id), ""));
            map.routes.push(route("1", &ways));
        };
        let streets = network_with(Kind::Road, &ways, routes, &[]);
        let shape = [(0.0, 1.0), (400.0, 1.0)];
        let (path, off) = follow_trip(&streets, &shape, &[], &["2"]);
        assert!(off > 100.0 && lowest(&path) > Some(-20), "{off} {path:?}");
        let (path, off) = follow_trip(&streets, &shape, &[], &["1"]);
        assert_eq!((lowest(&path), off), (Some(-30), 0.0), "{path:?}");
    }

    #[test]
    fn a_street_open_in_both_directions_is_not_against_the_traffic() {
        // Something is left of the old road in the middle of the gap, but nothing leads there.
        let ways: [Drawn; 4] = [
            (STREET, &[(0.0, 0.0), (200.0, 0.0)]),
            (
                STREET,
                &[(200.0, 0.0), (220.0, -50.0), (380.0, -50.0), (400.0, 0.0)],
            ),
            (STREET, &[(400.0, 0.0), (600.0, 0.0)]),
            (STREET, &[(244.0, 0.0), (356.0, 0.0)]),
        ];
        let shape = [(0.0, 1.0), (600.0, 1.0)];
        for on_route in [3, 4] {
            let routes = |map: &mut Map| {
                let ways: Vec<_> = (1..=on_route).map(|id| (Object::Way(id), "")).collect();
                map.routes.push(route("1", &ways));
            };
            let streets = network_with(Kind::Road, &ways[..on_route as usize], routes, &[]);
            let (path, off) = follow_trip(&streets, &shape, &[], &["2"]);
            assert_eq!((lowest(&path), off), (Some(-50), 0.0), "{path:?}");
        }
    }

    #[test]
    fn a_gap_with_a_stop_that_the_route_does_not_pass_stays() {
        let streets = replaced_by_a_roundabout(&[("old", (0.0, -5.0)), ("new", (-90.0, -5.0))]);
        let old_road = [(-400.0, 1.0), (400.0, 1.0)];
        let kept = |calls| follow_trip(&streets, &old_road, calls, &["1"]).1;
        assert!(kept(&[(0, 400)]) > 0.0);
        assert_eq!(kept(&[(1, 310)]), 0.0);
    }

    #[test]
    fn a_stop_on_the_way_around_a_gap_counts_as_passed() {
        // The stop is on the roundabout, close to where the way joins it.
        let place = (-26.0, -75.0);
        let mut streets = replaced_by_a_roundabout(&[("1", (-29.0, -78.0))]);
        let plane = Plane::at(LAT);
        streets.stops[0].on_road = vec![plane.project(at(place))];
        let shape = Line::new(&[at((-400.0, 1.0)), at((400.0, 1.0))], plane, 0.01).unwrap();
        for metres in [330, 400, 470] {
            let followed = streets.follow(&shape, &[(0, metres * 100)], &["1"], plane);
            let stops = (followed.exact_stops, followed.missed_stops);
            assert_eq!((stops, followed.off_m), ((1, 0), 0.0), "{metres}");
        }
    }

    #[test]
    fn a_long_gap_is_not_closed_along_the_route() {
        // The route takes another road for 700 m, and the map does not have the one of the shape.
        let ways: [Drawn; 1] = [(
            STREET,
            &[
                (0.0, 0.0),
                (300.0, 0.0),
                (300.0, 100.0),
                (1000.0, 100.0),
                (1000.0, 0.0),
                (1300.0, 0.0),
            ],
        )];
        let routes = |map: &mut Map| map.routes.push(route("1", &[(Object::Way(1), "")]));
        let streets = network_with(Kind::Road, &ways, routes, &[]);
        let (path, off) = follow_trip(&streets, &[(0.0, 0.0), (1300.0, 0.0)], &[], &["1"]);
        let highest = path.iter().map(|(_, y)| *y).max();
        assert!(off > AROUND_GAP_M && highest < Some(50), "{off} {path:?}");
    }

    #[test]
    fn a_path_never_goes_back_on_a_one_way_street() {
        let streets = network(Kind::Road, &[(ONE_WAY, &[(0.0, 0.0), (400.0, 0.0)])]);
        let plane = Plane::at(LAT);
        // Both fit into one piece, so there is no other piece to show the direction.
        for (from, to, driven) in [(196.0, 203.0, true), (203.0, 196.0, false)] {
            let shape = Line::new(&[at((from, 1.0)), at((to, 1.0))], plane, 0.01).unwrap();
            let points = streets.follow(&shape, &[], &[], plane).points;
            assert_eq!(Line::new(&points, plane, 0.01).is_some(), driven);
        }
    }

    #[test]
    fn a_rule_against_turning_back_does_not_stop_traffic_that_goes_on() {
        // The rule is about the middle of a street, so it leads from the street into itself.
        let ways: [Drawn; 2] = [
            (STREET, &[(0.0, 0.0), (200.0, 0.0), (400.0, 0.0)]),
            (STREET, &[(200.0, 0.0), (200.0, 100.0)]),
        ];
        let turns = |rule: &str| {
            let tags = HashMap::from([("type", "restriction"), ("restriction", rule)]);
            let members = [
                (Object::Way(1), "from"),
                (Object::Node(node((200.0, 0.0))), "via"),
                (Object::Way(1), "to"),
            ];
            let members = members.map(|(object, role)| (object, role.to_owned()));
            let add = |map: &mut Map| {
                if let Some(Relation::Restriction(rule)) =
                    read_relation(&tags, members.clone().into_iter())
                {
                    map.restrictions.push(rule);
                }
            };
            let streets = network_with(Kind::Road, &ways, add, &[]);
            // From the west: going on, turning back and turning off.
            let heading = |piece: usize| streets.pieces[piece].heading.map(|x| x.round() as i32);
            let mut forbidden: Vec<[i32; 2]> = streets
                .forbidden
                .iter()
                .filter(|(before, _)| heading(*before) == [1, 0])
                .map(|(_, next)| heading(*next))
                .collect();
            forbidden.sort_unstable();
            forbidden
        };
        assert_eq!(turns("no_u_turn"), [[-1, 0]]);
        assert_eq!(turns("no_straight_on"), [[1, 0]]);
        assert_eq!(turns("only_straight_on"), [[-1, 0], [0, 1]]);
    }

    #[test]
    fn a_street_with_tracks_in_it_is_for_buses_and_trams() {
        let tags = [
            ("highway", "residential"),
            ("railway", "tram"),
            ("oneway", "yes"),
            ("oneway:tram", "no"),
        ];
        let ways = read_way(1, &[], &HashMap::from(tags));
        let found: Vec<_> = ways.iter().map(|w| (w.kind, w.backward)).collect();
        assert_eq!(found, [(Kind::Road, false), (Kind::Tram, true)]);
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
            let ways = read_way(1, &[], &tags.iter().copied().collect());
            assert!(ways.len() < 2);
            let way = ways.first()?;
            assert!(!(way.minor && way.buses_only));
            Some((way.kind, way.minor, way.forward, way.backward))
        };
        let buses_only =
            |tags: &[(&str, &str)]| read_way(1, &[], &tags.iter().copied().collect())[0].buses_only;
        let service = ("highway", "service");
        assert!(buses_only(&[service, ("psv", "yes"), ("vehicle", "no")]));
        assert!(buses_only(&[("highway", "busway")]));
        assert!(!buses_only(&[service, ("bus", "yes")]));
        assert!(!buses_only(&[service, ("access", "no")]));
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
            // Lanes against the traffic are in the other direction if the traffic is.
            (
                &[street, ("oneway", "-1"), ("lanes:psv:backward", "1")],
                road(false, false, true),
            ),
            (
                &[street, ("oneway", "-1"), ("lanes:psv:forward", "1")],
                road(false, true, true),
            ),
            (
                &[
                    street,
                    ("oneway", "yes"),
                    ("bus:lanes:forward", "designated"),
                ],
                road(false, true, false),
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
            (
                &[("highway", "tertiary"), ("junction", "circular")],
                road(false, true, true),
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
