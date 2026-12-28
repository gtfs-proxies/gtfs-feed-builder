//! Merging archives into one feed.
//!
//! Each date belongs to one archive. A trip runs on a date only if that date's archive
//! contains it, so the dates of every trip are known before any service is named.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use csv::StringRecord;
use rayon::prelude::*;

use crate::Options;
use crate::archive::Table;
use crate::calendar::{self, Day, Days, WEEKDAYS};
use crate::config::Config;
use crate::osm::{self, Kind, Network, Place};
use crate::rail::{self, Guide};
use crate::report::{BusCounts, OsmCounts, RailCounts, Report};
use crate::shapes::{self, LatLon, Line, Plane, Xy};
use crate::text::{clean, route_names};
use crate::write::{Output, Rows};

/// Tables that are generated rather than copied.
const GENERATED: [&str; 7] = [
    "attribution.txt",
    "attributions.txt",
    "calendar.txt",
    "calendar_dates.txt",
    "feed_info.txt",
    "shapes.txt",
    "stop_times.txt",
];
/// Stops further than this from their trip's shape are counted in the report.
const FAR_FROM_SHAPE_M: f64 = 100.0;
/// On the road, the direction in which a stop is served decides between two passes of the line
/// if one is at most this much further away than the other.
const AS_CLOSE_M: f64 = 10.0;
/// Stops whose positions in two sources are further apart than this are reported.
const MOVED_STOP_M: f64 = 100.0;
const TRIPS_PER_TASK: usize = 1024;
/// The licence of OpenStreetMap asks to name it.
const OSM_ATTRIBUTION: [&str; 2] = [
    "OpenStreetMap contributors",
    "https://www.openstreetmap.org/copyright",
];

/// An archive that was chosen for at least one date.
pub struct Source {
    pub name: String,
    pub tables: BTreeMap<String, Table>,
    /// The dates of each service, limited to the dates this archive was chosen for.
    pub days: BTreeMap<String, Days>,
}

/// A trip as found in one source.
struct Found {
    id: String,
    service: String,
    row: Range<usize>,
    stop_rows: Vec<Range<usize>>,
    /// Identifies what passengers see: route, service, stops, times, headsigns and block.
    content: u64,
    /// The route's ID in the output.
    route: String,
    block: String,
    shape: Option<ShapeRef>,
    calls: usize,
    span: Option<(i32, i32)>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct ShapeRef {
    id: String,
    content: u64,
}

/// A trip of the merged feed, with its rows taken from the newest source that has it.
pub struct Trip {
    id: String,
    source: usize,
    found: Found,
    pub days: Days,
}

impl Trip {
    pub fn block(&self) -> Option<(&str, i32, i32)> {
        let (start, end) = self.found.span?;
        (!self.found.block.is_empty()).then_some((&self.found.block, start, end))
    }
}

struct Stop {
    position: Option<LatLon>,
    /// Largest distance in metres to the stop's position in an older source.
    moved: f64,
    parent: String,
    code: String,
}

struct Stops {
    index: HashMap<String, usize>,
    list: Vec<Stop>,
    /// Stops that the config excludes.
    dropped: HashSet<String>,
}

pub struct Merged {
    pub trips: Vec<Trip>,
    pub tables: Vec<Output>,
}

fn seconds(time: &str) -> Option<i32> {
    let mut parts = time.split(':').map(|part| part.parse::<i32>().ok());
    let (h, m, s) = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(h * 3600 + m * 60 + s)
}

fn optional<'a>(row: &'a StringRecord, column: Option<usize>) -> Cow<'a, str> {
    column.map_or(Cow::Borrowed(""), |c| clean(&row[c]))
}

/// The first unused name out of `id`, `id~2`, `id~3`, ...
fn unique(id: &str, taken: &mut HashSet<String>) -> String {
    let name = std::iter::once(id.to_owned())
        .chain((2..).map(|n| format!("{id}~{n}")))
        .find(|name| !taken.contains(name))
        .expect("the counter never runs out");
    taken.insert(name.clone());
    name
}

/// Routes, with a separate ID for every line that an ID stands for.
struct Routes {
    /// For each source, the output IDs of the routes that had to be renamed.
    renamed: Vec<HashMap<String, String>>,
    ids: HashSet<String>,
    /// The number (or name) and `route_type` of each route, by output ID.
    lines: HashMap<String, (String, String)>,
}

impl Routes {
    fn rename(&self, source: usize, id: &mut Cow<str>) {
        if let Some(name) = self.renamed[source].get(&**id) {
            *id = Cow::Owned(name.clone());
        }
    }
}

/// Read all routes, newest source first. A route is the same line as long as its number
/// and type stay the same; long names and descriptions change with every diversion.
fn read_routes(sources: &[Source], report: &mut Report) -> Result<Routes> {
    type Identity = (String, String);
    let mut found: Vec<Vec<(String, Identity)>> = Vec::new();
    for source in sources {
        let table = source
            .tables
            .get("routes.txt")
            .context("missing routes.txt")?;
        let id = table.require("route_id")?;
        let short_name = table.column("route_short_name");
        let long_name = table.column("route_long_name");
        let kind = table.column("route_type");
        let mut routes = Vec::new();
        table.for_each(|_, row| {
            let mut name = optional(row, short_name);
            if name.is_empty() {
                name = optional(row, long_name);
            }
            let identity = (name.into_owned(), optional(row, kind).into_owned());
            routes.push((clean(&row[id]).into_owned(), identity));
            Ok(())
        })?;
        found.push(routes);
    }
    let mut ids: HashSet<String> = found.iter().flatten().map(|(id, _)| id.clone()).collect();
    let mut versions: HashMap<String, Vec<(Identity, String)>> = HashMap::new();
    let mut renamed = Vec::new();
    for routes in found {
        let mut names: HashMap<String, String> = HashMap::new();
        let mut seen = HashSet::new();
        for (id, identity) in routes {
            if !seen.insert(id.clone()) {
                continue;
            }
            let known = versions.entry(id.clone()).or_default();
            let name = match known.iter().find(|(line, _)| *line == identity) {
                Some((_, name)) => name.clone(),
                None => {
                    let name = if known.is_empty() {
                        id.clone()
                    } else {
                        unique(&id, &mut ids)
                    };
                    known.push((identity, name.clone()));
                    name
                }
            };
            if name != id {
                names.insert(id, name);
            }
        }
        renamed.push(names);
    }
    report.routes_with_several_versions = versions.values().filter(|v| v.len() > 1).count();
    let lines = versions.into_values().flatten();
    let lines = lines.map(|(line, name)| (name, line)).collect();
    Ok(Routes {
        renamed,
        ids,
        lines,
    })
}

/// Read all stops, newest source first, and decide which ones to leave out.
fn read_stops(sources: &[Source], config: &Config) -> Result<Stops> {
    let mut stops = Stops {
        index: HashMap::new(),
        list: Vec::new(),
        dropped: HashSet::new(),
    };
    for source in sources {
        let table = source
            .tables
            .get("stops.txt")
            .context("missing stops.txt")?;
        let id = table.require("stop_id")?;
        let name = table.column("stop_name");
        let code = table.column("stop_code");
        let lat = table.column("stop_lat");
        let lon = table.column("stop_lon");
        let parent = table.column("parent_station");
        table.for_each(|_, row| {
            let stop_id = clean(&row[id]).into_owned();
            let number = |column| optional(row, column).parse::<f64>().ok();
            let position = number(lat)
                .zip(number(lon))
                .map(|(lat, lon)| LatLon(lat, lon));
            if let Some(index) = stops.index.get(&stop_id) {
                let newest = &mut stops.list[*index];
                if let (Some(new), Some(old)) = (newest.position, position) {
                    newest.moved = newest.moved.max(new.metres_to(old));
                }
                return Ok(());
            }
            if stops.dropped.contains(&stop_id) {
                return Ok(());
            }
            let (code, name) = (optional(row, code), optional(row, name));
            if config
                .drop_stops
                .iter()
                .any(|rule| rule.matches(&code, &name))
            {
                stops.dropped.insert(stop_id);
                return Ok(());
            }
            stops.index.insert(stop_id, stops.list.len());
            stops.list.push(Stop {
                position,
                moved: 0.0,
                parent: optional(row, parent).into_owned(),
                code: code.into_owned(),
            });
            Ok(())
        })?;
    }
    Ok(stops)
}

