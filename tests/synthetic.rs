//! Builds small feeds end to end and checks what a passenger would see.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::PathBuf;

use gtfs_feed_builder::{Config, Day, Options, Report, build};
use tempfile::TempDir;

const CONFIG: &str = r#"
[feed_info]
publisher_name = "Test publisher"
publisher_url = "https://example.com"
lang = "pl"

[[attribution]]
organization_name = "Operator"
url = "https://example.com/operator"
operator = true

[[drop_stops]]
code_prefix = "GR"
name_prefix = "granica"

[[drop_stops]]
name_contains = "[tech]"

[shapes]
source_distance_unit_m = 1000
"#;

const WEEKDAYS: &str = "monday,tuesday,wednesday,thursday,friday,saturday,sunday";
const DAILY: &str = "1,1,1,1,1,1,1";

type Row = BTreeMap<String, String>;

#[derive(Clone)]
struct Archive {
    name: &'static str,
    tables: BTreeMap<String, String>,
}

/// An archive with three stops on a straight street, one route and one shape.
fn archive(name: &'static str) -> Archive {
    Archive {
        name,
        tables: BTreeMap::new(),
    }
    .table("agency.txt", "agency_id,agency_name\n1,ZTM\n")
    .table(
        "routes.txt",
        "route_id,agency_id,route_short_name,route_long_name,route_desc,route_type\n\
         R1,1,1,Linia,,3\n",
    )
    .table(
        "stops.txt",
        "stop_id,stop_code,stop_name,stop_lat,stop_lon\n\
         A,1,Alfa,50.25,19.00\nB,2,Beta,50.25,19.01\nC,3,Gamma,50.25,19.02\n",
    )
    .table(
        "shapes.txt",
        "shape_id,shape_pt_sequence,shape_pt_lat,shape_pt_lon\n\
         S1,1,50.25,19.00\nS1,2,50.25,19.01\nS1,3,50.25,19.02\n",
    )
    .table(
        "calendar.txt",
        &format!("service_id,{WEEKDAYS},start_date,end_date\n"),
    )
    .table(
        "trips.txt",
        "route_id,service_id,trip_id,trip_headsign,direction_id,block_id,shape_id\n",
    )
    .table(
        "stop_times.txt",
        "trip_id,arrival_time,departure_time,stop_id,stop_sequence,pickup_type,drop_off_type,\
         shape_dist_traveled\n",
    )
}

impl Archive {
    fn table(mut self, name: &str, text: &str) -> Self {
        self.tables.insert(name.into(), text.into());
        self
    }

    fn append(mut self, name: &str, text: &str) -> Self {
        self.tables.get_mut(name).unwrap().push_str(text);
        self
    }

    fn service(self, id: &str, flags: &str, start: &str, end: &str) -> Self {
        self.append("calendar.txt", &format!("{id},{flags},{start},{end}\n"))
    }

    /// A trip on route R1 calling at `stops`, five minutes apart from `hour` o'clock.
    fn trip(self, id: &str, service: &str, hour: u32, stops: &[&str]) -> Self {
        let mut archive = self.append(
            "trips.txt",
            &format!("R1,{service},{id},Gamma,0,block-{id},S1\n"),
        );
        for (index, stop) in stops.iter().enumerate() {
            let time = format!("{hour:02}:{:02}:00", index * 5);
            let row = format!("{id},{time},{time},{stop},{index},0,0,\n");
            archive = archive.append("stop_times.txt", &row);
        }
        archive
    }
}

struct Bench {
    dir: TempDir,
    config: String,
    today: &'static str,
    keep_past_days: u16,
    require_days: u16,
    osm: Option<PathBuf>,
}

struct Feed {
    tables: BTreeMap<String, Vec<u8>>,
    report: Report,
}

fn bench(today: &'static str) -> Bench {
    Bench {
        dir: TempDir::new().unwrap(),
        config: CONFIG.into(),
        today,
        keep_past_days: 0,
        require_days: 1,
        osm: None,
    }
}

/// The tags and points (latitude, longitude) of a road or something else.
type OsmWay<'a> = (&'a [(&'a str, &'a str)], &'a [(f64, f64)]);

/// The tags and members (type, ID and role) of a relation. The types are 0 for nodes and 1 for
/// ways. Ways, and the points of all ways, are numbered from 1.
type OsmRelation<'a> = (&'a [(&'a str, &'a str)], &'a [(u64, i64, &'a str)]);

/// An uncompressed `.osm.pbf` file. `stops` are the numbers of points where vehicles stop.
fn osm_file(ways: &[OsmWay], stops: &[i64], relations: &[OsmRelation]) -> Vec<u8> {
    fn varint(mut value: u64) -> Vec<u8> {
        let mut bytes = Vec::new();
        while value > 127 {
            bytes.push(value as u8 | 128);
            value >>= 7;
        }
        bytes.push(value as u8);
        bytes
    }
    fn number(field: u64, value: u64) -> Vec<u8> {
        [varint(field << 3), varint(value)].concat()
    }
    fn bytes(field: u64, value: &[u8]) -> Vec<u8> {
        [&varint(field << 3 | 2), &varint(value.len() as u64), value].concat()
    }
    let signed = |value: i64| ((value << 1) ^ (value >> 63)) as u64;
    let block = |kind: &str, content: &[u8]| {
        let blob = bytes(1, content);
        let header = [bytes(1, kind.as_bytes()), number(3, blob.len() as u64)].concat();
        [(header.len() as u32).to_be_bytes().to_vec(), header, blob].concat()
    };
    let (mut strings, mut group, mut node) = (vec![String::new()], Vec::new(), 0);
    let mut text = |text: &str| {
        strings.push(text.into());
        varint(strings.len() as u64 - 1)
    };
    for (id, (tags, points)) in (1..).zip(ways) {
        let keys: Vec<u8> = tags.iter().flat_map(|(key, _)| text(key)).collect();
        let values: Vec<u8> = tags.iter().flat_map(|(_, value)| text(value)).collect();
        let mut nodes = Vec::new();
        for (index, (lat, lon)) in points.iter().enumerate() {
            node += 1;
            let degrees = |value: f64| signed((value * 1e7).round() as i64);
            let place = [number(8, degrees(*lat)), number(9, degrees(*lon))].concat();
            let mut content = [number(1, signed(node)), place].concat();
            if stops.contains(&node) {
                content.extend(bytes(2, &text("public_transport")));
                content.extend(bytes(3, &text("stop_position")));
            }
            group.extend(bytes(1, &content));
            // Each node is given as the difference to the one before.
            nodes.extend(varint(signed(if index == 0 { node } else { 1 })));
        }
        let way = [
            number(1, id),
            bytes(2, &keys),
            bytes(3, &values),
            bytes(8, &nodes),
        ];
        group.extend(bytes(3, &way.concat()));
    }
    for (id, (tags, members)) in (1..).zip(relations) {
        let keys: Vec<u8> = tags.iter().flat_map(|(key, _)| text(key)).collect();
        let values: Vec<u8> = tags.iter().flat_map(|(_, value)| text(value)).collect();
        let roles: Vec<u8> = members.iter().flat_map(|(_, _, role)| text(role)).collect();
        let (mut ids, mut before) = (Vec::new(), 0);
        for (_, member, _) in *members {
            ids.extend(varint(signed(member - before)));
            before = *member;
        }
        let kinds: Vec<u8> = members.iter().flat_map(|m| varint(m.0)).collect();
        let relation = [
            number(1, id),
            bytes(2, &keys),
            bytes(3, &values),
            bytes(8, &roles),
            bytes(9, &ids),
            bytes(10, &kinds),
        ];
        group.extend(bytes(4, &relation.concat()));
    }
    let strings: Vec<u8> = strings
        .iter()
        .flat_map(|s| bytes(1, s.as_bytes()))
        .collect();
    [
        block("OSMHeader", &bytes(4, b"OsmSchema-V0.6")),
        block("OSMData", &[bytes(1, &strings), bytes(2, &group)].concat()),
    ]
    .concat()
}

impl Bench {
    fn osm(self, ways: &[OsmWay]) -> Self {
        self.osm_with_stops(ways, &[], &[])
    }

    fn osm_with_stops(mut self, ways: &[OsmWay], stops: &[i64], routes: &[OsmRelation]) -> Self {
        let path = self.dir.path().join("area.osm.pbf");
        fs::write(&path, osm_file(ways, stops, routes)).unwrap();
        self.osm = Some(path);
        self
    }

