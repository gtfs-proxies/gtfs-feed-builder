# gtfs-feed-builder

Builds one correct GTFS feed from several archives that each cover different dates.

It was written for [ZTM Katowice](https://github.com/gtfs-proxies/24-ZTM-Katowice), which
publishes a batch of archives every day, each covering a few days. The archives reuse
service IDs as day types: `4` is "a weekday without school" in all of them, but stands for
different trips and dates in each. Merging them by `service_id`, as GTFS tools usually do,
loses whole days or shows several timetables at once.

## Usage

```
gtfs-feed-builder --config feed.toml --output feed.zip \
    --feed-version 2026.238 --keep-past-days 7 --require-days 7 \
    --report report.json original/*.zip
```

`--help` lists all options. Releases contain a static binary for x86-64 Linux and its
SHA-256 checksum.

The build fails, and leaves an existing output file alone, if:

- any of the next `--require-days` dates has no trips;
- a date has less than a third of the trips that some archive lists for it, which means that
  the newest archive is incomplete. Leave out the archive that is wrong to build anyway;
- an archive has malformed rows;
- a trip calls at an unknown stop, repeats a `stop_sequence`, or goes back in time.

## How archives are merged

1. **Every date belongs to one archive:** the one with the highest file name that has trips on
   that date. File names must therefore sort by age. If the newest batch is incomplete, older
   archives fill the remaining dates.
2. **A trip runs on a date only if that date's archive says so.** The same trip in several
   archives becomes one trip that runs on all of their dates.
3. **Services are named last.** A service with one set of dates keeps its ID. Otherwise each
   set gets its own service, named after its first date: `4_20261228`. Every service has
   exactly one row in `calendar.txt`.
4. **The same ID with different content is kept twice.** The newest trip, shape or route keeps
   the ID, older versions become `ID~2`, `ID~3`. Trips differ if their route, service, stops,
   times, headsigns or block do. Routes differ if their number or type does, but not if only
   the long name or description does.
5. **For other tables, the newest row wins.** Rows about trips, stops, routes or services that
   are no longer in the feed are left out, and so are agencies that nothing refers to.
   Without `agency_id`, which a feed with one agency may leave out, the newest agency wins.

Stops always get their newest position. The report lists those that were more than 100 m away
in an older archive as `moved_stops`: a stop may have moved, or its ID may have been reused.
Trips whose service is not in their archive's calendar have no dates. They are left out and
counted as `unknown_service`.

Archives that decide no date any more are listed in the report as `unused_archives` and can be
deleted.

## Other clean-up

- Shapes are simplified, equal ones are shared, and stop distances along the shape are
  computed in metres. The distances in the source only help to choose between passes when a
  line crosses or retraces itself.
- Invisible characters are removed, and ALL CAPS route names get normal casing based on the
  route description.
- `feed_info.txt` and `attribution.txt` are generated.
- Overlapping trips in a block are counted in the report, not changed.

The same archives and options always give the same bytes.

## Shapes from OpenStreetMap

With `--osm FILE`, shapes follow the roads and tram tracks of an OpenStreetMap extract, such
as one from [Geofabrik](https://download.geofabrik.de/europe/poland.html):

```
curl -LO https://download.geofabrik.de/europe/poland/slaskie-latest.osm.pbf
gtfs-feed-builder --osm slaskie-latest.osm.pbf --config feed.toml --output feed.zip original/*.zip
```

- The path of every bus, trolleybus and tram shape is the connected way through the network,
  in the permitted direction, that fits best to the shape from start to end. The source's
  shape decides where a vehicle goes; OpenStreetMap only decides where exactly the road is.
- Shapes are often too rough to tell a road from the one next to it. These hints decide:
  - **Stops.** The path passes the `stop_position` on the road that belongs to a stop. It is
    found by `gtfs:stop_id`, which has to match the feed's `stop_id`, either on the position
    itself or on the platform that a route lists after it. Where the map has the feed's
    `stop_code` in another tag, such as `ref`, name that tag as `stop_code_tag` in `feed.toml`.
    A code that several stops share is not used, and neither is an ID or code more than 100 m
    away from the stop. Stops without a known position are served from the nearest road.
    `stop_code_tag` can list several tags, separated by commas and the most important first.
    `gtfs:stop_id` comes before all of them. The first tag that can be used decides which stop
    a position or platform belongs to, and what is found by a later tag is only used for stops
    that no earlier tag gives a position.
  - **Doors.** They are on the right, so a stop belongs to the road and direction that have
    it on their right side. Where a line passes a stop twice, this also decides which time it
    stops there.
  - **Routes.** Roads on a route relation of the same line are preferred, then roads on any
    route and those that only buses may use. A shape that clearly runs elsewhere still wins,
    because routes can be out of date.
  - **Gaps.** Where the path would leave the road although a route relation of the same line goes
    on, the path takes the way of the relation. Then the shape often shows a road that is gone,
    for example because a roundabout has replaced it. This is only done if the path is off the
    relation for at most 500 m, if the way is not much longer or shorter, and if it passes all
    stops there. If the relations of the line do not close a gap, roads on any route are tried,
    for at most 300 m. But a shape along such a road against its one-way direction is kept,
    because roadworks can put both directions on one side of a street.
  - **Turns.** Turning on the spot, detours through side streets and turns that are forbidden
    for buses are avoided.
- Where no road is within about 20 m, or no track within about 45 m, and no route relation
  closes the gap, the source's line is kept. The report counts these kilometres as
  `kilometres_kept`, and as `stops_missed` how many of the known stop positions a shape does
  not pass.
- Trains, and buses without a shape, are described below. Other kinds of vehicles, and shapes
  that buses or trams share with another kind, are left alone. Trips, times and stops never
  change; the distances of stops along the shape are computed again.
- The extract has to cover the whole feed. Outside of it, shapes are kept as they are.

### Buses without a shape

Some feeds have no shapes. Their buses get the fastest way along the roads from stop to stop:

- Small roads are slower than main roads, and turns cost time. Roads on a route relation of the
  same line are preferred, then roads on any route.
- A stop belongs to the closest road within 60 m, or within 250 m if there is none, and to the
  direction that has it on the right side. If that is far, the bus stops on the other side.
- Buses turn back on the spot only where they have to, such as at the end of a village without
  a loop. Forbidden turns are avoided.
- Roads under construction count as closed. They are used only if everything else is much
  longer, because the timetable can still have buses there.
- If a stop has no road, or if the way to it is far longer than the straight line, the trip has
  no shape. The report counts these as `trips_without_way` under `bus`, and lists
  `stops_without_road`.
- New shapes are named after their first and last stop: `A-C`, `A-C~2`.

This is a guess: where two ways are about as good, it can choose the wrong one. To measure it, the
shapes of the Katowice and Wrocław feeds were hidden and built again from the stops alone. Of the
hidden shapes, 98.7% (Katowice) and 99.3% (Wrocław) of the kilometres were within 25 m of the new
ones, not counting the first and last 100 m. Most lines there have a route in OpenStreetMap. In a
smaller sample without using these routes, it was 98.5% and 98.9%.

### Trains

Railway feeds often have no shapes, or ones that only connect the stations. So trains
(`route_type` 2 and 100 to 117) get the shortest way along the railway tracks from stop to
stop, whether they have a shape or not:

- Trains do not turn sharply, and they turn back only at a stop. They avoid yards, sidings and
  industrial tracks, and keep to the right unless `railway:preferred_direction` says otherwise.
- **A shape in the feed is a guide.** Tracks away from it count double, so it decides between
  two lines even if it is drawn roughly. It is ignored if it only connects the stops.
- A stop belongs to the tracks within 250 m. If one has none, or if the way to it is far
  longer than the straight line, the trip keeps the shape it had, or none. Replacement buses
  that the feed lists as trains are typical. The report counts them as `trips_without_way`
  and lists `stops_without_track`.
- New shapes are named after their first and last stop: `A-C`, `A-C~2`. If a shape of the feed
  was the guide for several sequences of stops, the first keeps its ID.

Trains often leave the area of one extract. Only the tracks are needed, so a small file can be
made from larger ones with [osmium](https://osmcode.org/osmium-tool/):

```
osmium tags-filter poland-latest.osm.pbf w/railway=rail,light_rail,narrow_gauge -o rail.osm.pbf
```

### Licence

The shapes are then data from OpenStreetMap, under the
[ODbL](https://www.openstreetmap.org/copyright). The build adds "OpenStreetMap contributors"
to `attribution.txt`. Whoever publishes the feed has to offer its shapes under the same licence.

## Configuration

Rules for one feed live in a `feed.toml`, kept in the repository that publishes the feed.

```toml
[feed_info]
publisher_name = "GTFS Proxies (ZTM Katowice)"
publisher_url = "https://github.com/gtfs-proxies"
lang = "pl"
contact_url = "https://github.com/gtfs-proxies/24-ZTM-Katowice" # optional

[[attribution]]
organization_name = "GZM ZTM"
url = "https://otwartedane.metropoliagzm.pl"
producer = true # also: operator, authority

# Stops that are not for passengers. All conditions of a rule must hold, ignoring case in
# names: code_prefix, name_prefix, name_contains.
[[drop_stops]]
name_contains = "[tech]"

# Key columns of tables outside the GTFS specification. Tables with a trip_id need none.
# The build fails if the archives have none of these tables.
[tables]
"stops_ext.txt" = ["stop_id"]

[drop_columns]
"stop_times.txt" = ["timepoint"]

[shapes]
tolerance_m = 0.64            # how far a simplified shape may stray
source_distance_unit_m = 1000 # the source's shape_dist_traveled is in kilometres

[osm] # only for --osm
# The tags of stops and platforms that have the stop_code, the most important first.
stop_code_tag = "gtfs:stop_code:PL-24-ZTM-Katowice, ref"
```

## Development

```
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test                      # one test needs python3 (3.11 or later)
```

`tests/check_feed.py` compares a real feed with its archives. It shares no code with the
program, so it does not repeat its mistakes:

```
python3 tests/check_feed.py --config feed.toml --from 2026-12-17 feed.zip original/*.zip
```

### Checking a feed with live positions

[`tools/live-check`](tools/live-check/README.md) collects live vehicle positions and lists the
places where vehicles do not follow the shapes of a feed. It works for any feed whose operator
publishes positions, also for one that was not built with this program, and can compare several
feeds and OpenStreetMap with the same positions.

To release, set the version in `Cargo.toml`, run a build to update `Cargo.lock`, commit, and
push a tag such as `v0.1.0`.