/// What one trip does, summed up from its `stop_times.txt` rows.
#[derive(Default)]
struct Calls {
    rows: Vec<Range<usize>>,
    hasher: DefaultHasher,
    kept: usize,
    span: Option<(i32, i32)>,
}

fn read_calls(table: &Table, dropped: &HashSet<String>) -> Result<HashMap<String, Calls>> {
    let trip = table.require("trip_id")?;
    let stop = table.require("stop_id")?;
    let sequence = table.require("stop_sequence")?;
    let arrival = table.require("arrival_time")?;
    let departure = table.require("departure_time")?;
    let pickup = table.column("pickup_type");
    let drop_off = table.column("drop_off_type");
    let headsign = table.column("stop_headsign");
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut all: Vec<Calls> = Vec::new();
    let mut last: Option<(String, usize)> = None;
    table.for_each(|range, row| {
        let id = clean(&row[trip]);
        let position = match &last {
            Some((open, position)) if *open == id => *position,
            _ => {
                let position = *index.entry(id.clone().into_owned()).or_insert_with(|| {
                    all.push(Calls::default());
                    all.len() - 1
                });
                last = Some((id.into_owned(), position));
                position
            }
        };
        let calls = &mut all[position];
        match calls.rows.last_mut() {
            Some(open) if open.end == range.start => open.end = range.end,
            _ => calls.rows.push(range),
        }
        let stop = clean(&row[stop]);
        if dropped.contains(&*stop) {
            return Ok(());
        }
        calls.kept += 1;
        let (arrives, departs) = (clean(&row[arrival]), clean(&row[departure]));
        for time in [&arrives, &departs].into_iter().filter_map(|t| seconds(t)) {
            let (start, end) = calls.span.unwrap_or((time, time));
            calls.span = Some((start.min(time), end.max(time)));
        }
        (stop, clean(&row[sequence]), arrives, departs).hash(&mut calls.hasher);
        [pickup, drop_off, headsign]
            .map(|column| optional(row, column))
            .hash(&mut calls.hasher);
        Ok(())
    })?;
    Ok(index
        .into_iter()
        .map(|(id, position)| (id, std::mem::take(&mut all[position])))
        .collect())
}

/// A hash of each shape's points.
fn read_shape_contents(table: &Table) -> Result<HashMap<String, u64>> {
    let id = table.require("shape_id")?;
    let columns = [
        table.require("shape_pt_sequence")?,
        table.require("shape_pt_lat")?,
        table.require("shape_pt_lon")?,
    ];
    let mut hashers: HashMap<String, DefaultHasher> = HashMap::new();
    for (shape, ranges) in table.groups(id)? {
        let hasher = hashers.entry(shape).or_default();
        for range in ranges {
            table.for_each_in(range, |_, row| {
                columns.map(|c| clean(&row[c])).hash(hasher);
                Ok(())
            })?;
        }
    }
    Ok(hashers
        .into_iter()
        .map(|(id, h)| (id, h.finish()))
        .collect())
}

/// The trips of one source that run on a date the source was chosen for.
fn read_trips(
    sources: &[Source],
    index: usize,
    routes: &Routes,
    dropped: &HashSet<String>,
) -> Result<Vec<Found>> {
    let source = &sources[index];
    let table = source
        .tables
        .get("trips.txt")
        .context("missing trips.txt")?;
    let stop_times = source
        .tables
        .get("stop_times.txt")
        .context("missing stop_times.txt")?;
    let (calls, shapes) = rayon::join(
        || read_calls(stop_times, dropped),
        || {
            source
                .tables
                .get("shapes.txt")
                .map(read_shape_contents)
                .transpose()
        },
    );
    let (mut calls, shapes) = (calls?, shapes?.unwrap_or_default());
    let id = table.require("trip_id")?;
    let service = table.require("service_id")?;
    let route = table.require("route_id")?;
    let headsign = table.column("trip_headsign");
    let block = table.column("block_id");
    let shape = table.column("shape_id");
    let mut seen = HashSet::new();
    let mut trips = Vec::new();
    table.for_each(|range, row| {
        let id = clean(&row[id]).into_owned();
        ensure!(
            seen.insert(id.clone()),
            "trips.txt: trip_id {id:?} appears twice"
        );
        let service = clean(&row[service]).into_owned();
        if source.days.get(&service).is_none_or(Days::is_empty) {
            return Ok(());
        }
        let calls = calls.remove(&id).unwrap_or_default();
        let mut route = clean(&row[route]);
        routes.rename(index, &mut route);
        let (headsign, block) = (optional(row, headsign), optional(row, block));
        let shape_id = optional(row, shape);
        let mut hasher = calls.hasher;
        (&service, &route, headsign, &block).hash(&mut hasher);
        trips.push(Found {
            shape: shapes.get(&*shape_id).map(|content| ShapeRef {
                id: shape_id.into_owned(),
                content: *content,
            }),
            block: block.into_owned(),
            id,
            service,
            row: range,
            stop_rows: calls.rows,
            content: hasher.finish(),
            route: route.into_owned(),
            calls: calls.kept,
            span: calls.span,
        });
        Ok(())
    })?;
    Ok(trips)
}

/// Combine the trips of all sources. The same trip in several sources becomes one trip
/// that runs on all of their dates; a trip whose content differs is kept separately.
fn combine(sources: &[Source], found: Vec<Vec<Found>>, report: &mut Report) -> Vec<Trip> {
    let mut by_id: HashMap<String, Vec<usize>> = HashMap::new();
    let mut trips: Vec<Trip> = Vec::new();
    for (source, list) in found.into_iter().enumerate() {
        for trip in list {
            let days = &sources[source].days[&trip.service];
            let versions = by_id.entry(trip.id.clone()).or_default();
            match versions
                .iter()
                .find(|v| trips[**v].found.content == trip.content)
            {
                Some(same) => trips[*same].days.extend(days),
                None => {
                    versions.push(trips.len());
                    trips.push(Trip {
                        id: String::new(),
                        source,
                        days: days.clone(),
                        found: trip,
                    });
                }
            }
        }
    }
    report.trips_with_several_versions = by_id.values().filter(|v| v.len() > 1).count();
    // Sources are ordered newest first, so the newest version keeps the plain ID.
    let mut taken: HashSet<String> = HashSet::with_capacity(trips.len());
    let (first, later): (Vec<_>, Vec<_>) = by_id
        .values()
        .flat_map(|v| v.iter().enumerate())
        .partition(|(n, _)| *n == 0);
    for (_, index) in first {
        trips[*index].id = trips[*index].found.id.clone();
        taken.insert(trips[*index].id.clone());
    }
    let mut later: Vec<usize> = later.into_iter().map(|(_, index)| *index).collect();
    later.sort_unstable();
    for index in later {
        trips[index].id = unique(&trips[index].found.id, &mut taken);
    }
    trips.sort_by(|a, b| a.id.cmp(&b.id));
    trips
}

/// The output columns of a table, and where each source keeps them.
struct Layout {
    columns: Vec<String>,
    places: Vec<Vec<Option<usize>>>,
}

impl Layout {
    fn new(sources: &[Source], name: &str, config: &Config, extra: &[&str]) -> Self {
        let dropped = config.drop_columns.get(name);
        let mut columns: Vec<String> = Vec::new();
        let given = sources
            .iter()
            .filter_map(|source| source.tables.get(name))
            .flat_map(|table| table.columns.iter().map(String::as_str))
            .filter(|c| !dropped.is_some_and(|d| d.iter().any(|x| x == c)));
        for column in given.chain(extra.iter().copied()) {
            if !columns.iter().any(|c| c == column) {
                columns.push(column.to_owned());
            }
        }
        let places = sources
            .iter()
            .map(|source| {
                let table = source.tables.get(name);
                columns
                    .iter()
                    .map(|column| table.and_then(|t| t.column(column)))
                    .collect()
            })
            .collect();
        Self { columns, places }
    }

