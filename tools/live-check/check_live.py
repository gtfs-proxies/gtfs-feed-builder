#!/usr/bin/env python3
"""Check whether vehicles follow the shapes of a GTFS feed, using positions from collect.py.

    check_live.py --config examples/wroclaw.toml --positions positions/ feed.zip [other.zip ...]

Compares every position with the shape of its trip, and lists the places where vehicles keep leaving
it. More feeds are checked against the same positions, next to each other. With --osm, the roads and
tracks of OpenStreetMap are checked in the same way, which shows whether the shape or the map is wrong.
Prints a report in Markdown.
"""

import argparse
from collections import Counter, defaultdict
import csv
from dataclasses import dataclass
import datetime as dt
import math
import multiprocessing
from operator import itemgetter
import os
from pathlib import Path as File
import re
import tomllib
from zlib import crc32

import numpy as np
from scipy.spatial import cKDTree

from feeds import Feed, Path, Plane, unit
from roads import Network, export, read_relations, read_ways

LIMIT = 15  # metres from the shape at which a vehicle has left it
PASSES = 3  # vehicles needed to judge a place
CELL = 100  # metres, the size of the squares that places are made of
PAUSE = 300  # seconds without a movement that start a new track
STALE = 120  # seconds after which a reported position is too old
CHUNK = 25_000_000  # bytes of a file that one worker reads at once, which limits the memory
BINS = np.r_[np.arange(0, 200, 0.5), np.inf]  # for the distribution of distances
OSM = "OpenStreetMap"
FOLLOWED = "followed"
REASONS = {
    "other time": "trips that the feed has only on other dates or hours",
    "unknown trip": "trips that the feed does not have",
    "unknown line": "lines that the feed does not have",
    "not running": "lines with no trip in the timetable at that time",
    "no shape": "trips without a shape",
    "other way": "vehicles that hardly moved, or went against every shape of their line",
    "never on it": "vehicles that were never on the shape",
}


@dataclass
class Track:
    """One vehicle on one trip."""
    source: str
    line: str
    trip: str
    times: np.ndarray
    points: np.ndarray  # metres

    def heading(self):
        change = np.gradient(self.points, axis=0)
        change[np.hypot(*change.T) < 5] = 0  # standing, so the direction is only noise
        return unit(change)


def read_tracks(path, share, shares):
    """The tracks in one file, for one of several equal shares of its vehicles."""
    source, raw = path.stem[:-11], defaultdict(list)  # the name ends with the date
    south, west, north, east = BOX
    with open(path, encoding="utf-8", newline="") as file:
        reader = csv.reader(file)
        fields = itemgetter(*map(next(reader).index, ("time", "vehicle", "reported", "line", "lat", "lon", "trip")))
        for time, vehicle, reported, line, lat, lon, trip in map(fields, reader):
            if not (trip or line) or crc32(vehicle.encode()) % shares != share:
                continue
            time, lat, lon = float(time), float(lat), float(lon)
            if reported.isdigit() and time - int(reported) > STALE:
                continue
            if south < lat < north and west < lon < east:  # without a fix some report 0 or nonsense
                raw[vehicle, line, trip].append((time, lat, lon))
    for (_, line, trip), rows in raw.items():
        rows = np.array(sorted(rows))
        for part in np.split(rows, np.flatnonzero(np.diff(rows[:, 0]) > PAUSE) + 1):
            if len(part) > 2:
                yield Track(source, line, trip, part[:, 0], PLANE.metres(part[:, 1:]))


