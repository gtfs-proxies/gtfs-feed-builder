# AGENTS.md

Builds one GTFS feed from archives that each cover different dates. Read `README.md` first:
the merge rules there are the specification.

## Rules
- Never merge by `service_id` alone. Upstream reuses it for different trips and dates.
- Keep the output deterministic: no timestamps, no hash map order, sorted rows.
- Fail instead of writing a feed with empty days or silently dropped data. Anything left out
  is counted in the report.
- Rules for one feed belong in that feed's `feed.toml`, not in the code. Add an option only
  when a feed needs it.
- `gtfstidy` is GPL-2.0 and this project is MIT: do not port its code.
- Keep `tests/check_feed.py` independent of the Rust code.
- Releases are pinned by version and checksum in the feed repositories. Never move a tag or
  replace a released file.

## Modules
- `archive`: reads ZIP and CSV; tables stay raw, callers keep byte ranges.
- `calendar`: dates, choosing archives, naming services.
- `merge`: trips, stops, references and all output tables.
- `shapes`: simplifying, sharing, and placing stops along a line.
- `osm`: reads roads, tracks, stops and routes from OpenStreetMap and moves shapes onto the
  roads and tracks (`--osm`). `osm/connect` finds the way of buses without a shape.
- `rail`: finds the way of trains along railway tracks from stop to stop, also for trips
  without a shape (`--osm`).
- `course`: the search for the cheapest way from stop to stop, for buses and trains.
- `check`: the empty-day gate and block overlaps.
- `text`, `write`, `report`, `config`: what their names say.

`tools/live-check` is separate from the program: Python scripts that compare any feed with live
vehicle positions. Its `README.md` has the details.

## Before committing
Run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test`. After a
change to merging or shapes, also build from real archives and run `tests/check_feed.py` and
the MobilityData validator. After a change to `tools/live-check`, run
`python3 -m unittest discover tools/live-check` with its `requirements.txt` installed.