    fn column(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c == name)
    }

    /// The cleaned values of a source row in output order.
    fn fields<'a>(&self, source: usize, row: &'a StringRecord) -> Vec<Cow<'a, str>> {
        self.places[source]
            .iter()
            .map(|place| optional(row, *place))
            .collect()
    }
}

/// IDs that are present in the merged feed.
struct Present {
    routes: HashSet<String>,
    stops: HashSet<String>,
    /// `None` if a route does not name its agency, so that any of them could be in use.
    agencies: Option<HashSet<String>>,
}

/// Which columns of a layout refer to routes and stops, and to the agency in `agency.txt`.
struct References {
    route: Option<usize>,
    stop: Option<usize>,
    agency: Option<usize>,
}

impl References {
    fn new(layout: &Layout, table: &str) -> Self {
        Self {
            route: layout.column("route_id"),
            stop: layout.column("stop_id"),
            agency: layout.column("agency_id").filter(|_| table == "agency.txt"),
        }
    }

    fn hold(&self, fields: &[Cow<str>], present: &Present) -> bool {
        let ok = |column: Option<usize>, ids: &HashSet<String>| {
            column.is_none_or(|c| fields[c].is_empty() || ids.contains(&*fields[c]))
        };
        ok(self.route, &present.routes)
            && ok(self.stop, &present.stops)
            && present
                .agencies
                .as_ref()
                .is_none_or(|ids| ok(self.agency, ids))
    }
}

/// The agencies of the routes in the feed, and those that any other table names. `None` if a
/// route does not name its agency.
fn agencies_in_use(
    sources: &[Source],
    routes: &Routes,
    routes_in_use: &HashSet<String>,
) -> Result<Option<HashSet<String>>> {
    let mut agencies = HashSet::new();
    let mut seen = HashSet::new();
    let mut unclear = false;
    for (index, source) in sources.iter().enumerate() {
        for (name, table) in &source.tables {
            let agency = table.column("agency_id");
            if name == "routes.txt" {
                let id = table.require("route_id")?;
                table.for_each(|_, row| {
                    let mut route = clean(&row[id]);
                    routes.rename(index, &mut route);
                    // Only the newest row of a route is written.
                    if routes_in_use.contains(&*route) && seen.insert(route.into_owned()) {
                        let agency = optional(row, agency);
                        unclear |= agency.is_empty();
                        agencies.insert(agency.into_owned());
                    }
                    Ok(())
                })?;
            } else if name != "agency.txt" && agency.is_some() {
                table.for_each(|_, row| {
                    agencies.insert(optional(row, agency).into_owned());
                    Ok(())
                })?;
            }
        }
    }
    Ok((!unclear).then_some(agencies))
}

/// Visit the rows of one trip in one source.
fn rows_of<'a>(
    table: &'a Table,
    ranges: &'a [Range<usize>],
    mut visit: impl FnMut(&StringRecord) -> Result<()>,
) -> Result<()> {
    ranges
        .iter()
        .try_for_each(|range| table.for_each_in(range.clone(), |_, row| visit(row)))
}

struct Geometry {
    /// Output shape ID and line, sorted by ID.
    lines: Vec<(String, Line)>,
    /// For each trip, its line and stop placement.
    trips: Vec<Option<(usize, usize)>>,
    placements: Vec<Vec<i64>>,
}

fn read_line(
    sources: &[Source],
    source: usize,
    id: &str,
    groups: &ShapeRows,
) -> Result<Vec<LatLon>> {
    let table = &sources[source].tables["shapes.txt"];
    let sequence = table.require("shape_pt_sequence")?;
    let lat = table.require("shape_pt_lat")?;
    let lon = table.require("shape_pt_lon")?;
    let mut points = Vec::new();
    rows_of(table, &groups[source][id], |row| {
        let number = |column: usize| {
            clean(&row[column])
                .parse::<f64>()
                .with_context(|| format!("shapes.txt: invalid number in {row:?}"))
        };
        points.push((number(sequence)?, LatLon(number(lat)?, number(lon)?)));
        Ok(())
    })?;
    points.sort_by(|a, b| a.0.total_cmp(&b.0));
    Ok(points.into_iter().map(|(_, point)| point).collect())
}

type ShapeRows = Vec<HashMap<String, Vec<Range<usize>>>>;