    fn output(&self) -> PathBuf {
        self.dir.path().join("feed.zip")
    }

    fn build(&self, archives: &[Archive]) -> anyhow::Result<Feed> {
        let config = self.dir.path().join("feed.toml");
        fs::write(&config, &self.config)?;
        let mut inputs = Vec::new();
        for archive in archives {
            let path = self.dir.path().join(archive.name);
            let mut zip = zip::ZipWriter::new(File::create(&path)?);
            for (name, text) in &archive.tables {
                zip.start_file(name, zip::write::SimpleFileOptions::default())?;
                zip.write_all(text.as_bytes())?;
            }
            zip.finish()?;
            inputs.push(path);
        }
        let report = build(
            &Options {
                inputs,
                output: self.output(),
                feed_version: "2026.1".into(),
                today: Day::parse(self.today)?,
                keep_past_days: self.keep_past_days,
                require_days: self.require_days,
                osm: self.osm.clone(),
            },
            &Config::load(&config)?,
        )?;
        let mut zip = zip::ZipArchive::new(File::open(self.output())?)?;
        let mut tables = BTreeMap::new();
        for index in 0..zip.len() {
            let mut member = zip.by_index(index)?;
            let name = member.name()?.into_owned();
            let mut data = Vec::new();
            member.read_to_end(&mut data)?;
            tables.insert(name, data);
        }
        Ok(Feed { tables, report })
    }

    fn error(&self, archives: &[Archive]) -> String {
        match self.build(archives) {
            Ok(_) => panic!("the build should have failed"),
            Err(error) => format!("{error:#}"),
        }
    }
}

