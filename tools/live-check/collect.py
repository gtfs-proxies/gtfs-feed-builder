#!/usr/bin/env python3
"""Collect live vehicle positions, writing a row only when a vehicle has moved.

    collect.py --config examples/wroclaw.toml --feed feed.zip --hours 12 positions/

Writes positions/NAME-YYYY-MM-DD.csv for every source, with UTC dates. Needs only Python.
A source that fails is asked less and less often until it answers again.
"""

import argparse
import csv
import datetime as dt
from io import TextIOWrapper
import json
import os
from pathlib import Path
import ssl
import struct
import threading
import time
import tomllib
import urllib.parse
import urllib.request
import zipfile

COLUMNS = ("time", "vehicle", "reported", "line", "lat", "lon", "trip")


def download(source, data=None):
    # Keys can be kept out of the config: url = "https://example.org/feed.pb?key=${KEY}".
    request = urllib.request.Request(os.path.expandvars(source["url"]), data=data,
                                     headers={"User-Agent": "vehicle-position-logger/1.0"})
    with urllib.request.urlopen(request, timeout=20, context=source["tls"]) as response:
        return response.read()


def fields(message):
    """The numbered fields of a protobuf message."""
    position = 0

    def varint():
        nonlocal position
        result = shift = 0
        while True:
            byte = message[position]
            position += 1
            result |= (byte & 127) << shift
            shift += 7
            if byte < 128:
                return result

    while position < len(message):
        key = varint()
        kind = key & 7
        if kind == 0:
            yield key >> 3, varint()
            continue
        if kind not in (1, 2, 5):
            raise ValueError(f"unknown protobuf wire type {kind}")
        size = varint() if kind == 2 else 8 if kind == 1 else 4
        yield key >> 3, message[position:position + size]
        position += size


def gtfs_rt(source, lines):
    """A GTFS Realtime feed with vehicle positions."""
    for number, entity in fields(download(source)):
        vehicle = dict(fields(entity)).get(4) if number == 2 else None
        if vehicle is None:
            continue
        vehicle = dict(fields(vehicle))
        if 2 not in vehicle:
            continue
        trip, position, name = (dict(fields(vehicle.get(key, b""))) for key in (1, 2, 8))
        text = lambda message, key: message.get(key, b"").decode()
        latitude, longitude = (struct.unpack("<f", position[key])[0] for key in (1, 2))
        yield (text(name, 1) or text(name, 2) or text(trip, 1), vehicle.get(5, ""), text(trip, 5),
               latitude, longitude, text(trip, 1))


def mpk_wroclaw(source, lines):
    """The live map of MPK Wrocław. It wants the lines, and answers with x as the latitude."""
    if not lines:
        raise SystemExit("mpk-wroclaw needs --feed for the list of lines")
    form = [("busList[tram][]" if tram else "busList[bus][]", line.lower()) for line, tram in lines]
    for vehicle in json.loads(download(source, urllib.parse.urlencode(form).encode())):
        yield vehicle["k"], "", vehicle["name"], vehicle["x"], vehicle["y"], ""


# For another source write a function like these and add it here.
READERS = {"gtfs-rt": gtfs_rt, "mpk-wroclaw": mpk_wroclaw}


def collect(source, lines, folder, end):
    last, failures = {}, 0
    while time.time() < end:
        now = time.time()
        try:
            path = folder / f"{source['name']}-{dt.datetime.fromtimestamp(now, dt.timezone.utc):%Y-%m-%d}.csv"
            new = not path.exists()
            with open(path, "a", newline="", encoding="utf-8") as file:
                writer = csv.writer(file)
                if new:
                    writer.writerow(COLUMNS)
                for vehicle, reported, line, latitude, longitude, trip in READERS[source["kind"]](source, lines):
                    place = round(latitude, 6), round(longitude, 6), trip
                    if last.get(vehicle) != place:
                        last[vehicle] = place
                        writer.writerow((round(now, 1), vehicle, reported, line.upper(), *place))
            failures = 0
        except Exception as error:  # keep going for days, whatever a server answers
            failures += 1
            print(f"{dt.datetime.now():%F %T} {source['name']}: {error!r}"[:300], flush=True)
        wait = source["every"] * min(2**failures, 30)
        time.sleep(max(1, min(now + wait, end) - time.time()))


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--config", type=Path, required=True)
    parser.add_argument("--feed", type=Path, help="GTFS feed with the names of the lines")
    length = parser.add_mutually_exclusive_group(required=True)
    length.add_argument("--hours", type=float)
    length.add_argument("--until", type=dt.date.fromisoformat, metavar="YYYY-MM-DD", help="last day, in local time")
    parser.add_argument("folder", type=Path)
    args = parser.parse_args()
    if args.until:
        end = dt.datetime.combine(args.until + dt.timedelta(days=1), dt.time()).timestamp()
    else:
        end = time.time() + args.hours * 3600
    lines = []
    if args.feed:
        with zipfile.ZipFile(args.feed) as archive, archive.open("routes.txt") as raw:
            lines = sorted({(row["route_short_name"], row["route_type"] == "0")
                            for row in csv.DictReader(TextIOWrapper(raw, encoding="utf-8-sig"))})
    args.folder.mkdir(parents=True, exist_ok=True)
    threads = []
    for source in tomllib.loads(args.config.read_text(encoding="utf-8"))["source"]:
        source["tls"] = ssl.create_default_context()
        if "ca_file" in source:  # certificates that the server forgets to send
            source["tls"].load_verify_locations(args.config.parent / source["ca_file"])
        threads.append(threading.Thread(target=collect, args=(source, lines, args.folder, end)))
    for thread in threads:
        thread.start()
    for thread in threads:
        thread.join()


if __name__ == "__main__":
    main()