/// Build the shapes in use and find where each trip's stops lie on them.
fn geometry(
    sources: &[Source],
    trips: &[Trip],
    stops: &Stops,
    routes: &Routes,
    config: &Config,
    osm: Option<&Path>,
    report: &mut Report,
) -> Result<Geometry> {
    // One entry per distinct shape, taken from the newest source that has it.
    let mut wanted: HashMap<&ShapeRef, usize> = HashMap::new();
    for trip in trips {
        if let Some(shape) = &trip.found.shape {
            let source = wanted.entry(shape).or_insert(trip.source);
            *source = trip.source.min(*source);
        }
    }
    let mut wanted: Vec<(&ShapeRef, usize)> = wanted.into_iter().collect();
    wanted.sort_by(|a, b| (&a.0.id, a.1, a.0.content).cmp(&(&b.0.id, b.1, b.0.content)));
    let mut taken: HashSet<String> = wanted.iter().map(|(shape, _)| shape.id.clone()).collect();
    let mut previous = None;
    let mut names = Vec::with_capacity(wanted.len());
    for (shape, _) in &wanted {
        if previous == Some(&shape.id) {
            report.shapes_with_several_versions += 1;
            names.push(unique(&shape.id, &mut taken));
        } else {
            names.push(shape.id.clone());
        }
        previous = Some(&shape.id);
    }

    let groups: ShapeRows = sources
        .par_iter()
        .map(|source| match source.tables.get("shapes.txt") {
            Some(table) => table.groups(table.require("shape_id")?),
            None => Ok(HashMap::new()),
        })
        .collect::<Result<_>>()?;
    let raw: Vec<Vec<LatLon>> = wanted
        .par_iter()
        .map(|(shape, source)| read_line(sources, *source, &shape.id, &groups))
        .collect::<Result<_>>()?;
    report.shapes.source = raw.len();
    report.shapes.source_points = raw.iter().map(Vec::len).sum();
    let mut latitudes: Vec<f64> = raw.iter().flatten().map(|p| p.0).collect();
    if latitudes.is_empty() {
        let positions = stops.list.iter().filter_map(|stop| stop.position);
        latitudes = positions.map(|p| p.0).collect();
    }
    let plane = Plane::at(latitudes.iter().sum::<f64>() / latitudes.len().max(1) as f64);
    let tolerance = config.shapes.tolerance_m;
    let built: Vec<Option<Line>> = raw
        .par_iter()
        .map(|points| Line::new(points, plane, tolerance))
        .collect();

    // Share equal lines and drop the ones that nothing refers to any more.
    let mut lines = Vec::new();
    let mut position: HashMap<&ShapeRef, usize> = HashMap::new();
    for (((shape, _), name), line) in wanted.iter().zip(names).zip(built) {
        if let Some(line) = line {
            position.insert(shape, lines.len());
            lines.push((name, line));
        } else {
            report.shapes.without_length += 1;
        }
    }
    let (mut names, mut lines): (Vec<String>, Vec<Line>) = lines.into_iter().unzip();
    let shared = shapes::share(&lines, tolerance);

    // Many trips have the same stops on the same line; place each combination once.
    let layout: Vec<_> = sources
        .iter()
        .map(|source| {
            let table = &source.tables["stop_times.txt"];
            Ok((
                table,
                table.require("stop_id")?,
                table.require("stop_sequence")?,
                table.column("shape_dist_traveled"),
            ))
        })
        .collect::<Result<_>>()?;
    // The stops of a trip, or none if the position of one is unknown.
    let served = |trip: &Trip| -> Result<Option<Served>> {
        let (table, stop, sequence, hint) = layout[trip.source];
        let mut calls = Vec::with_capacity(trip.found.calls);
        rows_of(table, &trip.found.stop_rows, |row| {
            if let Some(index) = stops.index.get(&*clean(&row[stop])) {
                let hint = config.shapes.source_distance_unit_m.and_then(|unit| {
                    let value = optional(row, hint).parse::<f64>().ok()?;
                    Some((value * unit).round() as i64)
                });
                calls.push((sequence_of(row, sequence)?, *index, hint));
            }
            Ok(())
        })?;
        calls.sort_by_key(|call| call.0);
        let located = calls
            .iter()
            .all(|call| stops.list[call.1].position.is_some());
        let calls = calls.into_iter().map(|(_, stop, hint)| (stop, hint));
        Ok(located.then(|| calls.collect()))
    };
    let mut patterns: Vec<Option<Pattern>> = trips
        .par_iter()
        .map(|trip| {
            let Some(line) = trip.found.shape.as_ref().and_then(|s| position.get(s)) else {
                return Ok(None);
            };
            Ok(served(trip)?.map(|calls| (shared[*line], calls)))
        })
        .collect::<Result<_>>()?;
    let mut moved = Moved::default();
    if let Some(path) = osm {
        let mut uses: BTreeMap<usize, Use> = BTreeMap::new();
        for (trip, pattern) in trips.iter().zip(&patterns) {
            let Some(pattern) = pattern else { continue };
            let (name, kind) = &routes.lines[&trip.found.route];
            let line = uses.entry(pattern.0).or_default();
            line.kinds.insert(Kind::of(kind));
            line.names.insert(name);
            line.patterns.insert(pattern);
        }
        let mut buses = Buses::new();
        for (index, trip) in trips.iter().enumerate() {
            let (name, kind) = &routes.lines[&trip.found.route];
            if patterns[index].is_none()
                && Kind::of(kind) == Some(Kind::Road)
                && let Some(calls) = served(trip)?
            {
                let stops = calls.into_iter().map(|(stop, _)| stop).collect();
                buses.entry((name, stops)).or_default().push(index);
            }
        }
        moved.networks = read_osm(path, &lines, &uses, &buses, stops, plane, config)?;
        moved.kinds = follow_osm(&moved.networks, &mut lines, &uses, plane, config, report);
        let ids = ids_of(stops);
        let mut unnamed = Vec::new();
        if let Some(roads) = moved.networks.get(&Kind::Road)
            && !buses.is_empty()
        {
            // An extract for trains can be without roads.
            let has_trains = trips
                .iter()
                .any(|trip| rail::is_train(&routes.lines[&trip.found.route].1));
            ensure!(
                has_trains || moved.networks.values().any(|network| !network.is_empty()),
                "{} has no roads near the stops of buses",
                path.display()
            );
            let ways = connect_stops(roads, &buses, stops, plane, tolerance, report);
            for (trips, way) in buses.values().zip(ways) {
                let Some((line, served)) = way else { continue };
                let [first, last] = [0, served.len() - 1].map(|call| ids[served[call].0]);
                unnamed.push((lines.len(), format!("{first}-{last}")));
                for trip in trips {
                    patterns[*trip] = Some((lines.len(), served.clone()));
                }
                moved.kinds.insert(lines.len(), Kind::Road);
                names.push(String::new());
                lines.push(line);
            }
        }
        let mut trains = Trains::new();
        let mut on_rails = 0;
        for (index, trip) in trips.iter().enumerate() {
            if !rail::is_train(&routes.lines[&trip.found.route].1) {
                continue;
            }
            on_rails += 1;
            let (line, calls) = match &patterns[index] {
                Some((line, calls)) => (Some(*line), Some(calls.clone())),
                None => (None, served(trip)?),
            };
            if let Some(calls) = calls {
                let stops = calls.into_iter().map(|(stop, _)| stop).collect();
                trains.entry((line, stops)).or_default().push(index);
            }
        }
        if report.osm.is_empty() && buses.is_empty() && on_rails == 0 {
            let warning = "no buses or trains, and no shapes of trams to move onto OpenStreetMap";
            report.warnings.push(warning.into());
        }
        if on_rails > 0 {
            let ways = find_ways(path, &trains, stops, &lines, plane, tolerance, report)?;
            let found = trains.values().zip(&ways).filter(|(_, way)| way.is_some());
            let left = on_rails - found.map(|(trips, _)| trips.len()).sum::<usize>();
            if left > 0 {
                report.warnings.push(format!(
                    "trains without a way along the tracks of OpenStreetMap, whose shapes were not changed: {left}"
                ));
            }
            let counts = report.rail.get_or_insert_default();
            (counts.trips, counts.trips_without_way) = (on_rails, left);
            unnamed.extend(use_ways(
                &trains,
                ways,
                &ids,
                &mut names,
                &mut lines,
                &mut patterns,
            ));
        }
        let again = shapes::share(&lines, tolerance);
        for (line, name) in unnamed {
            if again[line] == line {
                names[line] = unique(&name, &mut taken);
            }
        }
        for pattern in patterns.iter_mut().flatten() {
            pattern.0 = again[pattern.0];
        }
    }
    let mut index: HashMap<&Pattern, usize> = HashMap::new();
    let mut distinct: Vec<&Pattern> = Vec::new();
    let trips: Vec<Option<(usize, usize)>> = patterns
        .iter()
        .map(|pattern| {
            let pattern = pattern.as_ref()?;
            let placement = *index.entry(pattern).or_insert_with(|| {
                distinct.push(pattern);
                distinct.len() - 1
            });
            Some((pattern.0, placement))
        })
        .collect();
    let placed: Vec<shapes::Placement> = distinct
        .par_iter()
        .map(|(line, calls)| {
            let position = |stop: usize| stops.list[stop].position.map(|p| plane.project(p));
            let network = moved.network(*line);
            let against = |stop, heading| network.is_some_and(|n| n.is_against(stop, heading));
            place(&lines[*line], calls, position, against, AS_CLOSE_M)
        })
        .collect();
    report.stop_patterns = placed.len();
    report.stop_patterns_far_from_shape = placed
        .iter()
        .filter(|p| p.worst_gap > FAR_FROM_SHAPE_M)
        .count();

    let used: BTreeSet<usize> = trips.iter().flatten().map(|(line, _)| *line).collect();
    let renumbered: HashMap<usize, usize> = used
        .iter()
        .enumerate()
        .map(|(new, old)| (*old, new))
        .collect();
    let lines: Vec<(String, Line)> = names
        .into_iter()
        .zip(lines)
        .enumerate()
        .filter(|(old, _)| used.contains(old))
        .map(|(_, line)| line)
        .collect();
    report.shapes.written = lines.len();
    report.shapes.written_points = lines.iter().map(|(_, line)| line.points.len()).sum();
    Ok(Geometry {
        lines,
        trips: trips
            .into_iter()
            .map(|t| t.map(|(line, placement)| (renumbered[&line], placement)))
            .collect(),
        placements: placed.into_iter().map(|p| p.along).collect(),
    })
}

/// A line and the stops of a trip on it.
type Pattern = (usize, Served);
/// The stops of a trip with their distances along the line in metres, if they are known: the
/// source's own, or those along the way of a train.
type Served = Vec<(usize, Option<i64>)>;
/// The trips by rail for each line, if they have one, and sequence of stops.
type Trains = BTreeMap<(Option<usize>, Vec<usize>), Vec<usize>>;
/// The trips by bus without a shape, for each name of a line and sequence of stops.
type Buses<'a> = BTreeMap<(&'a str, Vec<usize>), Vec<usize>>;
/// The way of a train or bus along the tracks or roads, with its stops.
type Way = (Line, Served);

fn place(
    line: &Line,
    calls: &[(usize, Option<i64>)],
    position: impl Fn(usize) -> Option<Xy>,
    against: impl Fn(usize, Xy) -> bool,
    detour: f64,
) -> shapes::Placement {
    let xy: Vec<Xy> = calls
        .iter()
        .filter_map(|(stop, _)| position(*stop))
        .collect();
    let hints: Vec<_> = calls
        .iter()
        .map(|(_, hint)| hint.map(|h| h as f64))
        .collect();
    let against = |call: usize, heading| against(calls[call].0, heading);
    shapes::place(line, &xy, &hints, against, detour)
}