class FeedCheck:
    """Finds the shape that a vehicle should follow."""

    def __init__(self, name, feed, config, plane):
        self.name, self.feed, self.plane, self.paths = name, feed, plane, {}
        self.live = {}  # for each source, the trips of the feed by the ID that the source uses
        for source in config["source"]:
            pattern = re.compile(source.get("trip_id", "(.*)"))
            trips = self.live[source["name"]] = defaultdict(list)
            for trip in feed.trips.values():
                # gtfs-feed-builder adds ~2 to an ID that means another trip on other dates.
                match = pattern.search(re.sub(r"~\d+$", "", trip.id))
                if match:
                    trips[match[1]].append(trip)

    def path(self, shape):
        if shape not in self.paths:
            self.paths[shape] = Path(self.plane.metres(self.feed.shapes[shape]))
        return self.paths[shape]

    def line(self, track):
        for trip in self.live[track.source].get(track.trip, ()) if track.trip else ():
            return trip.line
        return self.feed.routes.get(track.line, track.line)

    def trips(self, track):
        """The trips that this can be, or why there are none."""
        middle = track.times[len(track.times) // 2]
        if track.trip:
            trips = self.live[track.source].get(track.trip, ())
            return self.feed.running(trips, middle, 2 * 3600, 3 * 3600), "other time" if trips else "unknown trip"
        trips = self.feed.by_line.get(self.line(track), ())
        return self.feed.running(trips, middle, 20 * 60, 3600), "not running" if trips else "unknown line"

    def follow(self, track):
        """The distance of every position to the shape, the place on it, and its direction."""
        trips, reason = self.trips(track)
        if not trips:
            return reason, None
        shapes = {trip.shape for trip in trips if trip.shape in self.feed.shapes}
        if not shapes:
            return "no shape", None
        best = None
        for shape in sorted(shapes):
            gap, place, heading, index = self.path(shape).nearest(track.points)
            if not track.trip and index[-1] <= index[0]:
                continue  # the other direction of the line
            score = np.minimum(gap, 200).mean()
            if best is None or score < best[0]:
                best = score, gap, place, heading
        return (FOLLOWED, best[1:]) if best else ("other way", None)


class MapCheck:
    """Checks whether vehicles are on the roads or tracks of OpenStreetMap."""

    def __init__(self, ways, feed_check):
        self.name, self.feed_check = OSM, feed_check
        by_mode = defaultdict(list)
        for mode, usable, oneway, line in ways:
            if usable:
                by_mode[mode].append((oneway, line))
        self.networks = {mode: Network(ways) for mode, ways in by_mode.items()}

    def line(self, track):
        return self.feed_check.line(track)

    def follow(self, track):
        network = self.networks.get(self.feed_check.feed.modes.get(self.line(track)))
        if network is None:
            return "unknown line", None
        heading = track.heading()
        return FOLLOWED, (network.distance(track.points, heading), track.points, heading)


def unique_rows(rows):
    """np.unique for the rows of an integer table, with the row number of each input row."""
    found, inverse = np.unique(rows, axis=0, return_inverse=True)
    return found, inverse.ravel()


def examine(path, share, shares):
    """Everything that the report needs from one file of positions, or from a share of it."""
    outcome = [Counter() for _ in CHECKS]
    columns = []
    for number, track in enumerate(read_tracks(path, share, shares)):
        size, line = len(track.times), LINES.get(CHECKS[0].line(track), -1)
        row = [np.full(size, number), np.full(size, line), track.times, *track.points.T]
        for check, counts in zip(CHECKS, outcome):
            result, found = check.follow(track)
            values = np.full((4, size), np.nan)
            if found:
                gap, place, heading = found
                on = np.flatnonzero(gap <= LIMIT)
                if len(on):
                    # Before a vehicle joins its shape and after it leaves it for good, it may be
                    # on the way to its first stop or to a depot.
                    part = slice(on[0], on[-1] + 1)
                    octant = np.round(np.degrees(np.arctan2(*heading.T)) / 45) % 8
                    values[:, part] = np.vstack([gap, *np.floor(place.T / CELL), octant])[:, part]
                else:
                    result = "never on it"
            counts[result, track.line or CHECKS[0].line(track)] += 1
            row += list(values)
        columns.append(np.vstack(row))
    if not columns:
        return outcome, None, None
    table = np.concatenate(columns, axis=1)
    track, line, times, points = table[0], table[1], table[2], table[3:5].T
    gaps = table[5::4]
    parts = []
    for index, gap in enumerate(gaps):
        valid = ~np.isnan(gap)
        cells = np.column_stack([line, *table[6 + 4 * index:9 + 4 * index]])[valid].astype(int)
        keys, key = unique_rows(cells)
        # Each vehicle counts once in a cell.
        visits, visit = unique_rows(np.column_stack([key, track[valid].astype(int)]))
        away = np.bincount(visit, gap[valid] > LIMIT) * 2 >= np.bincount(visit)
        passes = np.bincount(visits[:, 0], minlength=len(keys))
        left = np.bincount(visits[:, 0], away, minlength=len(keys)).astype(int)
        far = gap[valid] > LIMIT
        spread = Counter()
        for number in np.unique(cells[:, 0]):
            spread[int(number)] = np.histogram(gap[valid][cells[:, 0] == number], BINS)[0]
        parts.append((keys, passes, left, cells[far], times[valid][far], points[valid][far], gaps[:, valid][:, far], spread))
    return outcome, parts, (times.min(), times.max())


class Result:
    """What all files together say about one feed or the map."""

    def __init__(self, parts):
        self.passes, self.left, self.spread = Counter(), Counter(), defaultdict(lambda: np.zeros(len(BINS) - 1, int))
        for keys, passes, left, *_, spread in parts:
            for key, all_passes, gone in zip(map(tuple, keys.tolist()), passes.tolist(), left.tolist()):
                self.passes[key] += all_passes
                self.left[key] += gone
            for line, counts in spread.items():
                self.spread[line] += counts
        self.cells, self.times, self.points = (np.concatenate([part[index] for part in parts]) for index in (3, 4, 5))
        self.gaps = np.concatenate([part[6] for part in parts], axis=1)

        self.histogram = sum(self.spread.values(), np.zeros(len(BINS) - 1, int))
        self.count = int(self.histogram.sum())

    def quantile(self, share):
        """The distance that this share of the positions does not exceed."""
        if not self.count:
            return "–"
        return f"{BINS[np.searchsorted(np.cumsum(self.histogram), share * self.count) + 1]:.1f} m"

    def within(self):
        return f"{self.histogram[BINS[:-1] < LIMIT].sum() / self.count:.1%}" if self.count else "–"

    def places(self, passes):
        """Groups of neighbouring cells in which at least half of the vehicles were off."""
        bad = {key for key, count in self.passes.items() if count >= passes and self.left[key] * 2 >= count}
        by_square = defaultdict(list)
        for key in bad:
            by_square[key[1:3]].append(key)
        group = {}
        for start in sorted(by_square):
            queue = [] if start in group else [start]
            while queue:
                square = queue.pop()
                if square not in group:
                    group[square] = start
                    queue += [near for x in (-1, 0, 1) for y in (-1, 0, 1)
                              if (near := (square[0] + x, square[1] + y)) in by_square]
        if not bad:
            return []
        keys, key = unique_rows(self.cells)
        names = sorted(set(group.values()))
        number = {name: index for index, name in enumerate(names)}
        owner = np.array([number[group[tuple(one[1:3])]] if tuple(one) in bad else -1 for one in keys.tolist()])[key]
        result = []
        for index, name in enumerate(names):
            mine = owner == index
            counts = {}
            for one in sorted(key for key in bad if group[key[1:3]] == name):
                counts[one[0]] = max(counts.get(one[0], (0, 0)), (self.passes[one], self.left[one]))
            result.append((counts, self.times[mine], self.points[mine], self.gaps[:, mine]))
        return result


@dataclass
class Place:
    number: int
    stop: str
    middle: np.ndarray
    lines: list
    passes: int
    left: int
    points: np.ndarray
    gaps: list  # typical distance to every feed and the map, for the positions that were off
    first: dt.date
    last: dt.date

    @property
    def size(self):
        return int(round(np.hypot(*np.ptp(self.points, axis=0)), -1))


def describe(found, own, zone, names, stops):
    """Turns the groups of cells into places, the most important first."""
    places = []
    for counts, times, points, gaps in found:
        points = points[np.lexsort(points.T)]  # so that a tie does not depend on the order of the files
        middle = points[np.hypot(*(points - np.median(points, axis=0)).T).argmin()]
        typical = [np.nanmedian(gap) if (~np.isnan(gap)).any() else None for gap in gaps]
        days = [dt.datetime.fromtimestamp(time, zone).date() for time in (times.min(), times.max())]
        places.append(Place(0, stops[1][stops[0].query(middle)[1]], middle,
                            sorted((names[line] for line in counts), key=lambda line: (len(line), line)),
                            sum(all_passes for all_passes, _ in counts.values()),
                            sum(gone for _, gone in counts.values()), points, typical, *days))
    places.sort(key=lambda place: (-place.left * max(place.size, CELL) * place.gaps[own], place.middle.tolist()))
    for number, place in enumerate(places, 1):
        place.number = number
    return places


def meaning(place, own):
    """What the other feeds and the map say about a place."""
    result = []
    for index, (check, gap) in enumerate(zip(CHECKS, place.gaps)):
        if index != own and gap is not None:
            result.append(f"{check.name} fits" if gap <= LIMIT else f"{check.name} is off by {gap:.0f} m")
    return ", ".join(result)


def report(results, outcomes, places, passes, relations, times):
    period = [dt.datetime.fromtimestamp(time, ZONE).strftime("%Y-%m-%d %H:%M") for time in times]
    print(f"# Live check\n\nPositions from {period[0]} to {period[1]}. Off means more than {LIMIT} m away.\n")
    print("| | " + " | ".join(check.name for check in CHECKS) + " |\n| --- |" + " ---: |" * len(CHECKS))
    rows = {"Tracks compared": lambda i: sum(n for (kind, _), n in outcomes[i].items() if kind == FOLLOWED),
            "Positions compared": lambda i: results[i].count,
            "Typical distance": lambda i: results[i].quantile(0.5),
            "90% are within": lambda i: results[i].quantile(0.9),
            f"Within {LIMIT} m": lambda i: results[i].within(),
            "Places where vehicles leave it": lambda i: len(places[i])}
    for name, value in rows.items():
        print(f"| {name} | " + " | ".join(str(value(index)) for index in range(len(CHECKS))) + " |")

    for index, check in enumerate(CHECKS):
        print(f"\n## {check.name}\n")
        if check.name != OSM:
            seen = {line for (kind, line) in outcomes[index] if kind == FOLLOWED}
            seen = {check.feed.routes.get(line, line) for line in seen} & set(check.feed.modes)
            print(f"Positions from {len(seen)} of {len(check.feed.modes)} lines. Not compared:\n")
            for kind, text in REASONS.items():
                lines = Counter({line: n for (reason, line), n in outcomes[index].items() if reason == kind})
                if lines:
                    print(f"- {sum(lines.values())} tracks: {text} ({', '.join(line or '?' for line, _ in lines.most_common(8))}"
                          f"{', …' if len(lines) > 8 else ''})")
            print()
        if not places[index]:
            print(f"No place where at least half of {passes} or more vehicles were off.")
            continue
        print("| # | Near stop | Lines | Off | Distance | Size | Seen | At these positions |\n"
              "| ---: | --- | --- | ---: | ---: | ---: | --- | --- |")
        for place in places[index]:
            lat, lon = PLANE.degrees(place.middle).round(5)
            link = f"https://www.openstreetmap.org/?mlat={lat}&mlon={lon}#map=17/{lat}/{lon}"
            seen = f"{place.first:%d %b}" + (f" – {place.last:%d %b}" if place.last != place.first else "")
            print(f"| {place.number} | [{place.stop}]({link}) | {', '.join(place.lines)} | {place.left} of {place.passes} "
                  f"| {place.gaps[index]:.0f} m | {f'{place.size} m' if place.size else 'one spot'} | {seen} "
                  f"| {meaning(place, index)} |")
        if relations:
            print("\nRoute relations that pass there, to open in Relatify:\n")
            for place in places[index]:
                links = [f"[{name}](https://relatify.monicz.dev/?relation={number}&load=1)" for line in place.lines
                         for number, name, tree in relations.get(line, ()) if tree.query(place.points)[0].min() < 80]
                print(f"- {place.number}. {place.stop}: {', '.join(links) or 'none'}")


def draw(place, own, ways, path):
    """Draws the shapes of the lines at a place, and the vehicles that were off."""
    import matplotlib
    matplotlib.use("Agg")
    import matplotlib.pyplot as plt

    low, high = place.points.min(0) - 150, place.points.max(0) + 150
    size = 10 / (high - low).max()
    figure, axes = plt.subplots(figsize=np.maximum((high - low)[::-1] * size, 5))
    for mode, usable, _, line in ways:
        if (line.max(0) >= low).all() and (line.min(0) <= high).all():
            axes.plot(line[:, 1], line[:, 0], zorder=1, color="#aaa" if usable else "#ddd",
                      lw=(4 if mode == "road" else 1.5) if usable else 1)
    colors = iter(("#d62728", "#1f77b4", "#9467bd", "#ff7f0e"))
    for check in CHECKS:
        if check.name == OSM:
            continue
        color, label = next(colors, "k"), check.name
        for shape in sorted({trip.shape for trip in check.feed.trips.values() if trip.line in place.lines}):
            if shape in check.feed.shapes:
                line = PLANE.metres(check.feed.shapes[shape])
                axes.plot(line[:, 1], line[:, 0], color=color, lw=2, alpha=0.6, zorder=2, label=label)
                label = None
    axes.scatter(place.points[:, 1], place.points[:, 0], s=22, color="#2ca02c", edgecolor="k", lw=0.4, zorder=3,
                 label=f"off {CHECKS[own].name}")
    axes.set(xlim=(low[1], high[1]), ylim=(low[0], high[0]), aspect="equal", xticks=[], yticks=[],
             title=f"{place.number}. {place.stop}: {', '.join(place.lines[:12])}")
    axes.legend(loc="upper right")
    if ways:
        axes.text(0.01, 0.01, "Map data © OpenStreetMap contributors", transform=axes.transAxes, zorder=4)
    figure.savefig(path, dpi=80, bbox_inches="tight")
    plt.close(figure)


def main():
    global BOX, CHECKS, LINES, PLANE, ZONE, LIMIT
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--config", type=File, required=True, help="the same file as for collect.py")
    parser.add_argument("--positions", type=File, required=True, help="directory that collect.py wrote")
    parser.add_argument("--from", dest="start", default="", help="first file to read, as YYYY-MM-DD (UTC)")
    parser.add_argument("--to", dest="end", default="9999", help="last file to read")
    parser.add_argument("--osm", type=File, help="extract that covers the feed (.osm.pbf)")
    parser.add_argument("--out", type=File, default=File("live-check"), help="directory for maps and OSM exports")
    parser.add_argument("--maps", type=int, default=0, metavar="N", help="draw the first N places of each feed")
    parser.add_argument("--limit", type=float, default=LIMIT, help="metres from a shape that count as off (%(default)s)")
    parser.add_argument("--passes", type=int, default=PASSES, help="vehicles needed to judge a place (%(default)s)")
    parser.add_argument("feeds", nargs="+")
    args = parser.parse_args()
    LIMIT = args.limit
    config = tomllib.loads(args.config.read_text(encoding="utf-8"))
    sources = {source["name"] for source in config["source"]}
    files = [path for path in sorted(args.positions.glob("*.csv"))
             if path.stem[:-11] in sources and args.start <= path.stem[-10:] <= args.end]
    if not files:
        parser.error(f"no positions of {', '.join(sorted(sources))} in {args.positions}")

    feeds = [Feed(path) for path in args.feeds]
    corners = np.concatenate([line for feed in feeds for line in feed.shapes.values()]
                             or [[stop[1:] for stop in feed.stops] for feed in feeds])
    BOX = (*(corners.min(0) - 0.05), *(corners.max(0) + 0.05))
    PLANE, ZONE = Plane(corners[:, 0].mean()), feeds[0].zone
    CHECKS = [FeedCheck(File(path).stem, feed, config, PLANE) for path, feed in zip(args.feeds, feeds)]
    names = sorted({line for feed in feeds for line in feed.modes})
    LINES = {line: number for number, line in enumerate(names)}
    ways, relations = [], {}
    if args.osm or args.maps:
        args.out.mkdir(parents=True, exist_ok=True)
    if args.osm:
        ways = list(read_ways(export(args.osm, "lines", BOX, args.out), PLANE))
        CHECKS.append(MapCheck(ways, CHECKS[0]))
    for feed in feeds:  # read before the work is split
        feed.dates, feed.by_line

    # Forked workers share the feeds and the map.
    workers = min(os.cpu_count() or 1, 6)
    shares = {path: math.ceil(path.stat().st_size / CHUNK) for path in files}
    with multiprocessing.get_context("fork").Pool(workers) as pool:
        found = pool.starmap(examine, [(path, share, shares[path]) for path in files for share in range(shares[path])], 1)
    outcomes = [sum((one[0][index] for one in found), Counter()) for index in range(len(CHECKS))]
    parts = [one[1] for one in found if one[1]]
    if not parts:
        parser.error("no vehicle moved in these files")
    results = [Result([part[index] for part in parts]) for index in range(len(CHECKS))]
    times = min(one[2][0] for one in found if one[1]), max(one[2][1] for one in found if one[1])
    stops = cKDTree(PLANE.metres([stop[1:] for stop in feeds[0].stops])), [stop[0] for stop in feeds[0].stops]
    places = [describe(result.places(args.passes), index, ZONE, names, stops) for index, result in enumerate(results)]
    if args.osm:
        lines = {line for found in places for place in found for line in place.lines}
        relations = read_relations(export(args.osm, "multilinestrings", BOX, args.out), PLANE, lines)
    report(results, outcomes, places, args.passes, relations, times)
    for index, check in enumerate(CHECKS):
        for place in places[index][:args.maps]:
            draw(place, index, ways, args.out / f"{check.name}-{place.number:02}.png")


if __name__ == "__main__":
    main()
