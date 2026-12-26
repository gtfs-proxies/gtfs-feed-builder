"""Run with: python3 -m unittest discover tools/live-check"""

from contextlib import redirect_stdout
import csv
import datetime as dt
from io import StringIO
from pathlib import Path as File
import struct
import sys
import tempfile
import time
import unittest
from unittest import mock
import zipfile
from zoneinfo import ZoneInfo

import numpy as np

import check_live
import collect
from feeds import Plane
from roads import Network

PLANE = Plane(51.0)
ZONE = ZoneInfo("Europe/Warsaw")
STRAIGHT = [(0, 0), (0, 6000)]
# Leaves the straight line for a kilometre, 200 m to the north.
AROUND = [(0, 0), (0, 2500), (200, 2500), (200, 3500), (0, 3500), (0, 6000)]


def place(north, east):
    return PLANE.degrees([51 * PLANE.scale[0] + north, 17 * PLANE.scale[1] + east])


def write_feed(path, shape):
    """Line 7 runs along the shape every ten minutes from 8:00, and back; X1 runs on Sundays."""
    trips, times = [], []
    for direction, line in ((0, shape), (1, shape[::-1])):
        for number in range(6):
            name = f"5_{direction}{number}"
            trips.append(f"r,weekday,{name},{direction}")
            times += [f"{name},08:{number * 10:02}:00,a,1", f"{name},08:{number * 10 + 9:02}:00,b,2"]
    trips.append("r,sunday,5_sun,0")
    times += ["5_sun,08:00:00,a,1", "5_sun,08:09:00,b,2"]
    points = [f"{direction},{number},{place(*point)[0]:.6f},{place(*point)[1]:.6f}"
              for direction, line in ((0, shape), (1, shape[::-1])) for number, point in enumerate(line)]
    files = {
        "agency.txt": ["agency_name,agency_timezone", "A,Europe/Warsaw"],
        "routes.txt": ["route_id,route_short_name,route_long_name,route_type", "r,7,,3"],
        "trips.txt": ["route_id,service_id,trip_id,shape_id", *trips],
        "stops.txt": ["stop_id,stop_name,stop_lat,stop_lon", "a,Start,{:.6f},{:.6f}".format(*place(0, 0)),
                      "m,Middle,{:.6f},{:.6f}".format(*place(0, 3000)), "b,End,{:.6f},{:.6f}".format(*place(0, 6000))],
        "stop_times.txt": ["trip_id,departure_time,stop_id,stop_sequence", *times],
        "shapes.txt": ["shape_id,shape_pt_sequence,shape_pt_lat,shape_pt_lon", *points],
        "calendar.txt": ["service_id,monday,tuesday,wednesday,thursday,friday,saturday,sunday,start_date,end_date",
                         "weekday,1,1,1,1,1,0,0,20261201,20261231", "sunday,0,0,0,0,0,0,1,20261201,20261231"],
    }
    with zipfile.ZipFile(path, "w") as archive:
        for name, lines in files.items():
            archive.writestr(name, "\n".join(lines) + "\n")