/// The trips on a line.
#[derive(Default)]
struct Use<'a> {
    kinds: BTreeSet<Option<Kind>>,
    names: BTreeSet<&'a str>,
    patterns: BTreeSet<&'a Pattern>,
}

/// The lines that were moved, and the networks that they were moved onto.
#[derive(Default)]
struct Moved {
    networks: HashMap<Kind, Network>,
    kinds: HashMap<usize, Kind>,
}

impl Moved {
    fn network(&self, line: usize) -> Option<&Network> {
        self.networks.get(self.kinds.get(&line)?)
    }
}

/// The only kind of vehicle on a line, if OpenStreetMap can tell where it runs.
fn only_kind(line: &Use) -> Option<Kind> {
    (line.kinds.len() == 1).then(|| *line.kinds.first()?)?
}

/// Read the roads and tracks that are near the lines in `uses` or between the stops of `buses`.
fn read_osm(
    path: &Path,
    lines: &[Line],
    uses: &BTreeMap<usize, Use>,
    buses: &Buses,
    stops: &Stops,
    plane: Plane,
    config: &Config,
) -> Result<HashMap<Kind, Network>> {
    let shapes = uses.iter().filter(|(_, line)| only_kind(line).is_some());
    let shapes: Vec<&Line> = shapes.map(|(index, _)| &lines[*index]).collect();
    if shapes.is_empty() && buses.is_empty() {
        return Ok(HashMap::new());
    }
    let mut places = vec![Place::default(); stops.list.len()];
    for (id, index) in &stops.index {
        let stop = &stops.list[*index];
        if let Some(point) = stop.position {
            let code = &stop.code;
            places[*index] = Place { id, code, point };
        }
    }
    let hops = buses.keys().flat_map(|(_, stops)| stops.windows(2));
    let hops = hops.map(|pair| (pair[0], pair[1])).collect();
    let code_tags = &config.osm.stop_code_tag;
    osm::load(path, plane, &shapes, &hops, &places, code_tags)
}

/// Move lines onto the roads or tracks of OpenStreetMap. Lines used by several kinds of
/// vehicles, or by ones that run on neither, stay as they are. Returns the kinds of the lines
/// that were moved.
fn follow_osm(
    networks: &HashMap<Kind, Network>,
    lines: &mut [Line],
    uses: &BTreeMap<usize, Use>,
    plane: Plane,
    config: &Config,
    report: &mut Report,
) -> HashMap<usize, Kind> {
    let wanted: Vec<(usize, Kind, &Use)> = uses
        .iter()
        .filter_map(|(index, line)| Some((*index, only_kind(line)?, line)))
        .collect();
    let followed: Vec<_> = wanted
        .par_iter()
        .map(|(index, kind, line)| {
            let (network, shape) = (&networks[kind], &lines[*index]);
            let mut calls: BTreeSet<(usize, i64)> = BTreeSet::new();
            for (_, stops) in &line.patterns {
                let position = |stop| Some(network.stop(stop));
                let against = |stop, heading| network.is_against(stop, heading);
                let placed = place(shape, stops, position, against, f64::INFINITY);
                calls.extend(stops.iter().map(|(stop, _)| *stop).zip(placed.along));
            }
            let calls: Vec<_> = calls.into_iter().collect();
            let names: Vec<&str> = line.names.iter().copied().collect();
            let followed = network.follow(shape, &calls, &names, plane);
            let line = Line::new(&followed.points, plane, config.shapes.tolerance_m);
            (line, followed)
        })
        .collect();
    let mut kinds = HashMap::new();
    let mut metres: BTreeMap<&str, (f64, f64)> = BTreeMap::new();
    for ((index, kind, _), (line, mut followed)) in wanted.into_iter().zip(followed) {
        let name = match kind {
            Kind::Road => "road",
            Kind::Tram => "tram",
        };
        if let Some(line) = line {
            lines[index] = line;
            kinds.insert(index, kind);
        } else {
            // Nothing is left of it on the network, so the shape stays as it is.
            followed.off_m += std::mem::take(&mut followed.on_m);
            followed.missed_stops = followed.exact_stops;
        }
        let (on, off) = (followed.on_m, followed.off_m);
        let counts: &mut OsmCounts = report.osm.entry(name).or_default();
        counts.shapes += 1;
        counts.shapes_fully_moved += usize::from(off == 0.0);
        counts.stops_with_known_place += followed.exact_stops;
        counts.stops_missed += followed.missed_stops;
        let sums = metres.entry(name).or_default();
        *sums = (sums.0 + on + off, sums.1 + off);
    }
    for (name, (all, kept)) in metres {
        let counts = report.osm.entry(name).or_default();
        counts.kilometres = (all / 1000.0).round() as u64;
        counts.kilometres_kept = (kept / 1000.0).round() as u64;
    }
    kinds
}

/// Find ways for buses along the roads of OpenStreetMap, in the order of `buses`.
fn connect_stops(
    roads: &Network,
    buses: &Buses,
    stops: &Stops,
    plane: Plane,
    tolerance: f64,
    report: &mut Report,
) -> Vec<Option<Way>> {
    let ways: Vec<Option<Way>> = buses
        .par_iter()
        .map(|((name, stops_of), _)| {
            let course = roads.connect(stops_of, name)?;
            let along = course.along.iter().map(|m| Some(m.round() as i64));
            let line = Line::new(&course.points, plane, tolerance)?;
            Some((line, stops_of.iter().copied().zip(along).collect()))
        })
        .collect();
    let metres = |(line, _): &Way| line.along[line.along.len() - 1] as f64 / 100.0;
    let without = buses.iter().zip(&ways).filter(|(_, way)| way.is_none());
    let without: Vec<_> = without.map(|(bus, _)| bus).collect();
    let left = without.iter().map(|(_, trips)| trips.len()).sum();
    if left > 0 {
        report.warnings.push(format!(
            "buses without a way along the roads of OpenStreetMap, which have no shape: {left}"
        ));
    }
    let served: BTreeSet<usize> = buses.keys().flat_map(|(_, stops)| stops).copied().collect();
    let far = stops.index.iter();
    let far = far.filter(|(_, index)| served.contains(index) && roads.is_far(**index));
    let mut far: Vec<String> = far.map(|(id, _)| id.clone()).collect();
    far.sort_unstable();
    report.bus = Some(BusCounts {
        trips: buses.values().map(Vec::len).sum(),
        trips_without_way: left,
        stop_patterns: buses.len(),
        stop_patterns_without_way: without.len(),
        kilometres: (ways.iter().flatten().map(metres).sum::<f64>() / 1000.0).round() as u64,
        stops_without_road: far,
    });
    ways
}

/// The IDs of all stops, by their number.
fn ids_of(stops: &Stops) -> Vec<&str> {
    let mut ids = vec![""; stops.list.len()];
    for (id, index) in &stops.index {
        ids[*index] = id;
    }
    ids
}

