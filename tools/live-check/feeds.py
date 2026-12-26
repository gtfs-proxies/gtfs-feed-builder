"""Reading GTFS feeds, and measuring on a local plane in metres."""

from collections import defaultdict
import csv
from dataclasses import dataclass
import datetime as dt
from functools import cached_property
from io import TextIOWrapper
from operator import itemgetter
import zipfile
from zoneinfo import ZoneInfo

import numpy as np
from scipy.spatial import cKDTree

WEEKDAYS = ("monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday")


class Plane:
    """Turns latitude and longitude into metres near one latitude. Good enough for a region."""

    def __init__(self, latitude):
        self.scale = np.array([111_200.0, 111_320.0 * np.cos(np.radians(latitude))])

    def metres(self, points):
        return np.asarray(points, dtype=float).reshape(-1, 2) * self.scale

    def degrees(self, points):
        return np.asarray(points) / self.scale


def unit(vectors):
    """Vectors of length 1. Those that are nearly zero stay zero."""
    length = np.hypot(*vectors.T)
    return np.where(length[:, None] > 1e-6, vectors / np.maximum(length, 1e-6)[:, None], 0)


def pieces(lines, step):
    """Cuts lines into pieces no longer than `step`. Returns the middle, direction and half length
    of each piece, and the number of its line."""
    start = np.concatenate([line[:-1] for line in lines])
    change = np.concatenate([np.diff(line, axis=0) for line in lines])
    owner = np.repeat(np.arange(len(lines)), [len(line) - 1 for line in lines])
    length = np.hypot(*change.T)
    count = np.maximum(np.ceil(length / step), 1).astype(int)
    segment = np.repeat(np.arange(len(count)), count)
    number = np.arange(len(segment)) - np.repeat(np.cumsum(count) - count, count)
    middle = start[segment] + change[segment] * ((number + 0.5) / count[segment])[:, None]
    return middle, unit(change)[segment], (length / count / 2)[segment], owner[segment]


class Path:
    """A line in metres that can be searched quickly."""

    def __init__(self, line):
        self.points, self.heading, self.half, _ = pieces([line], 10)
        self.tree = cKDTree(self.points)

    def nearest(self, points):
        """The distance to the line, the place on the line, and its direction there."""
        _, index = self.tree.query(points)
        offset = points - self.points[index]
        heading = self.heading[index]
        along = np.clip((offset * heading).sum(1), -self.half[index], self.half[index])
        place = self.points[index] + along[:, None] * heading
        return np.hypot(*(points - place).T), place, heading, index


def mode(route_type):
    """What a route runs on: road, tram, rail or something else."""
    kind = int(route_type)
    if kind in (3, 11) or 700 <= kind < 900:
        return "road"
    if kind == 0 or 900 <= kind < 1000:
        return "tram"
    return "rail" if kind == 2 or 100 <= kind < 200 else "other"


@dataclass(frozen=True)
class Trip:
    id: str
    line: str
    mode: str
    shape: str
    service: str


def parse_date(text):
    return dt.datetime.strptime(text.strip(), "%Y%m%d").date()


def seconds(text):
    hours, minutes, secs = text.split(":")
    return int(hours) * 3600 + int(minutes) * 60 + int(secs)


class Feed:
    def __init__(self, path):
        self.path = path
        self.zone = ZoneInfo(next(self.rows("agency.txt"))["agency_timezone"])
        routes = {row["route_id"]: ((row.get("route_short_name") or row["route_long_name"]).strip().upper(),
                                    mode(row["route_type"])) for row in self.rows("routes.txt")}
        self.routes = {route: line for route, (line, _) in routes.items()}
        self.trips = {row["trip_id"]: Trip(row["trip_id"], *routes[row["route_id"]],
                                           row.get("shape_id") or "", row["service_id"])
                      for row in self.rows("trips.txt")}
        self.modes = {trip.line: trip.mode for trip in self.trips.values()}
        self.stops = [(row["stop_name"], float(row["stop_lat"]), float(row["stop_lon"]))
                      for row in self.rows("stops.txt") if row.get("stop_lat")]
        used, points = {trip.shape for trip in self.trips.values()}, defaultdict(list)
        for shape, sequence, *point in self.columns(
                "shapes.txt", "shape_id", "shape_pt_sequence", "shape_pt_lat", "shape_pt_lon"):
            if shape in used:
                points[shape].append((int(sequence), *map(float, point)))
        # In latitude and longitude.
        self.shapes = {shape: np.array([point[1:] for point in sorted(line)])
                       for shape, line in points.items() if len(line) > 1}

    def rows(self, name):
        with zipfile.ZipFile(self.path) as archive:
            if name in archive.namelist():
                with archive.open(name) as raw:
                    yield from csv.DictReader(TextIOWrapper(raw, encoding="utf-8-sig", newline=""))

    def columns(self, name, *wanted):
        """Some columns of a large table, which is faster than rows()."""
        with zipfile.ZipFile(self.path) as archive:
            if name in archive.namelist():
                with archive.open(name) as raw:
                    reader = csv.reader(TextIOWrapper(raw, encoding="utf-8-sig", newline=""))
                    yield from map(itemgetter(*map(next(reader).index, wanted)), reader)

    @cached_property
    def dates(self):
        """The dates of each service."""
        result = defaultdict(set)
        for row in self.rows("calendar.txt"):
            day, end = parse_date(row["start_date"]), parse_date(row["end_date"])
            while day <= end:
                if row[WEEKDAYS[day.weekday()]] == "1":
                    result[row["service_id"]].add(day)
                day += dt.timedelta(days=1)
        for row in self.rows("calendar_dates.txt"):
            days = result[row["service_id"]]
            (days.add if row["exception_type"] == "1" else days.discard)(parse_date(row["date"]))
        return result

    @cached_property
    def hours(self):
        """When each trip starts and ends, in seconds of the service day."""
        times, known = {}, {}
        for trip, text in self.columns("stop_times.txt", "trip_id", "departure_time"):
            if text not in known:
                known[text] = seconds(text) if text.strip() else None
            time = known[text]
            if time is not None:
                start, end = times.get(trip, (time, time))
                times[trip] = min(start, time), max(end, time)
        return times

    @cached_property
    def by_line(self):
        result = defaultdict(list)
        for trip in self.trips.values():
            if trip.id in self.hours:
                result[trip.line].append(trip)
        return result

    def running(self, trips, time, early, late):
        """Those trips that are under way at a time, or were that many seconds before or after it."""
        result = []
        today = dt.datetime.fromtimestamp(time, self.zone).date()
        for day in (today, today - dt.timedelta(days=1)):  # yesterday's trips can end after midnight
            # GTFS counts from noon minus 12 hours, which differs when the clocks change.
            now = time - dt.datetime.combine(day, dt.time(12), self.zone).timestamp() + 12 * 3600
            for trip in trips:
                start, end = self.hours.get(trip.id, (np.inf, -np.inf))
                if start - early <= now <= end + late and day in self.dates[trip.service]:
                    result.append(trip)
        return result
