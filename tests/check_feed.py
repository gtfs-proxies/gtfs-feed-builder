#!/usr/bin/env python3
"""Check a built feed against the archives it came from.

This recomputes the expected result with its own simple code, so that it does not
repeat a mistake made in the Rust program. For every date it requires exactly the trips
of the newest archive with service on that date, calling at the same stops at the same
times, except for the stops that the config leaves out.

    check_feed.py --config feed.toml --from 2026-12-17 feed.zip original/*.zip
"""

import argparse
from collections import Counter, defaultdict
import csv
import datetime as dt
from io import TextIOWrapper
import multiprocessing
from pathlib import Path
import sys
import tomllib
import zipfile

WEEKDAYS = ("monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday")
CALL = ("arrival_time", "departure_time", "stop_id", "stop_sequence")
# Columns that may be missing. Their values are cleaned.
CALL_OPTIONAL = ("pickup_type", "drop_off_type", "stop_headsign")


# No-break space, zero-width characters and stray byte order marks.
INVISIBLE = dict.fromkeys(map(ord, "\u00a0\u200b\u200c\u200d\ufeff"))


def clean(value):
    """The clean-up that the feed is expected to have, applied to source values."""
    return value.translate(INVISIBLE).strip()


def rows(archive, name):
    if name not in archive.namelist():
        return
    with archive.open(name) as raw, TextIOWrapper(raw, encoding="utf-8-sig", newline="") as text:
        yield from csv.DictReader(text, strict=True)


def date(text):
    return dt.datetime.strptime(text, "%Y%m%d").date()


def service_dates(archive):
    services = defaultdict(set)
    for row in rows(archive, "calendar.txt"):
        day, end = date(row["start_date"]), date(row["end_date"])
        while day <= end:
            if row[WEEKDAYS[day.weekday()]] == "1":
                services[row["service_id"]].add(day)
            day += dt.timedelta(days=1)
    for row in rows(archive, "calendar_dates.txt"):
        change = services[row["service_id"]].add if row["exception_type"] == "1" else \
            services[row["service_id"]].discard
        change(date(row["date"]))
    return services


def line(route):
    """What a passenger knows a route by."""
    name = clean(route.get("route_short_name", "")) or clean(route["route_long_name"]).lower()
    return name, route["route_type"]


def is_dropped(row, rules):
    code, name = row.get("stop_code", "").strip(), row["stop_name"].strip().lower()
    return any(
        code.startswith(rule.get("code_prefix", ""))
        and name.startswith(rule.get("name_prefix", "").lower())
        and rule.get("name_contains", "").lower() in name
        for rule in rules
    )


def read_calls(path, dropped):
    """The calls of every trip, in travel order."""
    calls = defaultdict(list)
    with zipfile.ZipFile(path) as archive, archive.open("stop_times.txt") as raw:
        reader = csv.reader(TextIOWrapper(raw, encoding="utf-8-sig", newline=""), strict=True)
        header = next(reader)
        trip, stop, sequence = (header.index(c) for c in ("trip_id", "stop_id", "stop_sequence"))
        columns = [header.index(c) for c in CALL]
        optional = [(c, header.index(c)) for c in CALL_OPTIONAL if c in header]
        for row in reader:
            if row[stop] not in dropped:
                # Leave out empty values, so that a missing column equals an empty one.
                extra = [(name, clean(row[c])) for name, c in optional if row[c]]
                calls[row[trip]].append((int(row[sequence]), *(row[c] for c in columns), *extra))
    return {trip: hash(tuple(sorted(c))) for trip, c in calls.items() if len(c) >= 2}


def read_archive(job):
    path, dropped = job
    with zipfile.ZipFile(path) as archive:
        services = service_dates(archive)
        trips = {row["trip_id"]: row for row in rows(archive, "trips.txt")}
        lines = {row["route_id"]: line(row) for row in rows(archive, "routes.txt")}
    return services, trips, read_calls(path, dropped), lines