class Report(unittest.TestCase):
    """Whole reports, from a small feed and simulated vehicles."""

    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.folder = File(folder.name)
        write_feed(self.folder / "straight.zip", STRAIGHT)
        write_feed(self.folder / "around.zip", AROUND)
        (self.folder / "config.toml").write_text('[[source]]\nname = "live"\ntrip_id = "_(.*)$"\n')
        self.rows, self.random = [], np.random.default_rng(1)

    def drive(self, number, way, direction=0, trip=True, before=()):
        """One vehicle on trip `number`, with a position about every 100 m and GPS noise of 3 m."""
        way = np.array([*before, *(way if direction == 0 else way[::-1])], dtype=float)
        along = np.r_[0, np.cumsum(np.hypot(*np.diff(way, axis=0).T))]
        at = np.arange(self.random.uniform(0, 100), along[-1], 100)
        points = np.c_[np.interp(at, along, way[:, 0]), np.interp(at, along, way[:, 1])]
        start = dt.datetime(2026, 12, 28, 8, number * 10, tzinfo=ZONE).timestamp()
        for index, point in enumerate(points + self.random.normal(0, 3, points.shape)):
            name = f"{direction}{number}"
            self.rows.append((start + index * 9, f"v{name}", "", "7", *place(*point), name if trip is True else trip or ""))

    def report(self, *feeds, osm=None):
        positions = self.folder / "positions"
        positions.mkdir(exist_ok=True)
        with open(positions / "live-2026-12-28.csv", "w", newline="") as file:
            csv.writer(file).writerows([collect.COLUMNS, *self.rows])
        arguments = ["check_live.py", "--config", str(self.folder / "config.toml"), "--positions", str(positions),
                     *(str(self.folder / f"{feed}.zip") for feed in feeds)]
        if osm:
            arguments[1:1] = ["--osm", "map.osm.pbf", "--out", str(self.folder / "out"), "--maps", "1"]
        output, export = StringIO(), lambda pbf, layer, box, folder: self.folder / f"{layer}.csv"
        with mock.patch.object(sys, "argv", arguments), mock.patch.object(check_live, "export", export), \
                redirect_stdout(output):
            check_live.main()
        return output.getvalue()

    def test_vehicles_on_their_shape_give_no_places(self):
        for number in range(6):
            self.drive(number, STRAIGHT)
            self.drive(number, STRAIGHT, direction=1)
        report = self.report("straight")
        self.assertIn("No place where", report)
        self.assertIn("| Tracks compared | 12 |", report)

    def test_a_detour_is_one_place_and_another_feed_can_fit(self):
        for number in range(6):
            self.drive(number, AROUND)
        straight, around = self.report("straight", "around").split("\n## ")[1:]
        places = [line for line in straight.splitlines() if line.startswith("| 1 |") or line.startswith("| 2 |")]
        self.assertEqual(len(places), 1)
        self.assertIn("[Middle]", places[0])
        self.assertIn("around fits", places[0])
        self.assertRegex(places[0], r"\| (19\d|20\d) m \|")
        self.assertIn("No place where", around)

    def test_the_map_is_checked_too(self):
        for number in range(6):
            self.drive(number, AROUND)
        text = lambda line: ", ".join("{1:.6f} {0:.6f}".format(*place(*point)) for point in line)
        for name, header, rows in (
                ("lines", ("WKT", "highway", "other_tags"), [
                    (f"LINESTRING ({text(AROUND)})", "primary", ""),
                    (f"LINESTRING ({text(STRAIGHT)})", "footway", ""),
                    (f"LINESTRING ({text(STRAIGHT[::-1])})", "primary", '"oneway"=>"yes"')]),
                ("multilinestrings", ("WKT", "osm_id", "name", "type", "other_tags"), [
                    (f"MULTILINESTRING (({text(AROUND)}))", "11", "Bus 7", "route", '"ref"=>"7","route"=>"bus"'),
                    (f"MULTILINESTRING (({text(STRAIGHT)}))", "12", "Bus 8", "route", '"ref"=>"8","route"=>"bus"')])):
            with open(self.folder / f"{name}.csv", "w", newline="") as file:
                csv.writer(file).writerows([header, *rows])
        straight, osm = self.report("straight", osm=True).split("\n## ")[1:]
        self.assertIn("OpenStreetMap fits", straight)
        self.assertIn("relation=11&", straight)
        self.assertNotIn("relation=12&", straight)
        self.assertIn("No place where", osm)
        self.assertEqual([path.name for path in (self.folder / "out").iterdir()], ["straight-01.png"])

    def test_large_files_are_read_in_parts(self):
        for number in range(6):
            self.drive(number, AROUND)
        whole = self.report("straight")
        with mock.patch.object(check_live, "CHUNK", 5000):
            self.assertEqual(self.report("straight"), whole)

    def test_positions_without_a_fix_are_left_out(self):
        for number in range(3):
            self.drive(number, STRAIGHT)
        self.rows = [(*row[:4], 7158.27880859375, 7158.27880859375, row[6]) if index % 9 == 4 else row
                     for index, row in enumerate(self.rows)]
        report = self.report("straight")
        self.assertIn("| Within 15 m | 100.0% |", report)
        self.assertIn("No place where", report)

    def test_one_vehicle_off_the_shape_is_not_a_place(self):
        for number in range(5):
            self.drive(number, STRAIGHT)
        self.drive(5, AROUND)
        self.assertIn("No place where", self.report("straight"))

    def test_the_way_from_the_depot_does_not_count(self):
        for number in range(6):
            self.drive(number, STRAIGHT, before=[(900, -300), (400, 0)])
        self.assertIn("No place where", self.report("straight"))

    def test_a_line_number_is_enough(self):
        for number in range(6):
            self.drive(number, AROUND, trip=False)
            self.drive(number, STRAIGHT, direction=1, trip=False)
        report = self.report("straight")
        self.assertIn("| Tracks compared | 12 |", report)
        self.assertRegex(report, r"\| 1 \| \[Middle\].* 7 ")
        self.assertNotIn("| 2 | [", report)

    def test_trips_of_other_dates_and_unknown_trips_are_counted(self):
        self.drive(0, STRAIGHT)
        self.drive(1, STRAIGHT, trip="sun")
        self.drive(2, STRAIGHT, trip="new")
        report = self.report("straight")
        self.assertIn("- 1 tracks: trips that the feed has only on other dates or hours (7)", report)
        self.assertIn("- 1 tracks: trips that the feed does not have (7)", report)


    def test_a_feed_without_shapes_says_so(self):
        self.drive(0, STRAIGHT)
        with zipfile.ZipFile(self.folder / "straight.zip") as old, zipfile.ZipFile(self.folder / "bare.zip", "w") as new:
            for name in old.namelist():
                if name != "shapes.txt":
                    new.writestr(name, old.read(name))
        self.assertIn("- 1 tracks: trips without a shape (7)", self.report("bare"))


