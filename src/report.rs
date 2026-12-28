//! What the build did, for logs and for the publishing workflow.

use std::collections::BTreeMap;

use serde::Serialize;

#[derive(Debug, Default, Serialize)]
pub struct Report {
    pub feed_version: String,
    /// Archives in use, newest first, with the dates each one was chosen for.
    pub archives: Vec<ArchiveUse>,
    /// Archives that no longer decide any date and can be deleted.
    pub unused_archives: Vec<String>,
    pub trips_per_day: BTreeMap<String, usize>,
    pub trips: usize,
    pub services: usize,
    pub trips_with_several_versions: usize,
    pub shapes_with_several_versions: usize,
    pub routes_with_several_versions: usize,
    pub dropped_trips: DroppedTrips,
    pub trips_overlapping_in_block: usize,
    /// Stops whose position differs between archives, with the distance in metres.
    pub moved_stops: BTreeMap<String, u32>,
    pub shapes: ShapeCounts,
    /// How shapes were moved onto OpenStreetMap, if that was asked for.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub osm: BTreeMap<&'static str, OsmCounts>,
    /// The ways of buses without a shape along the roads of OpenStreetMap, if that was asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bus: Option<BusCounts>,
    /// The ways of trains along the tracks of OpenStreetMap, if that was asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rail: Option<RailCounts>,
    pub stop_patterns: usize,
    pub stop_patterns_far_from_shape: usize,
    /// Rows about stops, routes, services or agencies that are not in the feed.
    pub rows_left_out: BTreeMap<String, usize>,
    /// Rows written, by table.
    pub tables: BTreeMap<String, usize>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct ArchiveUse {
    pub name: String,
    pub days: Vec<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct DroppedTrips {
    pub fewer_than_two_stops: usize,
    pub unknown_route: usize,
    /// The service is not in the calendar of the trip's archive.
    pub unknown_service: usize,
}

#[derive(Debug, Default, Serialize)]
pub struct ShapeCounts {
    pub source: usize,
    pub source_points: usize,
    pub without_length: usize,
    pub written: usize,
    pub written_points: usize,
}

/// Shapes of one kind of vehicle that were compared with OpenStreetMap.
#[derive(Debug, Default, Serialize)]
pub struct OsmCounts {
    pub shapes: usize,
    /// Shapes that follow roads or tracks from start to end.
    pub shapes_fully_moved: usize,
    pub kilometres: u64,
    /// Kilometres without a suitable road or track nearby, where the source's line was kept.
    pub kilometres_kept: u64,
    /// Calls at stops whose place on the road or track is in the map, counted once per shape.
    pub stops_with_known_place: usize,
    /// Those that the shape does not pass at that place.
    pub stops_missed: usize,
}

/// Trips by bus without a shape, which follow the roads of OpenStreetMap from stop to stop.
#[derive(Debug, Default, Serialize)]
pub struct BusCounts {
    pub trips: usize,
    /// Trips without a plausible way along the roads. They have no shape.
    pub trips_without_way: usize,
    /// Different sequences of stops, counted once per line.
    pub stop_patterns: usize,
    pub stop_patterns_without_way: usize,
    /// Kilometres of all ways that were found, counted once per line and sequence of stops.
    pub kilometres: u64,
    /// IDs of the stops that have no road near them.
    pub stops_without_road: Vec<String>,
}

/// Trips by rail, which follow the tracks of OpenStreetMap from stop to stop.
#[derive(Debug, Default, Serialize)]
pub struct RailCounts {
    pub trips: usize,
    /// Trips without a plausible way along the tracks. They keep the source's shape, if any.
    pub trips_without_way: usize,
    /// Different sequences of stops, counted once per shape of the source.
    pub stop_patterns: usize,
    pub stop_patterns_without_way: usize,
    /// Kilometres of all ways that were found, counted once per sequence of stops.
    pub kilometres: u64,
    /// Those that are not near the source's shape, if it does more than connect the stops.
    pub kilometres_away_from_shape: u64,
    /// IDs of the stops that have no track near them.
    pub stops_without_track: Vec<String>,
}