def read_distances(path):
    """Problems with distances along shapes, which only the built feed has."""
    problems = Counter()
    with zipfile.ZipFile(path) as archive:
        length, last = {}, {}
        for row in rows(archive, "shapes.txt"):
            shape, at = row["shape_id"], float(row["shape_dist_traveled"])
            if at <= last.get(shape, -1):
                problems["shape points without increasing distance"] += 1
            length[shape] = last[shape] = at
        trips = {row["trip_id"]: row.get("shape_id", "") for row in rows(archive, "trips.txt")}
        used = set(trips.values()) - {""}
        problems["trips with a missing shape"] = len(used - length.keys())
        problems["shapes that no trip uses"] = len(length.keys() - used)
        previous = (None, 0.0)
        with archive.open("stop_times.txt") as raw:
            reader = csv.reader(TextIOWrapper(raw, encoding="utf-8-sig", newline=""), strict=True)
            header = next(reader)
            trip, distance = header.index("trip_id"), header.index("shape_dist_traveled")
            for row in reader:
                shape = trips[row[trip]]
                if (row[distance] == "") != (shape == ""):
                    problems["calls with a distance but no shape, or the reverse"] += 1
                if row[distance]:
                    at = float(row[distance])
                    if previous[0] == row[trip] and at <= previous[1]:
                        problems["calls without increasing distance"] += 1
                    if at > length[shape]:
                        problems["calls beyond the end of their shape"] += 1
                    previous = (row[trip], at)
    return problems


def read_extensions(job):
    """Per trip, the rows of the tables that belong to trips, apart from stop_times.

    For an archive, `names` has the trips to read, with their trip and route ID in the feed.
    """
    path, names = job
    found = {}
    with zipfile.ZipFile(path) as archive:
        for name in sorted(archive.namelist()):
            if name in ("trips.txt", "stop_times.txt") or not name.endswith(".txt"):
                continue
            with archive.open(name) as raw:
                reader = csv.reader(TextIOWrapper(raw, encoding="utf-8-sig", newline=""), strict=True)
                header = next(reader)
                if "trip_id" not in header:
                    continue
                trip = header.index("trip_id")
                stop = header.index("stop_id") if "stop_id" in header else None
                route = header.index("route_id") if "route_id" in header else None
                table = defaultdict(list)
                for row in reader:
                    if names is not None:
                        if row[trip] not in names:
                            continue
                        row[trip], new_route = names[row[trip]]
                        if route is not None and clean(row[route]) == original_id(new_route):
                            row[route] = new_route
                    table[row[trip]].append((row[stop] if stop is not None else "", tuple(row)))
                found[name] = table
    return found