/// Find ways for trains along the tracks of an OpenStreetMap extract, in the order of
/// `trains`. The lines that they have so far are only guides.
fn find_ways(
    path: &Path,
    trains: &Trains,
    stops: &Stops,
    lines: &[Line],
    plane: Plane,
    tolerance: f64,
    report: &mut Report,
) -> Result<Vec<Option<Way>>> {
    let served: BTreeSet<usize> = trains
        .keys()
        .flat_map(|(_, stops)| stops)
        .copied()
        .collect();
    let places: Vec<(usize, LatLon)> = served
        .iter()
        .filter_map(|stop| Some((*stop, stops.list[*stop].position?)))
        .collect();
    let network = rail::load(path, plane, &places)?;
    // If buses or trams were found in the file, it is the right one, and only has no railways.
    let buses = report.bus.as_ref();
    let has_roads = buses.is_some_and(|bus| bus.trips_without_way < bus.trips);
    ensure!(
        !report.osm.is_empty() || has_roads || served.iter().any(|stop| !network.is_far(*stop)),
        "{} has no railway tracks near the stops of trains",
        path.display()
    );
    let found: Vec<Option<(Way, f64)>> = trains
        .par_iter()
        .map(|((line, stops_of), _)| {
            let positions = stops_of
                .iter()
                .filter_map(|stop| stops.list[*stop].position);
            let positions: Vec<LatLon> = positions.collect();
            let guide = line.and_then(|line| Guide::new(&lines[line].points, &positions, plane));
            let (course, away) = network.follow(stops_of, guide.as_ref())?;
            let along = course
                .along
                .iter()
                .map(|metres| Some(metres.round() as i64));
            let line = Line::new(&course.points, plane, tolerance)?;
            let served = stops_of.iter().copied().zip(along).collect();
            Some(((line, served), away))
        })
        .collect();
    let metres = |(line, _): &Way| line.along[line.along.len() - 1] as f64 / 100.0;
    let sum = |values: &dyn Fn(&(Way, f64)) -> f64| {
        (found.iter().flatten().map(values).sum::<f64>() / 1000.0).round() as u64
    };
    let far = stops
        .index
        .iter()
        .filter(|(_, index)| served.contains(index) && network.is_far(**index));
    let mut far: Vec<String> = far.map(|(id, _)| id.clone()).collect();
    far.sort_unstable();
    report.rail = Some(RailCounts {
        stop_patterns: found.len(),
        stop_patterns_without_way: found.iter().filter(|way| way.is_none()).count(),
        kilometres: sum(&|(way, _)| metres(way)),
        kilometres_away_from_shape: sum(&|(_, away)| *away),
        stops_without_track: far,
        ..RailCounts::default()
    });
    Ok(found.into_iter().map(|way| Some(way?.0)).collect())
}

/// Let trains use the ways that were found for them. A line is replaced by the first way that
/// it was the guide for, unless other trips still need it; all other ways are added. Returns
/// those that need an ID of their own, with the one that they should get if it is free.
fn use_ways(
    trains: &Trains,
    ways: Vec<Option<Way>>,
    ids: &[&str],
    names: &mut Vec<String>,
    lines: &mut Vec<Line>,
    patterns: &mut [Option<Pattern>],
) -> Vec<(usize, String)> {
    for (trips, _) in trains.values().zip(&ways).filter(|(_, way)| way.is_some()) {
        for trip in trips {
            patterns[*trip] = None;
        }
    }
    let mut needed: HashSet<usize> = patterns.iter().flatten().map(|p| p.0).collect();
    let mut unnamed = Vec::new();
    for (((guide, calls), trips), way) in trains.iter().zip(ways) {
        let Some((line, served)) = way else {
            continue;
        };
        let index = match guide {
            Some(guide) if needed.insert(*guide) => {
                lines[*guide] = line;
                *guide
            }
            _ => {
                let name = match guide {
                    Some(guide) => names[*guide].clone(),
                    None => format!("{}-{}", ids[calls[0]], ids[calls[calls.len() - 1]]),
                };
                unnamed.push((lines.len(), name));
                names.push(String::new());
                lines.push(line);
                lines.len() - 1
            }
        };
        for trip in trips {
            patterns[*trip] = Some((index, served.clone()));
        }
    }
    unnamed
}

fn sequence_of(row: &StringRecord, column: usize) -> Result<u32> {
    clean(&row[column])
        .parse()
        .with_context(|| format!("stop_times.txt: invalid stop_sequence in {row:?}"))
}

/// Seconds after midnight, or `None` if the time is left open.
fn time_of(row: &StringRecord, column: usize) -> Result<Option<i32>> {
    let text = clean(&row[column]);
    if text.is_empty() {
        return Ok(None);
    }
    let time = seconds(&text).with_context(|| format!("invalid time {text:?}"))?;
    Ok(Some(time))
}

/// The stops of a trip. Fails if one is unknown, or if the calls are not in a possible order.
fn check_calls(source: &Source, trip: &Trip, stops: &Stops) -> Result<Vec<String>> {
    let table = &source.tables["stop_times.txt"];
    let stop = table.require("stop_id")?;
    let sequence = table.require("stop_sequence")?;
    let arrival = table.require("arrival_time")?;
    let departure = table.require("departure_time")?;
    let mut ids = Vec::with_capacity(trip.found.calls);
    let mut calls = Vec::with_capacity(trip.found.calls);
    rows_of(table, &trip.found.stop_rows, |row| {
        let id = clean(&row[stop]);
        if !stops.dropped.contains(&*id) {
            ensure!(
                stops.index.contains_key(&*id),
                "stop {id} is not in stops.txt"
            );
            ids.push(id.into_owned());
            let times = [time_of(row, arrival)?, time_of(row, departure)?];
            calls.push((sequence_of(row, sequence)?, times));
        }
        Ok(())
    })?;
    calls.sort_unstable();
    let (mut previous, mut now) = (None, i32::MIN);
    for (sequence, times) in calls {
        ensure!(
            previous.replace(sequence) != Some(sequence),
            "stop_sequence {sequence} appears twice"
        );
        for time in times.into_iter().flatten() {
            ensure!(
                time >= now,
                "time goes backwards at stop_sequence {sequence}"
            );
            now = time;
        }
    }
    Ok(ids)
}

fn metres(centimetres: i64) -> String {
    format!("{}.{:02}", centimetres / 100, centimetres % 100)
}

/// Run `write` over all trips in parallel, keeping their order.
fn per_trip<'t>(
    trips: &'t [Trip],
    write: impl Fn(usize, &'t Trip, &mut Rows) -> Result<()> + Sync,
) -> Result<Vec<Rows>> {
    trips
        .par_chunks(TRIPS_PER_TASK)
        .enumerate()
        .map(|(chunk, trips)| {
            let mut rows = Rows::default();
            for (offset, trip) in trips.iter().enumerate() {
                write(chunk * TRIPS_PER_TASK + offset, trip, &mut rows)?;
            }
            Ok(rows)
        })
        .collect()
}

fn write_trips(
    sources: &[Source],
    config: &Config,
    trips: &[Trip],
    services: &BTreeMap<(String, Days), String>,
    geometry: &Geometry,
) -> Result<Output> {
    // Trains can have shapes even if the archives have none.
    let extra: &[&str] = if geometry.lines.is_empty() {
        &[]
    } else {
        &["shape_id"]
    };
    let layout = Layout::new(sources, "trips.txt", config, extra);
    let id = layout.column("trip_id").context("trips.txt: no trip_id")?;
    let service = layout
        .column("service_id")
        .context("trips.txt: no service_id")?;
    let route = layout
        .column("route_id")
        .context("trips.txt: no route_id")?;
    let shape = layout.column("shape_id");
    let rows = per_trip(trips, |index, trip, rows| {
        let table = &sources[trip.source].tables["trips.txt"];
        table.for_each_in(trip.found.row.clone(), |_, row| {
            let mut fields = layout.fields(trip.source, row);
            fields[id] = Cow::Borrowed(&trip.id);
            fields[route] = Cow::Borrowed(&trip.found.route);
            let key = (trip.found.service.clone(), trip.days.clone());
            fields[service] = Cow::Borrowed(&services[&key]);
            if let Some(shape) = shape {
                fields[shape] = geometry.trips[index]
                    .map_or("", |(line, _)| geometry.lines[line].0.as_str())
                    .into();
            }
            rows.push(fields.iter().map(|f| f.as_bytes()))
        })
    })?;
    Output::new("trips.txt", &layout.columns, rows)
}