class Roads(unittest.TestCase):
    def test_a_one_way_road_counts_only_in_its_direction(self):
        network = Network([(True, np.array([[0.0, 0], [0, 1000]])), (False, np.array([[300.0, 0], [300, 1000]]))])
        point, east = np.array([[5.0, 500]]), np.array([[0.0, 1]])
        self.assertAlmostEqual(network.distance(point, east)[0], 5, delta=0.5)
        self.assertGreater(network.distance(point, -east)[0], 100)


class Collecting(unittest.TestCase):
    def test_a_gtfs_realtime_message(self):
        field = lambda number, data: bytes([number << 3 | 2, len(data)]) + data
        position = b"\x0d" + struct.pack("<f", 51.5) + b"\x15" + struct.pack("<f", 17.25)
        vehicle = (field(1, field(1, b"trip") + field(5, b"route")) + field(2, position)
                   + b"\x28\x80\x01" + field(8, field(1, b"bus")))
        message = field(1, field(1, b"2.0")) + field(2, field(1, b"id") + field(4, vehicle)) + field(2, field(1, b"none"))
        with mock.patch.object(collect, "download", return_value=message):
            self.assertEqual(list(collect.gtfs_rt({}, [])), [("bus", 128, "route", 51.5, 17.25, "trip")])

    def test_collecting_ends_after_the_last_day(self):
        with tempfile.TemporaryDirectory() as folder:
            config = File(folder) / "config.toml"
            config.write_text('[[source]]\nname = "live"\nkind = "gtfs-rt"\nevery = 1\n')
            for day, goes_on in ((dt.date.today(), True), (dt.date.today() - dt.timedelta(days=1), False)):
                ends = []
                arguments = ["collect.py", "--config", str(config), "--until", day.isoformat(), folder]
                with mock.patch.object(sys, "argv", arguments), \
                        mock.patch.object(collect, "collect", lambda source, lines, folder, end: ends.append(end)):
                    collect.main()
                self.assertEqual(ends[0] > time.time(), goes_on)


if __name__ == "__main__":
    unittest.main()