def original_id(name):
    return name.rpartition("~")[0] or name


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--config", type=Path, required=True)
    parser.add_argument("--from", dest="start", type=dt.date.fromisoformat, required=True,
                        help="first date to compare")
    parser.add_argument("feed", type=Path)
    parser.add_argument("archives", type=Path, nargs="+")
    args = parser.parse_args()
    rules = tomllib.loads(args.config.read_text()).get("drop_stops", [])
    archives = sorted(args.archives, key=lambda path: path.name, reverse=True)

    # The newest archive that lists a stop decides whether it is left out.
    listed = {}
    for path in archives:
        with zipfile.ZipFile(path) as archive:
            for row in rows(archive, "stops.txt"):
                listed.setdefault(row["stop_id"], is_dropped(row, rules))
    dropped = {stop for stop, drop in listed.items() if drop}

    # Forked workers share the hash seed, so their hashes can be compared.
    with multiprocessing.get_context("fork").Pool() as pool:
        distances = pool.apply_async(read_distances, (args.feed,))
        built_extensions = pool.apply_async(read_extensions, ((args.feed, None),))
        *sources, built = pool.map(
            read_archive, [(path, dropped) for path in [*archives, args.feed]], chunksize=1)

        chosen = {}
        for index, (services, trips, *_) in enumerate(sources):
            in_use = {row["service_id"] for row in trips.values()}
            for service in in_use & services.keys():
                for day in services[service]:
                    if day >= args.start:
                        chosen.setdefault(day, index)

        problems = Counter()
        services, trips, calls, lines = built
        running = defaultdict(set)
        for trip, row in trips.items():
            for day in services[row["service_id"]]:
                running[day].add(trip)
        owners = {}
        for day in sorted(chosen.keys() | running.keys()):
            expected, actual = {}, {original_id(trip): trip for trip in running[day]}
            if len(actual) != len(running[day]):
                problems["trips present twice on one day"] += len(running[day]) - len(actual)
            if day in chosen:
                source_services, source_trips, source_calls, source_lines = sources[chosen[day]]
                expected = {
                    trip: row for trip, row in source_trips.items()
                    if day in source_services[row["service_id"]] and trip in source_calls
                }
            missing, extra = expected.keys() - actual.keys(), actual.keys() - expected.keys()
            problems["missing trips"] += len(missing)
            problems["extra trips"] += len(extra)
            for trip in expected.keys() & actual.keys():
                name = actual[trip]
                owners[name] = min(owners.get(name, len(sources)), chosen[day])
                if calls.get(name) != source_calls[trip]:
                    problems["trips with different stops or times"] += 1
                route, source_route = trips[name]["route_id"], clean(expected[trip]["route_id"])
                if original_id(route) != source_route:
                    problems["trips with a different route_id"] += 1
                if lines.get(route) != source_lines.get(source_route):
                    problems["trips on another line"] += 1
                for column in ("trip_headsign", "direction_id", "block_id"):
                    if trips[name].get(column, "") != clean(expected[trip].get(column, "")):
                        problems[f"trips with a different {column}"] += 1
            print(f"{day} {day:%a}: {len(actual):6} trips, {len(expected):6} expected"
                  + (f" from {archives[chosen[day]].name}" if day in chosen else ""))

        wanted = [{} for _ in sources]
        for name, index in owners.items():
            wanted[index][original_id(name)] = name, trips[name]["route_id"]
        source_extensions = pool.map(
            read_extensions, list(zip(archives, wanted)), chunksize=1)

        with zipfile.ZipFile(args.feed) as archive:
            stops = {row["stop_id"] for row in rows(archive, "stops.txt")}
            routes = {row["route_id"] for row in rows(archive, "routes.txt")}
            repeated = Counter(row["service_id"] for row in rows(archive, "calendar.txt"))
            agencies = {row.get("agency_id", "") for row in rows(archive, "agency.txt")}
            route_agencies = [row.get("agency_id", "") for row in rows(archive, "routes.txt")]
            named = {row.get("agency_id", "") for table in archive.namelist()
                     if table not in ("agency.txt", "routes.txt", "stop_times.txt", "shapes.txt")
                     for row in rows(archive, table)}
        problems["services with several calendar rows"] = sum(n > 1 for n in repeated.values())
        problems["trips on an unknown route"] = sum(t["route_id"] not in routes for t in trips.values())
        problems["routes of an unknown agency"] = sum(
            agency not in agencies for agency in route_agencies if agency)
        if all(route_agencies):  # otherwise any agency could be in use
            problems["agencies that nothing refers to"] = len(
                agencies - set(route_agencies) - named)
        problems["trips without calls"] = len(trips.keys() - calls.keys())
        problems.update(distances.get())

        built_tables = built_extensions.get()
        for name in sorted({n for tables in source_extensions for n in tables} | built_tables.keys()):
            count = 0
            for trip, index in owners.items():
                source = source_extensions[index].get(name, {}).get(trip, [])
                expected = [tuple(map(clean, row)) for stop, row in source if not stop or stop in stops]
                actual = [row for _, row in built_tables.get(name, {}).get(trip, [])]
                count += len(actual)
                if actual != expected:
                    problems[f"trips with different {name} rows"] += 1
            print(f"{name}: {count} rows compared")

    found = {problem: count for problem, count in problems.items() if count}
    for problem, count in found.items():
        print(f"PROBLEM: {count} {problem}")
    print("The feed matches its archives." if not found else "The feed does NOT match its archives.")
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