impl Feed {
    fn rows(&self, table: &str) -> Vec<Row> {
        let Some(data) = self.tables.get(table) else {
            return Vec::new();
        };
        let data = data
            .strip_prefix(b"\xEF\xBB\xBF")
            .expect("a byte order mark");
        csv::Reader::from_reader(data)
            .deserialize()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// The values of some columns, joined with a space.
    fn values(&self, table: &str, columns: &[&str]) -> Vec<String> {
        let join = |row: &Row| {
            let values: Vec<&str> = columns.iter().map(|c| row[*c].as_str()).collect();
            values.join(" ")
        };
        self.rows(table).iter().map(join).collect()
    }

    /// The dates of each trip, worked out from the written calendar tables.
    fn dates(&self) -> BTreeMap<String, Vec<String>> {
        let mut services: BTreeMap<String, BTreeSet<Day>> = BTreeMap::new();
        for row in self.rows("calendar.txt") {
            let day = |name: &str| Day::parse(&row[name]).unwrap();
            let days = (day("start_date").0..=day("end_date").0)
                .map(Day)
                .filter(|d| row[WEEKDAYS.split(',').nth(d.weekday()).unwrap()] == "1")
                .collect();
            let previous = services.insert(row["service_id"].clone(), days);
            assert!(previous.is_none(), "two calendar rows for one service");
        }
        for row in self.rows("calendar_dates.txt") {
            let day = Day::parse(&row["date"]).unwrap();
            let days = services.get_mut(&row["service_id"]).unwrap();
            let changed = match row["exception_type"].as_str() {
                "1" => days.insert(day),
                _ => days.remove(&day),
            };
            assert!(changed, "a pointless exception");
        }
        self.rows("trips.txt")
            .iter()
            .map(|trip| {
                let days = services[&trip["service_id"]].iter();
                (trip["trip_id"].clone(), days.map(|d| d.iso()).collect())
            })
            .collect()
    }
}

fn dates(expected: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
    let owned = |days: &[&str]| days.iter().map(|d| (*d).to_owned()).collect();
    expected
        .iter()
        .map(|(trip, days)| ((*trip).to_owned(), owned(days)))
        .collect()
}

const ABC: &[&str] = &["A", "B", "C"];

/// The bug this program exists for: "4" is a day type, not one service.
#[test]
fn a_service_id_reused_for_other_dates_keeps_both_timetables() {
    let first = archive("schedule_1.zip")
        .table("service_ext.txt", "service_id,service_name\n4,Ferie\n")
        .service("4", DAILY, "20261228", "20261230")
        .trip("4_1", "4", 6, ABC)
        .trip("4_2", "4", 7, ABC);
    let second = archive("schedule_2.zip")
        .table("service_ext.txt", "service_id,service_name\n4,Ferie\n")
        .service("4", DAILY, "20270104", "20270105")
        .trip("4_1", "4", 6, ABC)
        .trip("4_3", "4", 8, ABC);

    let feed = bench("2026-12-28").build(&[first, second]).unwrap();

    let (early, late) = (
        ["2026-12-28", "2026-12-29", "2026-12-30"],
        ["2027-01-04", "2027-01-05"],
    );
    let both = [&early[..], &late[..]].concat();
    assert_eq!(
        feed.dates(),
        dates(&[("4_1", &both), ("4_2", &early), ("4_3", &late)])
    );
    // Each part of the split service keeps its name.
    let services = feed.values("calendar.txt", &["service_id"]);
    assert_eq!(services.len(), 3);
    assert_eq!(feed.values("service_ext.txt", &["service_id"]), services);
}

#[test]
fn a_partial_batch_is_filled_from_the_previous_one() {
    let old = archive("schedule_1.zip")
        .service("4", DAILY, "20261228", "20261231")
        .trip("4_1", "4", 6, ABC)
        .trip("4_cancelled", "4", 7, ABC);
    let new = archive("schedule_2.zip")
        .service("4", DAILY, "20261228", "20261229")
        .trip("4_1", "4", 6, ABC)
        .trip("4_added", "4", 8, ABC);
    let mut bench = bench("2026-12-28");
    bench.require_days = 4;

    let feed = bench.build(&[old, new]).unwrap();

    assert_eq!(
        feed.dates(),
        dates(&[
            (
                "4_1",
                &["2026-12-28", "2026-12-29", "2026-12-30", "2026-12-31"]
            ),
            ("4_added", &["2026-12-28", "2026-12-29"]),
            ("4_cancelled", &["2026-12-30", "2026-12-31"]),
        ])
    );
}

#[test]
fn calendar_exceptions_add_and_remove_dates() {
    let source = archive("schedule_1.zip")
        .service("W", "1,1,1,1,1,0,0", "20261228", "20270110")
        .table(
            "calendar_dates.txt",
            "service_id,date,exception_type\n\
             W,20270101,2\nW,20270106,2\nH,20270101,1\nH,20270106,1\n",
        )
        .trip("work", "W", 6, ABC)
        .trip("holiday", "H", 9, ABC);

    let feed = bench("2026-12-28").build(&[source]).unwrap();

    assert_eq!(
        feed.dates(),
        dates(&[
            ("holiday", &["2027-01-01", "2027-01-06"]),
            (
                "work",
                &[
                    "2026-12-28",
                    "2026-12-29",
                    "2026-12-30",
                    "2026-12-31",
                    "2027-01-04",
                    "2027-01-05",
                    "2027-01-07",
                    "2027-01-08",
                ]
            ),
        ])
    );
    assert_eq!(
        feed.values(
            "feed_info.txt",
            &["feed_start_date", "feed_end_date", "feed_version"]
        ),
        ["20261228 20270108 2026.1"]
    );
}

#[test]
fn a_trip_id_reused_for_another_timetable_becomes_two_trips() {
    let ext = "trip_id,operator_id\nT,";
    let old = archive("schedule_1.zip")
        .table("trips_ext.txt", &format!("{ext}old\n"))
        .service("4", DAILY, "20261228", "20261228")
        .trip("T", "4", 6, ABC);
    let new = archive("schedule_2.zip")
        .table("trips_ext.txt", &format!("{ext}new\n"))
        .service("4", DAILY, "20261229", "20261229")
        .trip("T", "4", 9, &["A", "C"]);

    let feed = bench("2026-12-28").build(&[old, new]).unwrap();

    assert_eq!(
        feed.dates(),
        dates(&[("T", &["2026-12-29"]), ("T~2", &["2026-12-28"])])
    );
    assert_eq!(
        feed.values("stop_times.txt", &["trip_id", "departure_time", "stop_id"]),
        [
            "T 09:00:00 A",
            "T 09:05:00 C",
            "T~2 06:00:00 A",
            "T~2 06:05:00 B",
            "T~2 06:10:00 C",
        ]
    );
    assert_eq!(
        feed.values("trips_ext.txt", &["trip_id", "operator_id"]),
        ["T new", "T~2 old"]
    );
    assert_eq!(feed.report.trips_with_several_versions, 1);
}

#[test]
fn a_shape_id_reused_for_another_line_becomes_two_shapes() {
    let old = archive("schedule_1.zip")
        .service("4", DAILY, "20261228", "20261228")
        .trip("T1", "4", 6, ABC);
    let new = archive("schedule_2.zip")
        .table(
            "shapes.txt",
            "shape_id,shape_pt_sequence,shape_pt_lat,shape_pt_lon\n\
             S1,1,50.25,19.00\nS1,2,50.26,19.01\nS1,3,50.25,19.02\n",
        )
        .service("5", DAILY, "20261229", "20261229")
        .trip("T2", "5", 6, ABC);

    let feed = bench("2026-12-28").build(&[old, new]).unwrap();

    assert_eq!(
        feed.values("trips.txt", &["trip_id", "shape_id"]),
        ["T1 S1~2", "T2 S1"]
    );
    // The straight line needs only its ends, the detour needs all three points.
    assert_eq!(
        feed.values("shapes.txt", &["shape_id", "shape_pt_lat"]),
        [
            "S1 50.250000",
            "S1 50.260000",
            "S1 50.250000",
            "S1~2 50.250000",
            "S1~2 50.250000",
        ]
    );
}

/// Two archives that call different lines R1, with every table that refers to routes.
fn archives_reusing_a_route_id() -> [Archive; 2] {
    let routes = "route_id,agency_id,route_short_name,route_long_name,route_desc,route_type\n";
    [
        ("schedule_1.zip", "10", "20261228"),
        ("schedule_2.zip", "99", "20261229"),
    ]
    .map(|(name, line, day)| {
        archive(name)
            .table("routes.txt", &format!("{routes}R1,1,{line},Linia,,3\n"))
            .table("routes_ext.txt", &format!("route_id,line\nR1,{line}\n"))
            .table(
                "trip_order_ext.txt",
                "route_id,trip_id,order,stop_id\nR1,T,1,A\n",
            )
            .service("4", DAILY, day, day)
            .trip("T", "4", 6, ABC)
    })
}

#[test]
fn a_route_id_reused_for_another_line_becomes_two_routes() {
    let mut bench = bench("2026-12-28");
    bench.config += "[tables]\n\"routes_ext.txt\" = [\"route_id\"]\n";

    let feed = bench.build(&archives_reusing_a_route_id()).unwrap();

    assert_eq!(
        feed.values("routes.txt", &["route_id", "route_short_name"]),
        ["R1 99", "R1~2 10"]
    );
    assert_eq!(
        feed.values("routes_ext.txt", &["route_id", "line"]),
        ["R1 99", "R1~2 10"]
    );
    // The same journey on another line is another trip.
    assert_eq!(
        feed.values("trips.txt", &["trip_id", "route_id"]),
        ["T R1", "T~2 R1~2"]
    );
    assert_eq!(
        feed.values("trip_order_ext.txt", &["trip_id", "route_id"]),
        ["T R1", "T~2 R1~2"]
    );
    assert_eq!(
        feed.dates(),
        dates(&[("T", &["2026-12-29"]), ("T~2", &["2026-12-28"])])
    );
    assert_eq!(feed.report.routes_with_several_versions, 1);
}

/// Descriptions change with every diversion; that does not make it another line.
#[test]
fn a_route_with_a_new_description_stays_one_route() {
    let routes = "route_id,agency_id,route_short_name,route_long_name,route_desc,route_type\n";
    let old = archive("schedule_1.zip")
        .service("4", DAILY, "20261228", "20261228")
        .trip("T", "4", 6, ABC);
    let new = archive("schedule_2.zip")
        .table("routes.txt", &format!("{routes}R1,1,1,Objazd,Alfa,3\n"))
        .service("4", DAILY, "20261229", "20261229")
        .trip("T", "4", 6, ABC);

    let feed = bench("2026-12-28").build(&[old, new]).unwrap();

    assert_eq!(
        feed.values("routes.txt", &["route_id", "route_long_name"]),
        ["R1 Objazd"]
    );
    assert_eq!(feed.dates(), dates(&[("T", &["2026-12-28", "2026-12-29"])]));
}

#[test]
fn a_trip_with_another_headsign_or_block_on_other_days_becomes_two_trips() {
    let trips = "route_id,service_id,trip_id,trip_headsign,direction_id,block_id,shape_id\n";
    let source = |name, day, headsign: &str, block: &str| {
        let archive = archive(name)
            .service("4", DAILY, day, day)
            .trip("H", "4", 6, ABC)
            .trip("B", "4", 7, ABC)
            .trip("same", "4", 8, ABC);
        archive.table(
            "trips.txt",
            &format!(
                "{trips}R1,4,H,{headsign},0,1,S1\nR1,4,B,Gamma,0,{block},S1\n\
                 R1,4,same,Gamma,0,1,S1\n"
            ),
        )
    };
    let old = source("schedule_1.zip", "20261228", "Gamma", "1");
    let new = source("schedule_2.zip", "20261229", "Zajezdnia", "2");

    let feed = bench("2026-12-28").build(&[old, new]).unwrap();

    assert_eq!(
        feed.values("trips.txt", &["trip_id", "trip_headsign", "block_id"]),
        [
            "B Gamma 2",
            "B~2 Gamma 1",
            "H Zajezdnia 1",
            "H~2 Gamma 1",
            "same Gamma 1",
        ]
    );
    assert_eq!(feed.dates()["H"], ["2026-12-29"]);
    assert_eq!(feed.dates()["H~2"], ["2026-12-28"]);
    assert_eq!(feed.dates()["same"], ["2026-12-28", "2026-12-29"]);
}

#[test]
fn a_trip_with_another_headsign_at_a_stop_becomes_two_trips() {
    let source = |name, day, headsign: &str| {
        archive(name)
            .service("4", DAILY, day, day)
            .trip("T", "4", 6, ABC)
            .table(
                "stop_times.txt",
                &format!(
                    "trip_id,arrival_time,departure_time,stop_id,stop_sequence,stop_headsign\n\
                     T,06:00:00,06:00:00,A,0,{headsign}\nT,06:05:00,06:05:00,C,1,\n"
                ),
            )
    };
    let archives = [
        source("schedule_1.zip", "20261228", "przez Beta"),
        source("schedule_2.zip", "20261229", ""),
    ];

    let feed = bench("2026-12-28").build(&archives).unwrap();

    assert_eq!(
        feed.values("stop_times.txt", &["trip_id", "stop_headsign"]),
        ["T ", "T ", "T~2 przez Beta", "T~2 "]
    );
}

#[test]
fn stops_that_are_far_away_in_another_archive_are_reported() {
    // B moves by 14 m and C by 1.1 km. Z does too, but no trip calls there.
    let stops = |b: &str, c: &str| {
        format!(
            "stop_id,stop_code,stop_name,stop_lat,stop_lon\n\
             A,1,Alfa,50.25,19.00\nB,2,Beta,50.25,{b}\nC,3,Gamma,{c},19.02\nZ,4,Zeta,{c},19.03\n"
        )
    };
    let old = archive("schedule_1.zip")
        .table("stops.txt", &stops("19.01", "50.26"))
        .service("4", DAILY, "20261228", "20261228")
        .trip("T1", "4", 6, ABC);
    let new = archive("schedule_2.zip")
        .table("stops.txt", &stops("19.0102", "50.25"))
        .service("4", DAILY, "20261229", "20261229")
        .trip("T1", "4", 6, ABC);

    let feed = bench("2026-12-28").build(&[old, new]).unwrap();

    let moved = &feed.report.moved_stops;
    assert_eq!(moved.keys().collect::<Vec<_>>(), ["C"]);
    assert!((1100..1125).contains(&moved["C"]), "{moved:?}");
    assert_eq!(
        feed.values("stops.txt", &["stop_id", "stop_lat"])[2],
        "C 50.250000"
    );
    assert!(
        feed.report.warnings[0].contains("moved"),
        "{:?}",
        feed.report.warnings
    );
}

#[test]
fn trips_of_a_service_without_a_calendar_are_counted() {
    let source = archive("schedule_1.zip")
        .service("4", DAILY, "20261228", "20261228")
        .service("5", DAILY, "20270101", "20270101")
        .trip("T1", "4", 6, ABC)
        .trip("later", "5", 6, ABC)
        .trip("lost", "6", 6, ABC);
    // This one also has a trip of a later date, which is not lost but simply not its turn.
    let newer = archive("schedule_2.zip")
        .service("5", DAILY, "20270101", "20270101")
        .trip("T2", "5", 6, ABC);

    let feed = bench("2026-12-28").build(&[source, newer]).unwrap();

    assert_eq!(feed.dates().keys().collect::<Vec<_>>(), ["T1", "T2"]);
    assert_eq!(feed.report.dropped_trips.unknown_service, 1);
    assert!(
        feed.report.warnings[0].contains("calendar"),
        "{:?}",
        feed.report.warnings
    );
}

#[test]
fn stops_that_are_not_for_passengers_are_removed_everywhere() {
    let source = archive("schedule_1.zip")
        .append(
            "stops.txt",
            "T,9,Zajezdnia [tech],50.25,18.99\nG,GR1,Granica stref,50.25,19.015\n\
             P,GR2,Graniczna,50.25,19.005\n",
        )
        .service("4", DAILY, "20261228", "20261228")
        .trip("T1", "4", 6, &["T", "A", "P", "G", "C"])
        .trip("to-depot", "4", 7, &["C", "T"])
        .table(
            "trip_order_ext.txt",
            "route_id,trip_id,order,stop_id\nR1,T1,1,T\nR1,T1,2,A\nR1,T1,3,P\nR1,to-depot,1,C\n",
        );

    let feed = bench("2026-12-28").build(&[source]).unwrap();

    assert_eq!(feed.values("stops.txt", &["stop_id"]), ["A", "C", "P"]);
    assert_eq!(
        feed.values("stop_times.txt", &["trip_id", "stop_id", "stop_sequence"]),
        ["T1 A 1", "T1 P 2", "T1 C 4"]
    );
    assert_eq!(
        feed.values("trip_order_ext.txt", &["trip_id", "order"]),
        ["T1 2", "T1 3"]
    );
    assert_eq!(feed.report.dropped_trips.fewer_than_two_stops, 1);
    assert_eq!(feed.report.rows_left_out["trip_order_ext.txt"], 1);
}

#[test]
fn the_newest_archive_decides_whether_a_stop_is_technical() {
    let stops = |name: &str| {
        format!(
            "stop_id,stop_code,stop_name,stop_lat,stop_lon\n\
             A,1,{name},50.25,19.00\nB,2,Beta,50.25,19.01\nC,3,Gamma,50.25,19.02\n"
        )
    };
    let old = archive("schedule_1.zip")
        .table("stops.txt", &stops("Alfa [tech]"))
        .service("4", DAILY, "20261228", "20261228")
        .trip("T1", "4", 6, ABC);
    let new = archive("schedule_2.zip")
        .table("stops.txt", &stops("Alfa"))
        .service("4", DAILY, "20261229", "20261229")
        .trip("T1", "4", 6, ABC);

    let feed = bench("2026-12-28").build(&[old, new]).unwrap();

    assert_eq!(
        feed.values("stops.txt", &["stop_name"]),
        ["Alfa", "Beta", "Gamma"]
    );
    assert_eq!(feed.rows("stop_times.txt").len(), 3);
}

#[test]
fn extension_tables_take_the_newest_row_and_all_columns() {
    let old = archive("schedule_1.zip")
        .table(
            "vehicles_ext.txt",
            "vehicle_class_id,name\nX,Old\nY,\"Zażółć, tramwaj\"\n",
        )
        .service("4", DAILY, "20261228", "20261228")
        .trip("T1", "4", 6, ABC);
    let new = archive("schedule_2.zip")
        .table("vehicles_ext.txt", "vehicle_class_id,floor\nX,low\n")
        .table("contracts_ext.txt", "contract_id,name\n")
        .service("4", DAILY, "20261229", "20261229")
        .trip("T1", "4", 6, ABC);
    let mut bench = bench("2026-12-28");
    bench.config += "[tables]\n\"vehicles_ext.txt\" = [\"vehicle_class_id\"]\n\
                     \"contracts_ext.txt\" = [\"contract_id\"]\n\
                     \"operators_ext.txt\" = [\"operator_id\"]\n";

    let feed = bench.build(&[old, new]).unwrap();

    assert_eq!(
        feed.values("vehicles_ext.txt", &["vehicle_class_id", "floor", "name"]),
        ["X low ", "Y  Zażółć, tramwaj"]
    );
    assert_eq!(
        feed.tables["contracts_ext.txt"],
        "\u{FEFF}contract_id,name\r\n".as_bytes()
    );
    assert_eq!(
        feed.report.warnings,
        ["operators_ext.txt is listed in [tables] but no archive has it"]
    );
}

#[test]
fn losing_every_extension_table_or_a_key_column_fails() {
    let source = archive("schedule_1.zip")
        .service("4", DAILY, "20261228", "20261228")
        .trip("T1", "4", 6, ABC);
    let mut bench = bench("2026-12-28");
    bench.config += "[tables]\n\"vehicles_ext.txt\" = [\"vehicle_class_id\"]\n";

    let error = bench.error(std::slice::from_ref(&source));
    assert!(error.contains("none of the tables"), "{error}");
    let error = bench.error(&[source.table("vehicles_ext.txt", "id\nX\n")]);
    assert!(
        error.contains("vehicles_ext.txt: missing key columns"),
        "{error}"
    );
}

#[test]
fn a_table_nobody_configured_is_kept_and_reported() {
    let source = archive("schedule_1.zip")
        .table("news_ext.txt", "id,text\n2,b\n1,a\n1,a\n")
        .service("4", DAILY, "20261228", "20261228")
        .trip("T1", "4", 6, ABC);

    let feed = bench("2026-12-28").build(&[source]).unwrap();

    assert_eq!(feed.values("news_ext.txt", &["id", "text"]), ["1 a", "2 b"]);
    assert!(feed.report.warnings[0].starts_with("news_ext.txt has no known key"));
}

#[test]
fn past_days_are_kept_as_asked_and_expired_data_is_removed() {
    let expired = archive("schedule_1.zip")
        .append("routes.txt", "R9,1,9,Stara,,3\n")
        .append("stops.txt", "Z,9,Zeta,50.25,19.03\n")
        .service("4", DAILY, "20261220", "20261227")
        .trip("gone", "4", 6, &["A", "Z"]);
    let current = archive("schedule_2.zip")
        .service("4", DAILY, "20261226", "20261229")
        .trip("T1", "4", 6, ABC);
    let archives = [expired, current];
    let mut bench = bench("2026-12-28");

    let feed = bench.build(&archives).unwrap();
    assert_eq!(
        feed.dates(),
        dates(&[("T1", &["2026-12-28", "2026-12-29"])])
    );
    assert_eq!(feed.values("stops.txt", &["stop_id"]), ["A", "B", "C"]);
    assert_eq!(feed.values("routes.txt", &["route_id"]), ["R1"]);
    assert_eq!(feed.report.unused_archives, ["schedule_1.zip"]);

    bench.keep_past_days = 3;
    let feed = bench.build(&archives).unwrap();
    assert_eq!(
        feed.dates(),
        dates(&[
            (
                "T1",
                &["2026-12-26", "2026-12-27", "2026-12-28", "2026-12-29"]
            ),
            ("gone", &["2026-12-25"]),
        ])
    );
}

#[test]
fn archives_that_are_all_expired_are_named_as_the_reason() {
    let expired = archive("schedule_1.zip")
        .service("4", DAILY, "20261220", "20261227")
        .trip("T1", "4", 6, ABC);

    let error = bench("2026-12-28").error(&[expired]);

    assert!(
        error.contains("no archive has trips on 2026-12-28 or later"),
        "{error}"
    );
}

#[test]
fn agencies_that_nothing_refers_to_are_left_out() {
    let routes = "route_id,agency_id,route_short_name,route_long_name,route_desc,route_type\n";
    // Route R1 moves from agency 2 to agency 1, R9 has no trips, and only a fare names 3.
    let old = archive("schedule_1.zip")
        .append("agency.txt", "2,Dawny\n3,Bilety\n4,<--->\n")
        .table(
            "routes.txt",
            &format!("{routes}R1,2,1,Linia,,3\nR9,4,9,Stara,,3\n"),
        )
        .table("fare_attributes.txt", "fare_id,price,agency_id\nF,1,3\n")
        .service("4", DAILY, "20261228", "20261228")
        .trip("T1", "4", 6, ABC);
    let new = archive("schedule_2.zip")
        .service("4", DAILY, "20261229", "20261229")
        .trip("T1", "4", 6, ABC);
    let bench = bench("2026-12-28");

    let feed = bench.build(&[old.clone(), new.clone()]).unwrap();
    assert_eq!(
        feed.values("routes.txt", &["route_id", "agency_id"]),
        ["R1 1"]
    );
    assert_eq!(feed.values("agency.txt", &["agency_id"]), ["1", "3"]);
    assert_eq!(feed.report.rows_left_out["agency.txt"], 2);

    // A route that does not name its agency could belong to any of them.
    let unclear = new.table("routes.txt", &format!("{routes}R1,,1,Linia,,3\n"));
    let feed = bench.build(&[old, unclear]).unwrap();
    assert_eq!(
        feed.values("agency.txt", &["agency_id"]),
        ["1", "2", "3", "4"]
    );
}

#[test]
fn a_single_agency_needs_no_id() {
    let routes = "route_id,route_short_name,route_long_name,route_desc,route_type\nR1,1,Linia,,2\n";
    let old = archive("schedule_1.zip")
        .table("agency.txt", "agency_name,agency_phone\nKoleje,111\n")
        .table("routes.txt", routes)
        .service("4", DAILY, "20261228", "20261228")
        .trip("T1", "4", 6, ABC);
    let new = archive("schedule_2.zip")
        .table("agency.txt", "agency_name,agency_phone\nKoleje,222\n")
        .table("routes.txt", routes)
        .service("4", DAILY, "20261229", "20261229")
        .trip("T1", "4", 6, ABC);
    let bench = bench("2026-12-28");

    let feed = bench.build(&[old.clone(), new.clone()]).unwrap();
    assert_eq!(
        feed.values("agency.txt", &["agency_name", "agency_phone"]),
        ["Koleje 222"]
    );

    let several = new.append("agency.txt", "Inne,333\n");
    let error = bench.error(&[old, several]);
    assert!(
        error.contains("several agencies without an agency_id"),
        "{error}"
    );
}

#[test]
fn an_archive_without_trips_does_not_claim_its_dates() {
    let full = archive("schedule_1.zip")
        .service("4", DAILY, "20261228", "20261229")
        .trip("T1", "4", 6, ABC);
    let hollow = archive("schedule_2.zip").service("4", DAILY, "20261228", "20261229");

    let feed = bench("2026-12-28").build(&[full, hollow]).unwrap();

    assert_eq!(
        feed.dates(),
        dates(&[("T1", &["2026-12-28", "2026-12-29"])])
    );
}

/// One bad upload must not replace a full day.
#[test]
fn a_nearly_empty_archive_cannot_take_over_a_date() {
    let with_trips = |name, count: usize| {
        let archive = archive(name).service("4", DAILY, "20261228", "20261229");
        ["T1", "T2", "T3", "T4", "T5", "T6"][..count]
            .iter()
            .fold(archive, |archive, id| archive.trip(id, "4", 6, ABC))
    };
    let full = with_trips("schedule_1.zip", 6);
    let bench = bench("2026-12-28");
    fs::write(bench.output(), "last good feed").unwrap();

    let error = bench.error(&[full.clone(), with_trips("schedule_3.zip", 1)]);
    for part in ["2026-12-28", "2026-12-29", "1 trip", "schedule_1.zip has 6"] {
        assert!(error.contains(part), "{part:?} is not in {error:?}");
    }
    // Another bad upload in between must not make the first one look normal.
    let archives = [
        full.clone(),
        with_trips("schedule_2.zip", 1),
        with_trips("schedule_3.zip", 1),
    ];
    assert!(bench.error(&archives).contains("schedule_1.zip has 6"));
    // Trips that lost their stop times are not trips.
    let mut hollow = full.clone();
    let times = hollow.tables.get_mut("stop_times.txt").unwrap();
    times.truncate(times.find("T2,").unwrap());
    assert!(bench.error(&[hollow]).contains("schedule_1.zip has 6"));
    assert_eq!(fs::read(bench.output()).unwrap(), b"last good feed");

    // A holiday timetable with a third of the trips is fine.
    let feed = bench
        .build(&[full, with_trips("schedule_2.zip", 2)])
        .unwrap();
    assert_eq!(feed.dates().keys().collect::<Vec<_>>(), ["T1", "T2"]);
}

/// Whatever goes wrong, the last good feed must survive.
#[test]
fn a_failed_build_leaves_the_old_feed_alone() {
    let good = archive("schedule_1.zip")
        .service("4", DAILY, "20261228", "20261228")
        .trip("T1", "4", 6, ABC);
    let mut bench = bench("2026-12-28");
    bench.require_days = 2;
    fs::write(bench.output(), "last good feed").unwrap();

    let cases = [
        (good.clone(), "no trips on 2026-12-29"),
        (
            good.clone().append("stop_times.txt", "T1,06:20:00\n"),
            "stop_times.txt: malformed row",
        ),
        (
            good.clone().trip("T1", "4", 6, ABC),
            "trip_id \"T1\" appears twice",
        ),
        (
            good.clone().trip("T2", "4", 6, &["A", "nowhere"]),
            "stop nowhere is not in stops.txt",
        ),
        (
            good.clone().service("5", DAILY, "20261301", "20261302"),
            "invalid date",
        ),
        (
            good.clone()
                .append("stop_times.txt", "T1,06:05:00,06:05:00,B,1,0,0,\n"),
            "trip T1: stop_sequence 1 appears twice",
        ),
        (
            good.clone()
                .append("stop_times.txt", "T1,06:09:00,06:09:00,A,3,0,0,\n"),
            "trip T1: time goes backwards at stop_sequence 3",
        ),
        (
            good.clone()
                .append("stop_times.txt", "T1,06:20:00,06:19:00,A,3,0,0,\n"),
            "trip T1: time goes backwards at stop_sequence 3",
        ),
        (
            good.clone()
                .append("stop_times.txt", "T1,6.20,6.20,A,3,0,0,\n"),
            "trip T1: invalid time \"6.20\"",
        ),
    ];
    for (source, expected) in cases {
        let error = bench.error(&[source]);
        assert!(error.contains(expected), "{expected:?} is not in {error:?}");
        assert_eq!(fs::read(bench.output()).unwrap(), b"last good feed");
    }
    let mut truncated = good;
    truncated.tables.remove("stop_times.txt");
    assert!(bench.error(&[truncated]).contains("missing stop_times.txt"));
}

#[test]
fn text_is_cleaned_and_written_in_the_published_format() {
    let source = archive("schedule_1.zip")
        .table(
            "routes.txt",
            "\u{FEFF}route_id,route_long_name,route_desc,route_type\r\n\
             R1,TYCHY - ŻORY,Tychy - Bieruń - Żory,3\r\n",
        )
        .table(
            "stops.txt",
            "stop_id,stop_name,stop_lat,stop_lon\n\
             A, Plac\u{200B} ,50.2500001,19\nB,Beta,50.25,19.01\nC,Gamma,50.25,19.02\n",
        )
        .service("4", DAILY, "20261228", "20261228")
        .trip("T1", "4", 6, ABC);

    let feed = bench("2026-12-28").build(&[source]).unwrap();

    let text = |name: &str| String::from_utf8(feed.tables[name].clone()).unwrap();
    assert_eq!(
        text("routes.txt"),
        "\u{FEFF}route_id,route_long_name,route_desc,route_type\r\n\
         R1,Tychy - Żory,Tychy - Bieruń - Żory,3\r\n"
    );
    assert!(text("stops.txt").contains("\r\nA,Plac,50.250000,19.000000\r\n"));
    assert!(text("attribution.txt").ends_with("Operator,https://example.com/operator,0,1,0\r\n"));
}

#[test]
fn stop_distances_increase_and_ignore_the_order_of_source_rows() {
    let source = archive("schedule_1.zip")
        .service("4", DAILY, "20261228", "20261228")
        .append("trips.txt", "R1,4,T1,,,,S1\n")
        .append(
            "stop_times.txt",
            "T1,06:10:00,06:10:00,C,10,,,1.4\nT1,06:00:00,06:00:00,A,2,,,0\n\
             T1,06:05:00,06:05:00,B,9,,,0.7\n",
        );

    let feed = bench("2026-12-28").build(&[source]).unwrap();

    let rows = feed.rows("stop_times.txt");
    let stops: Vec<&str> = rows.iter().map(|row| row["stop_id"].as_str()).collect();
    assert_eq!(stops, ABC);
    let along: Vec<f64> = rows
        .iter()
        .map(|row| row["shape_dist_traveled"].parse().unwrap())
        .collect();
    // 0.01 degrees of longitude at 50.25 N is about 711 m.
    for (distance, expected) in along.iter().zip([0.0, 711.0, 1422.0]) {
        assert!((distance - expected).abs() < 3.0, "{along:?}");
    }
}

#[test]
fn the_same_archives_always_give_the_same_bytes() {
    let archives: Vec<Archive> = ["schedule_1.zip", "schedule_2.zip", "schedule_3.zip"]
        .into_iter()
        .zip(["20261228", "20261229", "20261230"])
        .map(|(name, day)| {
            archive(name)
                .service("4", DAILY, day, "20261231")
                .trip("T1", "4", 6, ABC)
                .trip(name, "4", 7, &["A", "C"])
        })
        .collect();
    let bench = bench("2026-12-28");
    bench.build(&archives).unwrap();
    let first = fs::read(bench.output()).unwrap();

    let reversed: Vec<Archive> = archives.into_iter().rev().collect();
    bench.build(&reversed).unwrap();

    assert!(first == fs::read(bench.output()).unwrap());
}

/// `check_feed.py` must accept a good feed and notice when an archive was not used.
#[test]
fn the_independent_checker_tells_good_feeds_from_bad_ones() {
    let old = archive("schedule_1.zip")
        .append("stops.txt", "T,9,Zajezdnia [tech],50.25,18.99\n")
        .service("4", DAILY, "20261228", "20261230")
        .trip("T1", "4", 6, &["T", "A", "B", "C"])
        .trip("T2", "4", 7, ABC);
    let new = archive("schedule_2.zip")
        .service("4", DAILY, "20261229", "20261229")
        .trip("T1", "4", 9, ABC);
    let archives = [old, new];
    let bench = bench("2026-12-28");
    let check = || {
        let root = env!("CARGO_MANIFEST_DIR");
        let result = std::process::Command::new("python3")
            .args(["-B", &format!("{root}/tests/check_feed.py"), "--config"])
            .arg(bench.dir.path().join("feed.toml"))
            .args(["--from", "2026-12-28"])
            .arg(bench.output())
            .args(archives.iter().map(|a| bench.dir.path().join(a.name)))
            .output()
            .expect("python3 is installed");
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        (
            result.status.code(),
            text(&result.stdout) + &text(&result.stderr),
        )
    };

    bench.build(&archives).unwrap();
    let (status, output) = check();
    assert_eq!(status, Some(0), "{output}");

    bench.build(&archives[..1]).unwrap();
    let (status, output) = check();
    assert_eq!(status, Some(1), "{output}");
    assert!(output.contains("different stops or times"), "{output}");

    // Not every source has blocks or directions.
    let trips = "route_id,service_id,trip_id,trip_headsign\nR1,4,T1,Gamma\n";
    let [old, new] = archives.clone().map(|a| a.table("trips.txt", trips));
    bench.build(&[old, new]).unwrap();
    let (status, output) = check();
    assert_eq!(status, Some(0), "{output}");

    // Two lines with one ID are fine as long as each trip is on the right one.
    let [old, new] = archives_reusing_a_route_id();
    bench.build(&[old.clone(), new.clone()]).unwrap();
    let good = fs::read(bench.output()).unwrap();
    let (status, output) = check();
    assert_eq!(status, Some(0), "{output}");

    let renamed = old.tables["routes.txt"].replace(",10,", ",11,");
    bench
        .build(&[old.table("routes.txt", &renamed), new])
        .unwrap();
    fs::write(bench.output(), good).unwrap();
    let (status, output) = check();
    assert_eq!(status, Some(1), "{output}");
    assert!(output.contains("on another line"), "{output}");
}

#[test]
fn shapes_follow_the_streets_of_an_openstreetmap_file_if_asked() {
    let source = archive("schedule_1.zip")
        .append("routes.txt", "R2,1,2,Kolej,,2\n")
        .append("trips.txt", "R2,4,rail,,,,S1\nR2,4,rail-only,,,,S2\n")
        .append(
            "stop_times.txt",
            "rail,06:00:00,06:00:00,A,1,,,\nrail,06:05:00,06:05:00,C,2,,,\n\
             rail-only,07:00:00,07:00:00,A,1,,,\nrail-only,07:05:00,07:05:00,C,2,,,\n",
        )
        .append("shapes.txt", "S2,1,50.25,19.00\nS2,2,50.2502,19.02\n")
        .append("shapes.txt", "S3,1,50.25,19.00\nS3,2,50.2499,19.02\n")
        .append("trips.txt", "R1,4,bus,,,,S3\n")
        .append(
            "stop_times.txt",
            "bus,08:00:00,08:00:00,A,1,,,\nbus,08:05:00,08:05:00,B,2,,,\nbus,08:10:00,08:10:00,C,3,,,\n",
        )
        .service("4", DAILY, "20261228", "20261228")
        .trip("T1", "4", 6, ABC);
    // The street bends 11 m to the north between the stops.
    let street = [
        (50.25, 18.99),
        (50.25, 19.005),
        (50.2501, 19.01),
        (50.25, 19.015),
        (50.25, 19.03),
    ];
    let ways: [OsmWay; 2] = [
        (&[("highway", "tertiary"), ("name", "Długa")], &street),
        (&[("building", "yes")], &[(50.25, 19.00), (50.25, 19.02)]),
    ];

    let plain = bench("2026-12-28")
        .build(std::slice::from_ref(&source))
        .unwrap();
    let bench = bench("2026-12-28").osm(&ways);
    let feed = bench.build(std::slice::from_ref(&source)).unwrap();

    let shape = |feed: &Feed, trip: &str| {
        let trips = feed.rows("trips.txt");
        let id = &trips.iter().find(|row| row["trip_id"] == trip).unwrap()["shape_id"];
        let points = feed.rows("shapes.txt").into_iter();
        points
            .filter(|row| row["shape_id"] == *id)
            .map(|row| format!("{} {}", row["shape_pt_lat"], row["shape_pt_lon"]))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        shape(&feed, "bus"),
        [
            "50.250000 19.000000",
            "50.250000 19.005000",
            "50.250100 19.010000",
            "50.250000 19.015000",
            "50.250000 19.020000"
        ]
    );
    // Trains do not run on streets, and a shape that they share with a bus is left alone.
    for trip in ["rail", "rail-only", "T1"] {
        assert_eq!(shape(&feed, trip), shape(&plain, trip), "{trip}");
    }
    let counts = &feed.report.osm["road"];
    assert_eq!((counts.shapes, counts.shapes_fully_moved), (1, 1));
    assert_eq!((counts.kilometres, counts.kilometres_kept), (1, 0));
    assert_eq!(
        feed.values("attribution.txt", &["organization_name", "is_producer"]),
        ["Operator 0", "OpenStreetMap contributors 0"]
    );

    // Everything but the shapes, and where the stops lie on them, stays the same.
    let without_shapes = |feed: &Feed| {
        let mut tables: BTreeMap<String, Vec<Row>> = feed
            .tables
            .keys()
            .map(|t| (t.clone(), feed.rows(t)))
            .collect();
        tables.remove("shapes.txt");
        tables.remove("attribution.txt");
        for row in tables.values_mut().flatten() {
            row.remove("shape_dist_traveled");
        }
        tables
    };
    assert_eq!(without_shapes(&feed), without_shapes(&plain));
    assert!(plain.report.osm.is_empty());

    // A file of another area is a mistake, and the last good feed stays.
    let before = fs::read(bench.output()).unwrap();
    let bench = bench.osm(&[(&[("highway", "tertiary")], &[(52.0, 21.0), (52.0, 21.1)])]);
    let error = bench.error(&[source]);
    assert!(
        error.contains("no roads or tram tracks near the shapes"),
        "{error}"
    );
    assert_eq!(fs::read(bench.output()).unwrap(), before);
}

#[test]
fn stops_and_routes_of_openstreetmap_show_which_road_a_bus_takes() {
    let source = archive("20261228_a.zip")
        .service("1", DAILY, "20261228", "20261228")
        .trip("T1", "1", 6, ABC);
    let street = [
        (50.25, 18.99),
        (50.25, 19.005),
        (50.25, 19.015),
        (50.25, 19.03),
    ];
    // Point 7 is where buses stop on a lane 11 m to the south, next to the platform for B.
    let lane = [
        (50.25, 19.005),
        (50.2499, 19.0055),
        (50.2499, 19.01),
        (50.2499, 19.0145),
        (50.25, 19.015),
    ];
    let platform = [(50.24985, 19.0099), (50.24985, 19.0101)];
    let highway = [("highway", "tertiary")];
    // Points on two ways have to be the same node, so the lane is one way with the street.
    let whole: Vec<(f64, f64)> = [&street[..2], &lane[1..4], &street[2..]].concat();
    let ways: [OsmWay; 3] = [
        (&highway, &street),
        (
            &[("highway", "service"), ("psv", "yes"), ("vehicle", "no")],
            &whole,
        ),
        (
            &[("public_transport", "platform"), ("gtfs:stop_id", "B")],
            &platform,
        ),
    ];
    let route: OsmRelation = (
        &[("type", "route"), ("route", "bus"), ("ref", "1")],
        &[(0, 8, "stop"), (1, 3, "platform"), (1, 2, "")],
    );
    let latitudes = |bench: Bench| {
        let feed = bench.build(std::slice::from_ref(&source)).unwrap();
        let counts = &feed.report.osm["road"];
        let known = (counts.stops_with_known_place, counts.stops_missed);
        let mut latitudes = feed.values("shapes.txt", &["shape_pt_lat"]);
        latitudes.sort();
        latitudes.dedup();
        (latitudes, known)
    };
    let (path, known) = latitudes(bench("2026-12-28").osm(&ways[..1]));
    assert_eq!((path, known), (vec!["50.250000".to_owned()], (0, 0)));
    let (path, known) = latitudes(bench("2026-12-28").osm_with_stops(&ways, &[8], &[route]));
    assert_eq!(path, ["50.249900", "50.250000"]);
    assert_eq!(known, (1, 0));
}

#[test]
fn stops_can_be_found_in_openstreetmap_by_their_code() {
    let source = archive("20261228_a.zip")
        .service("1", DAILY, "20261228", "20261228")
        .trip("T1", "1", 6, ABC);
    // Buses stop at point 3. The platform next to it has the code of stop B.
    let street = [
        (50.25, 18.99),
        (50.25, 19.005),
        (50.25, 19.01),
        (50.25, 19.03),
    ];
    let platform = [(50.24985, 19.0099), (50.24985, 19.0101)];
    let ways: [OsmWay; 2] = [
        (&[("highway", "tertiary")], &street),
        (
            &[("public_transport", "platform"), ("ref", "9; 2")],
            &platform,
        ),
    ];
    let route: OsmRelation = (
        &[("type", "route"), ("route", "bus"), ("ref", "1")],
        &[(0, 3, "stop"), (1, 2, "platform"), (1, 1, "")],
    );
    let known = |config: &str, source: &Archive| {
        let mut bench = bench("2026-12-28").osm_with_stops(&ways, &[3], &[route]);
        bench.config += config;
        let feed = bench.build(std::slice::from_ref(source)).unwrap();
        feed.report.osm["road"].stops_with_known_place
    };
    let by_code = "[osm]\nstop_code_tag = \"ref\"\n";
    assert_eq!(known(by_code, &source), 1);
    assert_eq!(known("", &source), 0);
    // Several tags are tried in the given order. Here the map does not have the first.
    let by_codes = "[osm]\nstop_code_tag = \"gtfs:stop_code:PL-1, ref\"\n";
    assert_eq!(known(by_codes, &source), 1);
    let mut unclear = bench("2026-12-28");
    unclear.config += "[osm]\nstop_code_tag = \"ref,\"\n";
    let error = unclear.error(std::slice::from_ref(&source));
    assert!(error.contains("a name is missing in \"ref,\""), "{error}");

    // If stops share a code, it does not tell which of them this is.
    let shared = source
        .append("stops.txt", "D,2,Beta,50.2501,19.01\n")
        .append("stop_times.txt", "T1,06:20:00,06:20:00,D,9,0,0,\n");
    assert_eq!(known(by_code, &shared), 0);
}

#[test]
fn a_stop_on_the_other_side_of_the_street_is_served_on_the_way_back() {
    // The trip drives past B to the turning point and stops there on the way back.
    let source = archive("20261228_a.zip")
        .service("1", DAILY, "20261228", "20261228")
        .table(
            "shapes.txt",
            "shape_id,shape_pt_sequence,shape_pt_lat,shape_pt_lon\n\
             S1,1,50.25,19.00\nS1,2,50.25,19.02\nS1,3,50.25,19.00\n",
        )
        .trip("T1", "1", 6, &["A", "B"]);
    let street = [(50.25, 18.99), (50.25, 19.01), (50.25, 19.03)];
    let platform = [(50.25005, 19.0099), (50.25005, 19.0101)];
    let ways: [OsmWay; 2] = [
        (&[("highway", "tertiary")], &street),
        (
            &[("public_transport", "platform"), ("gtfs:stop_id", "B")],
            &platform,
        ),
    ];
    let route: OsmRelation = (
        &[("type", "route"), ("route", "bus"), ("ref", "1")],
        &[(0, 2, "stop"), (1, 2, "platform"), (1, 1, "")],
    );
    let metres = |bench: Bench| {
        let feed = bench.build(std::slice::from_ref(&source)).unwrap();
        let distances = feed.values("stop_times.txt", &["shape_dist_traveled"]);
        distances.last().unwrap().parse::<f64>().unwrap()
    };
    // Without a hint, the first time is as good as the second.
    assert!((700.0..720.0).contains(&metres(bench("2026-12-28").osm(&ways[..1]))));
    let known = bench("2026-12-28").osm_with_stops(&ways, &[2], &[route]);
    assert!((2120.0..2150.0).contains(&metres(known)));
}

#[test]
fn a_shape_that_vanishes_on_the_road_is_kept_and_not_counted_as_moved() {
    // The shape crosses the street at a right angle, so all of it is closest to one point.
    let source = archive("20261228_a.zip")
        .service("1", DAILY, "20261228", "20261228")
        .table(
            "shapes.txt",
            "shape_id,shape_pt_sequence,shape_pt_lat,shape_pt_lon\n\
             S1,1,50.24998,19.00\nS1,2,50.25002,19.00\n",
        )
        .trip("T1", "1", 6, &["A", "B"]);
    let ways: [OsmWay; 1] = [(
        &[("highway", "tertiary")],
        &[(50.25, 18.99), (50.25, 19.00), (50.25, 19.01)],
    )];
    let feed = bench("2026-12-28").osm(&ways).build(&[source]).unwrap();
    let shape = feed.values("shapes.txt", &["shape_pt_lat"]);
    assert_eq!(shape, ["50.249980", "50.250020"]);
    let counts = &feed.report.osm["road"];
    assert_eq!((counts.shapes, counts.shapes_fully_moved), (1, 0));
}

/// Three stations and a village without a railway, on a line that is not straight.
fn railway() -> Archive {
    archive("a.zip")
        .table(
            "routes.txt",
            "route_id,agency_id,route_short_name,route_long_name,route_desc,route_type\n\
             R1,1,D1,Linia,,2\n",
        )
        .table(
            "stops.txt",
            "stop_id,stop_code,stop_name,stop_lat,stop_lon\n\
             A,1,Alfa,51.0001,17.00\nB,2,Beta,51.0051,17.04\nC,3,Gamma,51.0001,17.08\n\
             D,4,Delta,51.10,17.20\n",
        )
        .service("7", DAILY, "20261228", "20261228")
}

const TRACK: OsmWay = (
    &[("railway", "rail")],
    &[
        (51.0, 16.99),
        (51.0, 17.01),
        (51.005, 17.03),
        (51.005, 17.05),
        (51.0, 17.07),
        (51.0, 17.09),
    ],
);

#[test]
fn trains_get_shapes_along_the_tracks_of_openstreetmap() {
    let source = railway()
        .trip("T1", "7", 8, &["A", "B", "C"])
        .trip("T2", "7", 9, &["A", "C"])
        .trip("T3", "7", 10, &["C", "A"])
        .trip("T4", "7", 11, &["A", "D"]);
    let source = without_shapes(source);
    let bench = bench("2026-12-28").osm(&[TRACK]);
    let feed = bench.build(&[source]).unwrap();

    // T2 passes B without stopping, on the same line.
    assert_eq!(
        feed.values("trips.txt", &["trip_id", "shape_id"]),
        ["T1 A-C", "T2 A-C", "T3 C-A", "T4 "]
    );
    let shape = |id: &str| -> Vec<String> {
        let rows = feed.values("shapes.txt", &["shape_id", "shape_pt_lat", "shape_pt_lon"]);
        let points = rows
            .iter()
            .filter_map(|row| row.strip_prefix(&format!("{id} ")));
        points.map(str::to_owned).collect()
    };
    let mut expected = vec![
        "51.000000 17.000000",
        "51.000000 17.010000",
        "51.005000 17.030000",
        "51.005000 17.050000",
        "51.000000 17.070000",
        "51.000000 17.080000",
    ];
    assert_eq!(shape("A-C"), expected);
    expected.reverse();
    assert_eq!(shape("C-A"), expected);

    let calls = feed.rows("stop_times.txt");
    let distances = |trip: &str| -> Vec<f64> {
        let calls = calls.iter().filter(|row| row["trip_id"] == trip);
        calls
            .map(|row| row["shape_dist_traveled"].parse().unwrap_or(-1.0))
            .collect()
    };
    let [start, middle, end] = distances("T1")[..] else {
        panic!("T1 should have three calls");
    };
    assert_eq!(start, 0.0);
    assert!(
        (middle * 2.0 - end).abs() < 1.0,
        "{middle} is not half of {end}"
    );
    assert_eq!(distances("T4"), [-1.0, -1.0]);

    let rail = feed.report.rail.as_ref().unwrap();
    assert_eq!((rail.trips, rail.trips_without_way), (4, 1));
    assert_eq!((rail.stop_patterns, rail.stop_patterns_without_way), (4, 1));
    assert_eq!(rail.stops_without_track, ["D"]);
    assert!(
        feed.report
            .warnings
            .iter()
            .any(|w| w.ends_with("not changed: 1"))
    );
    let sources = feed.values("attribution.txt", &["organization_name"]);
    assert_eq!(sources, ["Operator", "OpenStreetMap contributors"]);
}

#[test]
fn shapes_of_trains_are_kept_if_there_is_no_way_or_other_trips_need_them() {
    // The shape goes straight from A to C and on to D. T3 is a replacement bus.
    let shape = "shape_id,shape_pt_sequence,shape_pt_lat,shape_pt_lon\n\
                 S1,1,51.00,17.00\nS1,2,51.00,17.08\nS1,3,51.10,17.20\n";
    let source = railway()
        .table("shapes.txt", shape)
        .append("routes.txt", "R2,1,Bus,Linia,,714\n")
        .trip("T1", "7", 8, &["A", "C"])
        .trip("T2", "7", 9, &["A", "C", "D"]);
    let street: OsmWay = (&[("highway", "primary")], &[(51.0, 16.99), (51.0, 17.09)]);
    let feed = |source: Archive| {
        let bench = bench("2026-12-28").osm(&[TRACK, street]);
        bench.build(&[source]).unwrap()
    };
    let points = |feed: &Feed, id: &str| {
        let ids = feed.values("shapes.txt", &["shape_id"]);
        ids.iter().filter(|shape| *shape == id).count()
    };
    let shapes = ["trip_id", "shape_id"];

    let trains = feed(source.clone());
    assert_eq!(trains.values("trips.txt", &shapes), ["T1 S1~2", "T2 S1"]);
    assert_eq!((points(&trains, "S1~2"), points(&trains, "S1")), (6, 3));

    let with_bus = source.trip("T3", "7", 10, &["A", "C"]);
    let trips = with_bus.tables["trips.txt"].replace("R1,7,T3", "R2,7,T3");
    let trips = trips.replace("R1,7,T2,Gamma,0,block-T2,S1\n", "");
    let mixed = feed(with_bus.table("trips.txt", &trips));
    assert_eq!(mixed.values("trips.txt", &shapes), ["T1 S1~2", "T3 S1"]);
    assert_eq!((points(&mixed, "S1~2"), points(&mixed, "S1")), (6, 3));

    let mut alone = railway().table("shapes.txt", shape);
    alone = alone.trip("T1", "7", 8, &["A", "C"]);
    let alone = feed(alone);
    assert_eq!(alone.values("trips.txt", &shapes), ["T1 S1"]);
    assert_eq!(points(&alone, "S1"), 6);
}

#[test]
fn an_extract_without_railways_is_refused_for_trains() {
    let source = railway().trip("T1", "7", 8, &["A", "C"]);
    let street: OsmWay = (&[("highway", "primary")], &[(51.0, 16.99), (51.0, 17.09)]);
    let error = bench("2026-12-28").osm(&[street]).error(&[source]);
    assert!(
        error.contains("no railway tracks near the stops of trains"),
        "{error}"
    );
}

/// Buses with stops at A, B and C on the main road, and at D far from any road.
fn buses() -> Archive {
    let routes = "route_id,agency_id,route_short_name,route_long_name,route_desc,route_type\n\
                  R1,1,7,Linia,,3\n";
    railway().table("routes.txt", routes)
}

const ROAD: OsmWay = (
    &[("highway", "secondary")],
    &[
        (51.0, 16.99),
        (51.0, 17.01),
        (51.005, 17.03),
        (51.005, 17.05),
        (51.0, 17.07),
        (51.0, 17.09),
    ],
);

fn without_shapes(mut source: Archive) -> Archive {
    source.tables.remove("shapes.txt");
    let trips = source.tables["trips.txt"]
        .replace(",shape_id", "")
        .replace(",S1", "");
    source.table("trips.txt", &trips)
}

#[test]
fn buses_without_shapes_get_them_along_the_roads_of_openstreetmap() {
    let source = buses()
        .trip("T1", "7", 8, &["A", "B", "C"])
        .trip("T2", "7", 9, &["A", "C"])
        .trip("T3", "7", 10, &["C", "A"])
        .trip("T4", "7", 11, &["A", "D"]);
    let source = without_shapes(source);
    let plain = bench("2026-12-28").build(std::slice::from_ref(&source));
    assert!(plain.unwrap().rows("shapes.txt").is_empty());

    let bench = bench("2026-12-28").osm(&[ROAD]);
    let feed = bench.build(std::slice::from_ref(&source)).unwrap();
    assert_eq!(
        feed.values("trips.txt", &["trip_id", "shape_id"]),
        ["T1 A-C", "T2 A-C", "T3 C-A", "T4 "]
    );
    let points = feed.values("shapes.txt", &["shape_id", "shape_pt_lat", "shape_pt_lon"]);
    assert_eq!(
        points[..6],
        [
            "A-C 51.000000 17.000000",
            "A-C 51.000000 17.010000",
            "A-C 51.005000 17.030000",
            "A-C 51.005000 17.050000",
            "A-C 51.000000 17.070000",
            "A-C 51.000000 17.080000",
        ]
    );
    let bus = feed.report.bus.as_ref().unwrap();
    assert_eq!((bus.trips, bus.trips_without_way), (4, 1));
    assert_eq!((bus.stop_patterns, bus.stop_patterns_without_way), (4, 1));
    assert_eq!(bus.stops_without_road, ["D"]);
    let warnings = &feed.report.warnings;
    assert!(warnings.iter().any(|w| w.ends_with("have no shape: 1")));
    let sources = feed.values("attribution.txt", &["organization_name"]);
    assert_eq!(sources, ["Operator", "OpenStreetMap contributors"]);

    let elsewhere: OsmWay = (&[("highway", "primary")], &[(52.0, 21.0), (52.0, 21.1)]);
    let error = bench.osm(&[elsewhere]).error(&[source]);
    assert!(
        error.contains("no roads near the stops of buses"),
        "{error}"
    );
}

#[test]
fn an_extract_with_only_railways_is_enough_if_some_buses_have_no_shape() {
    let source = railway()
        .append("routes.txt", "R2,1,Bus,Linia,,714\n")
        .trip("T1", "7", 8, &["A", "C"])
        .trip("T2", "7", 9, &["A", "C"]);
    let trips = source.tables["trips.txt"].replace("R1,7,T2", "R2,7,T2");
    let source = without_shapes(source.table("trips.txt", &trips));
    let shapes = |ways: &[OsmWay]| {
        let feed = bench("2026-12-28")
            .osm(ways)
            .build(std::slice::from_ref(&source));
        feed.unwrap().values("trips.txt", &["trip_id", "shape_id"])
    };
    assert_eq!(shapes(&[TRACK]), ["T1 A-C", "T2 "]);
    let road: OsmWay = (&[("highway", "primary")], &[(51.0, 16.99), (51.0, 17.09)]);
    assert_eq!(shapes(&[TRACK, road]), ["T1 A-C~2", "T2 A-C"]);
}