fn write_stop_times(
    sources: &[Source],
    config: &Config,
    trips: &[Trip],
    stops: &Stops,
    geometry: &Geometry,
) -> Result<Output> {
    let name = "stop_times.txt";
    let layout = Layout::new(sources, name, config, &["shape_dist_traveled"]);
    let column = |name: &str| {
        layout
            .column(name)
            .with_context(|| format!("stop_times.txt: no {name}"))
    };
    let (id, stop, sequence) = (
        column("trip_id")?,
        column("stop_id")?,
        column("stop_sequence")?,
    );
    let distance = column("shape_dist_traveled")?;
    let rows = per_trip(trips, |index, trip, rows| {
        let mut records = Vec::with_capacity(trip.found.calls);
        rows_of(
            &sources[trip.source].tables[name],
            &trip.found.stop_rows,
            |row| {
                let fields: Vec<String> = layout
                    .fields(trip.source, row)
                    .into_iter()
                    .map(Cow::into_owned)
                    .collect();
                if stops.index.contains_key(&fields[stop]) {
                    records.push((fields[sequence].parse::<u32>()?, fields));
                }
                Ok(())
            },
        )?;
        records.sort_by_key(|record| record.0);
        let along = geometry.trips[index].map(|(_, placement)| &geometry.placements[placement]);
        for (call, (_, mut fields)) in records.into_iter().enumerate() {
            fields[id].clone_from(&trip.id);
            fields[distance] = along.map_or_else(String::new, |along| metres(along[call]));
            rows.push(&fields)?;
        }
        Ok(())
    })?;
    Output::new(name, &layout.columns, rows)
}

fn write_shapes(geometry: &Geometry) -> Result<Output> {
    let columns = [
        "shape_id",
        "shape_pt_lat",
        "shape_pt_lon",
        "shape_pt_sequence",
        "shape_dist_traveled",
    ];
    let rows = geometry
        .lines
        .par_iter()
        .map(|(id, line)| {
            let mut rows = Rows::default();
            for (index, (point, along)) in line.points.iter().zip(&line.along).enumerate() {
                rows.push([
                    id.clone(),
                    format!("{:.6}", point.0),
                    format!("{:.6}", point.1),
                    index.to_string(),
                    metres(*along),
                ])?;
            }
            Ok(rows)
        })
        .collect::<Result<_>>()?;
    Output::new("shapes.txt", &columns, rows)
}

fn write_calendar(services: &BTreeMap<(String, Days), String>) -> Result<Vec<Output>> {
    let mut by_name: Vec<(&String, &Days)> = services
        .iter()
        .map(|((_, days), name)| (name, days))
        .collect();
    by_name.sort();
    let (mut rows, mut exceptions) = (Rows::default(), Rows::default());
    for (name, days) in by_name {
        let pattern = calendar::describe(days).context("service without dates")?;
        let mut fields = vec![name.clone()];
        fields.extend(pattern.weekdays.map(|on| u8::from(on).to_string()));
        fields.extend([pattern.start.to_string(), pattern.end.to_string()]);
        rows.push(fields)?;
        for (day, added) in pattern.exceptions {
            let kind = if added { "1" } else { "2" };
            exceptions.push([name.as_str(), &day.to_string(), kind])?;
        }
    }
    let mut columns = vec!["service_id"];
    columns.extend(WEEKDAYS);
    columns.extend(["start_date", "end_date"]);
    let mut tables = vec![Output::new("calendar.txt", &columns, vec![rows])?];
    if exceptions.count > 0 {
        let columns = ["service_id", "date", "exception_type"];
        tables.push(Output::new(
            "calendar_dates.txt",
            &columns,
            vec![exceptions],
        )?);
    }
    Ok(tables)
}

fn write_feed_info(
    config: &Config,
    version: &str,
    trips_per_day: &BTreeMap<Day, usize>,
) -> Result<Output> {
    let day =
        |entry: Option<(&Day, &usize)>| entry.map_or_else(String::new, |(d, _)| d.to_string());
    let info = &config.feed_info;
    let mut rows = Rows::default();
    rows.push([
        info.publisher_name.as_str(),
        &info.publisher_url,
        &info.lang,
        &day(trips_per_day.first_key_value()),
        &day(trips_per_day.last_key_value()),
        version,
        &info.contact_url,
    ])?;
    let columns = [
        "feed_publisher_name",
        "feed_publisher_url",
        "feed_lang",
        "feed_start_date",
        "feed_end_date",
        "feed_version",
        "feed_contact_url",
    ];
    Output::new("feed_info.txt", &columns, vec![rows])
}

fn write_attribution(config: &Config, osm: bool) -> Result<Output> {
    let mut rows = Rows::default();
    let flag = |on| if on { "1" } else { "0" };
    for a in &config.attribution {
        rows.push([
            a.organization_name.as_str(),
            &a.url,
            flag(a.producer),
            flag(a.operator),
            flag(a.authority),
        ])?;
    }
    if osm {
        let [name, url] = OSM_ATTRIBUTION;
        rows.push([name, url, "0", "0", "0"])?;
    }
    let columns = [
        "organization_name",
        "attribution_url",
        "is_producer",
        "is_operator",
        "is_authority",
    ];
    // The published feeds and their tools use this name, not GTFS's attributions.txt.
    Output::new("attribution.txt", &columns, vec![rows])
}

/// The columns that identify a row, for tables where the newest row wins.
fn key_columns(name: &str, config: &Config) -> Option<Vec<String>> {
    let standard: &[&str] = match name {
        "agency.txt" => &["agency_id"],
        "fare_attributes.txt" => &["fare_id"],
        "fare_rules.txt" => &[
            "fare_id",
            "route_id",
            "origin_id",
            "destination_id",
            "contains_id",
        ],
        "routes.txt" => &["route_id"],
        "stops.txt" => &["stop_id"],
        _ => return config.tables.get(name).cloned(),
    };
    Some(standard.iter().map(|c| (*c).to_owned()).collect())
}

struct Copied {
    output: Output,
    left_out: usize,
    warning: Option<String>,
}

/// Copy a table whose rows belong to trips: each trip brings its own rows along.
fn copy_trip_table(
    sources: &[Source],
    config: &Config,
    name: &str,
    trips: &[Trip],
    routes: &Routes,
    present: &Present,
) -> Result<Copied> {
    let layout = Layout::new(sources, name, config, &[]);
    let id = layout
        .column("trip_id")
        .with_context(|| format!("{name}: no trip_id"))?;
    let references = References::new(&layout, name);
    let groups: ShapeRows = sources
        .par_iter()
        .map(|source| match source.tables.get(name) {
            Some(table) => table.groups(table.require("trip_id")?),
            None => Ok(HashMap::new()),
        })
        .collect::<Result<_>>()?;
    let left_out = std::sync::atomic::AtomicUsize::new(0);
    let rows = per_trip(trips, |_, trip, rows| {
        let Some(ranges) = groups[trip.source].get(&trip.found.id) else {
            return Ok(());
        };
        rows_of(&sources[trip.source].tables[name], ranges, |row| {
            let mut fields = layout.fields(trip.source, row);
            if let Some(route) = references.route {
                routes.rename(trip.source, &mut fields[route]);
            }
            if !references.hold(&fields, present) {
                left_out.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return Ok(());
            }
            fields[id] = Cow::Borrowed(&trip.id);
            rows.push(fields.iter().map(|f| f.as_bytes()))
        })
    })?;
    Ok(Copied {
        output: Output::new(name, &layout.columns, rows)?,
        left_out: left_out.into_inner(),
        warning: None,
    })
}

