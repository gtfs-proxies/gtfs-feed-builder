"""Roads, tracks and route relations of OpenStreetMap, exported with ogr2ogr (GDAL)."""

from collections import defaultdict
import csv
import re
import subprocess

import numpy as np
from scipy.spatial import cKDTree

from feeds import pieces

csv.field_size_limit(10**9)
# Ways with a highway tag that buses do not use.
NOT_DRIVABLE = {"footway", "path", "steps", "cycleway", "bridleway", "corridor", "elevator",
                "platform", "construction", "proposed"}
# Tags that let buses use a one-way road in both directions.
BOTH_WAYS = re.compile(r'"oneway:(bus|psv)"=>"no"|"(busway|cycleway:bus)[^"]*"=>"opposite')
TAG = re.compile(r'"((?:[^"\\]|\\.)*)"=>"((?:[^"\\]|\\.)*)"')
RAILWAYS = {"tram": "tram", "light_rail": "tram", "rail": "rail", "narrow_gauge": "rail"}


def export(pbf, layer, box, folder):
    """Exports one layer for an area. The result is kept, because this takes a while."""
    south, west, north, east = box
    name = f"{pbf.name.split('.')[0]}-{layer}-{south:.2f}-{west:.2f}-{north:.2f}-{east:.2f}.csv"
    path = folder / name
    if not path.exists() or path.stat().st_mtime < pbf.stat().st_mtime:
        part = folder / f"part-{name}"
        part.unlink(missing_ok=True)
        subprocess.run(["ogr2ogr", "-f", "CSV", part, pbf, layer, "-lco", "GEOMETRY=AS_WKT",
                        "-spat", *map(str, (west, south, east, north))], check=True, stdout=subprocess.DEVNULL)
        part.rename(path)
    return path


def lines(wkt, plane):
    """The lines of a WKT text, in metres."""
    for part in re.findall(r"\(([^()]+)\)", wkt):
        points = np.array([point.split() for point in part.split(",")], dtype=float)
        if len(points) > 1:
            yield plane.metres(points[:, ::-1])


def read_ways(path, plane):
    """Roads and tracks, as (mode, whether vehicles may use it, whether it is one-way, line)."""
    with open(path, encoding="utf-8", newline="") as file:
        for row in csv.DictReader(file):
            other = row["other_tags"] or ""
            tags = dict(TAG.findall(other))
            highway = row["highway"]
            mode = "road" if highway else RAILWAYS.get(row.get("railway") or tags.get("railway"))
            if mode:
                oneway = mode == "road" and not BOTH_WAYS.search(other) and (
                    tags.get("oneway") == "yes" or tags.get("junction") == "roundabout"
                    or highway in ("motorway", "motorway_link") and tags.get("oneway") != "no")
                for line in lines(row["WKT"], plane):
                    yield mode, highway not in NOT_DRIVABLE, oneway, line


def read_relations(path, plane, wanted):
    """The route relations of the wanted lines, as (id, name, points to search)."""
    result = defaultdict(list)
    with open(path, encoding="utf-8", newline="") as file:
        for row in csv.DictReader(file):
            tags = dict(TAG.findall(row["other_tags"] or "")) if row["type"] == "route" else {}
            line = tags.get("ref", "").upper()
            if tags.get("route") in ("bus", "trolleybus", "tram") and line in wanted:
                parts = list(lines(row["WKT"], plane))
                if parts:
                    result[line].append((row["osm_id"], row["name"], cKDTree(pieces(parts, 20)[0])))
    return result


class Network:
    """The roads or tracks that one mode can use."""

    def __init__(self, ways):
        self.points, self.heading, _, way = pieces([line for _, line in ways], 4)
        self.oneway = np.array([oneway for oneway, _ in ways])[way]
        self.tree = cKDTree(self.points)

    def distance(self, points, heading):
        """The distance to the nearest way that may be used in the direction of travel."""
        gap, index = self.tree.query(points)
        against = self.oneway[index] & ((self.heading[index] * heading).sum(1) < 0)
        if against.any():
            gaps, found = self.tree.query(points[against], k=min(80, len(self.points)))
            wrong = self.oneway[found] & ((self.heading[found] * heading[against][:, None]).sum(2) < 0)
            best = np.where(wrong, np.inf, gaps).min(1)
            gap[against] = np.where(np.isinf(best), gaps[:, -1], best)
        return gap