/// Copy a table where the newest row for each key wins.
fn copy_keyed_table(
    sources: &[Source],
    config: &Config,
    name: &str,
    services: &HashMap<&str, Vec<&str>>,
    routes: &Routes,
    present: &Present,
) -> Result<Copied> {
    let layout = Layout::new(sources, name, config, &[]);
    let references = References::new(&layout, name);
    let service = layout.column("service_id");
    let key = key_columns(name, config);
    let warning = key.is_none().then(|| {
        format!("{name} has no known key; copied every distinct row. Add it to [tables].")
    });
    let key: Vec<usize> = match key {
        Some(columns) => {
            let present = columns
                .iter()
                .filter_map(|c| layout.column(c))
                .collect::<Vec<_>>();
            // A feed with one agency need not give it an ID. Then every row is about that agency.
            ensure!(
                !present.is_empty() || name == "agency.txt",
                "{name}: missing key columns {columns:?}"
            );
            present
        }
        None => (0..layout.columns.len()).collect(),
    };
    let long_name = layout
        .column("route_long_name")
        .filter(|_| name == "routes.txt");
    let desc = layout.column("route_desc").filter(|_| name == "routes.txt");
    let coordinates =
        ["stop_lat", "stop_lon"].map(|c| layout.column(c).filter(|_| name == "stops.txt"));

    let mut seen = HashSet::new();
    let mut kept: Vec<Vec<String>> = Vec::new();
    let mut left_out = 0;
    for (index, source) in sources.iter().enumerate() {
        let Some(table) = source.tables.get(name) else {
            continue;
        };
        let mut rows = 0;
        table.for_each(|_, row| {
            rows += 1;
            ensure!(
                rows == 1 || !key.is_empty(),
                "{}: {name}: several agencies without an agency_id",
                source.name
            );
            let mut fields = layout.fields(index, row);
            if let Some(route) = references.route {
                routes.rename(index, &mut fields[route]);
            }
            if !seen.insert(
                key.iter()
                    .map(|c| fields[*c].to_string())
                    .collect::<Vec<_>>(),
            ) {
                return Ok(());
            }
            if !references.hold(&fields, present) {
                left_out += 1;
                return Ok(());
            }
            if let (Some(name), Some(desc)) = (long_name, desc) {
                let (new_name, new_desc) = route_names(&fields[name], &fields[desc]);
                fields[name] = new_name.into();
                fields[desc] = new_desc.into();
            }
            for column in coordinates.into_iter().flatten() {
                if let Ok(value) = fields[column].parse::<f64>() {
                    fields[column] = format!("{value:.6}").into();
                }
            }
            let fields: Vec<String> = fields.into_iter().map(Cow::into_owned).collect();
            let Some(service) = service else {
                kept.push(fields);
                return Ok(());
            };
            // One row for every service that the original was split into.
            match services.get(fields[service].as_str()) {
                Some(names) => kept.extend(names.iter().map(|name| {
                    let mut fields = fields.clone();
                    fields[service] = (*name).to_owned();
                    fields
                })),
                None => left_out += 1,
            }
            Ok(())
        })?;
    }
    kept.sort_by(|a, b| {
        let by_key = key.iter().map(|c| a[*c].cmp(&b[*c]));
        by_key
            .fold(std::cmp::Ordering::Equal, std::cmp::Ordering::then)
            .then_with(|| a.cmp(b))
    });
    let mut rows = Rows::default();
    for fields in kept {
        rows.push(&fields)?;
    }
    Ok(Copied {
        output: Output::new(name, &layout.columns, vec![rows])?,
        left_out,
        warning,
    })
}

/// Merge the sources, ordered newest first, into the tables of one feed.
pub fn merge(
    sources: &[Source],
    config: &Config,
    options: &Options,
    report: &mut Report,
) -> Result<Merged> {
    let stops = read_stops(sources, config)?;
    let routes = read_routes(sources, report)?;
    let found = (0..sources.len())
        .into_par_iter()
        .map(|index| read_trips(sources, index, &routes, &stops.dropped))
        .collect::<Result<Vec<_>>>()?;
    let mut trips = combine(sources, found, report);

    trips.retain(|trip| {
        let short = trip.found.calls < 2;
        let lost = !routes.ids.contains(&trip.found.route);
        report.dropped_trips.fewer_than_two_stops += usize::from(short);
        report.dropped_trips.unknown_route += usize::from(lost && !short);
        !short && !lost
    });

    // Stops in use, plus the stations they belong to.
    let mut used: HashSet<String> = trips
        .par_iter()
        .map(|trip| {
            let source = &sources[trip.source];
            check_calls(source, trip, &stops)
                .with_context(|| format!("{}: trip {}", source.name, trip.found.id))
        })
        .try_fold(
            HashSet::new,
            |mut all: HashSet<String>, ids: Result<Vec<String>>| {
                all.extend(ids?);
                anyhow::Ok(all)
            },
        )
        .try_reduce(HashSet::new, |mut a, b| {
            a.extend(b);
            Ok(a)
        })?;
    let mut open: Vec<String> = used.iter().cloned().collect();
    while let Some(id) = open.pop() {
        if let Some(index) = stops.index.get(&id) {
            let parent = &stops.list[*index].parent;
            if !parent.is_empty() && used.insert(parent.clone()) {
                open.push(parent.clone());
            }
        }
    }
    report.moved_stops = used
        .iter()
        .filter_map(|id| Some((id, stops.list[*stops.index.get(id)?].moved)))
        .filter(|(_, moved)| *moved > MOVED_STOP_M)
        .map(|(id, moved)| (id.clone(), moved.round() as u32))
        .collect();
    if !report.moved_stops.is_empty() {
        report.warnings.push(format!(
            "stops that moved more than {MOVED_STOP_M} m between archives, now at their newest place: {}",
            report.moved_stops.len()
        ));
    }
    let routes_in_use = trips.iter().map(|trip| trip.found.route.clone()).collect();
    let present = Present {
        agencies: agencies_in_use(sources, &routes, &routes_in_use)?,
        routes: routes_in_use,
        stops: used,
    };

    let pairs: BTreeSet<(String, Days)> = trips
        .iter()
        .map(|trip| (trip.found.service.clone(), trip.days.clone()))
        .collect();
    let services = calendar::name_services(&pairs);
    let mut split: HashMap<&str, Vec<&str>> = HashMap::new();
    for ((base, _), name) in &services {
        split.entry(base).or_default().push(name);
    }
    report.services = services.len();
    report.trips = trips.len();

    let mut trips_per_day: BTreeMap<Day, usize> = BTreeMap::new();
    for day in trips.iter().flat_map(|trip| &trip.days) {
        *trips_per_day.entry(*day).or_default() += 1;
    }

    let geometry = geometry(
        sources,
        &trips,
        &stops,
        &routes,
        config,
        options.osm.as_deref(),
        report,
    )?;
    let mut tables = write_calendar(&services)?;
    tables.push(write_feed_info(
        config,
        &options.feed_version,
        &trips_per_day,
    )?);
    if !config.attribution.is_empty() || options.osm.is_some() {
        tables.push(write_attribution(config, options.osm.is_some())?);
    }
    let (trip_table, stop_times) = rayon::join(
        || write_trips(sources, config, &trips, &services, &geometry),
        || write_stop_times(sources, config, &trips, &stops, &geometry),
    );
    tables.extend([trip_table?, stop_times?]);
    if !geometry.lines.is_empty() {
        tables.push(write_shapes(&geometry)?);
    }

    let names: BTreeSet<&String> = sources
        .iter()
        .flat_map(|source| source.tables.keys())
        .filter(|name| !GENERATED.contains(&name.as_str()) && *name != "trips.txt")
        .collect();
    let absent: Vec<&str> = config
        .tables
        .keys()
        .filter(|name| !names.contains(name))
        .map(String::as_str)
        .collect();
    ensure!(
        absent.is_empty() || absent.len() < config.tables.len(),
        "the archives have none of the tables listed in [tables]"
    );
    let copied = names
        .into_par_iter()
        .map(|name| {
            let by_trip = sources
                .iter()
                .filter_map(|source| source.tables.get(name))
                .any(|table| table.column("trip_id").is_some());
            if by_trip {
                copy_trip_table(sources, config, name, &trips, &routes, &present)
            } else {
                copy_keyed_table(sources, config, name, &split, &routes, &present)
            }
        })
        .collect::<Result<Vec<_>>>()?;
    report.warnings.extend(
        absent
            .iter()
            .map(|name| format!("{name} is listed in [tables] but no archive has it")),
    );
    for table in copied {
        if table.left_out > 0 {
            report
                .rows_left_out
                .insert(table.output.name.clone(), table.left_out);
        }
        report.warnings.extend(table.warning);
        tables.push(table.output);
    }
    tables.sort_by(|a, b| a.name.cmp(&b.name));
    report.trips_per_day = trips_per_day
        .iter()
        .map(|(day, n)| (day.iso(), *n))
        .collect();
    report.tables = tables.iter().map(|t| (t.name.clone(), t.rows)).collect();
    Ok(Merged { trips, tables })
}
