# Checking a feed with live positions

Vehicles show where a line really runs. These scripts collect their positions and compare them with
the shapes of a feed, for all lines and trips. The result is a list of places where vehicles keep
leaving the shape.

It works for any GTFS feed whose operator publishes live positions. Several feeds can be checked
with the same positions, for example the source's feed and one built with `--osm`, and so can the
roads and tracks of OpenStreetMap.

| Script | Does |
| --- | --- |
| `collect.py` | writes live positions to CSV files; needs only Python |
| `check_live.py` | compares them with feeds and OpenStreetMap, and writes a report |

## Setup

Python 3.12 or later:

```
python3 -m venv venv && venv/bin/pip install -r requirements.txt
```

`--osm` also needs `ogr2ogr` from GDAL.

## Steps

1. **Collect positions.** Include a normal weekday, better a whole week: a place is judged only
   after three vehicles, and some trips run once a day.

   ```
   python3 collect.py --config examples/wroclaw.toml --feed feed.zip --hours 24 positions/
   ```

   To let it run for days in the background, make it a service in
   `~/.config/systemd/user/live-positions@.service`. It starts again after a restart or an error,
   and `--until` ends it:

   ```
   [Unit]
   Description=Live vehicle positions: %i

   [Service]
   WorkingDirectory=/path/to/live-positions
   ExecStart=/usr/bin/python3 collector/collect.py --config collector/examples/%i.toml --feed %i/feed.zip --until 2027-01-10 %i/positions
   Restart=on-failure
   RestartSec=60

   [Install]
   WantedBy=default.target
   ```

   ```
   systemctl --user enable --now live-positions@wroclaw    # and later: disable --now
   journalctl --user -u live-positions@wroclaw             # errors of the sources
   ```

   Save to a disk: `/tmp` is often in memory. A weekday of Wrocław is about 120 MB, larger cities take
   more. Nothing is collected while the computer sleeps, and logging out stops the service unless
   `loginctl enable-linger` is set. GitHub Actions is not suited: jobs end after six hours.

   Keep the feeds of these days too, or make sure that they can still be downloaded. Trip IDs often
   change with every release.

2. **Check the feed.** This can be repeated at any time while collecting.

   ```
   venv/bin/python check_live.py --config examples/wroclaw.toml --positions positions/ feed.zip > report.md
   ```

   With a second feed, the map, and drawings of the ten most important places of each:

   ```
   venv/bin/python check_live.py --config examples/wroclaw.toml --positions positions/ \
     --osm dolnoslaskie-latest.osm.pbf --maps 10 feed.zip feed-osm-experimental.zip > report.md
   ```

   The feeds have to contain the dates on which the positions were collected. The extract has to
   cover the whole feed. `--from` and `--to` choose dates, `--help` lists all options.

## Reading the report

**The table at the top** compares the feeds. The typical distance was 2.5 to 4.5 m in Wrocław and
Katowice. If it is more than about 10 m, the positions are too rough, or the feed is.

**"Not compared"** counts the positions that had no shape to compare with, and why. Look at it
before trusting a short list of places: a line whose vehicles were never on their shape has no
places, but its shape may be wrong from start to end.

**Places** are listed by importance: how many vehicles were off, how far, and for how long. "Off" is
the number of passes that were more than 15 m away, "Distance" is typical for these.
The last column says what else fits the same positions:

| | Then |
| --- | --- |
| OpenStreetMap or another feed fits | the shape is wrong or rough |
| the shape fits, OpenStreetMap is off | a road is missing, closed or one-way on the map |
| nothing fits | a diversion or a new road, or bad reception between tall buildings |

Look at the drawing before changing anything. A diversion can last for weeks and look like a
permanent route, so also look at the dates.

The Relatify links open the route relations of the lines that pass the place. For the shapes that
`gtfs-feed-builder --osm` makes, relations are only a hint. Correcting roads and one-way tags
changes more.

## How it compares

- If the source gives trip IDs, a position is compared with the shape of its trip. If it gives only
  the number of the line, it is compared with the shape that fits best, of the trips of that line
  that run at that time in that direction. So a wrong shape can be missed where another trip of the
  line has a correct one.
- What a vehicle does before it joins its shape and after it leaves it for good is left out, because
  that may be the way from or to a depot. So a mistake at the very start or end of a shape is missed.
- Every vehicle counts once in each square of 100 m. A square is bad if at least three vehicles
  passed and at least half of them were off. Bad squares next to each other are one place.
- For OpenStreetMap, the distance is to the nearest road that may be used in that direction, or to
  the nearest track. This does not notice a road that is on the map but closed to buses.

Tested with a simulated weekday of Wrocław, in which all vehicles were on the shapes of the city's
feed: 2.6 million positions with 3 m of noise gave no place for that feed. With two feeds and
OpenStreetMap this took about a minute.

## Another feed

1. Look for a GTFS Realtime feed with vehicle positions: on the operator's open data page, in the
   [Mobility Database](https://mobilitydatabase.org/) or at [transit.land](https://www.transit.land/).
   Without one, see what the operator's own live map downloads.
2. Copy a file from `examples/`. `kind = "gtfs-rt"` needs only a URL. Anything else needs a small
   function in `collect.py`, next to `mpk_wroclaw`.
3. Collect for a few minutes and check the feed. If the report counts many trips that the feed does
   not have, compare the `trip` column of the CSV file with `trips.txt` and set `trip_id`.

| Option of a `[[source]]` | |
| --- | --- |
| `name` | name of the CSV files |
| `kind` | `gtfs-rt` or `mpk-wroclaw` |
| `url` | may contain `${VARIABLE}` from the environment, for keys |
| `every` | seconds between requests |
| `trip_id` | pattern whose first group finds the live trip ID in the feed's trip ID, if they differ |
| `ca_file` | extra certificates, see below |

Be polite: ask no more often than the positions change, and read the terms of the source. MPK
Wrocław states no licence for its live map, for example. Finding mistakes in a feed is one thing, but
look into the licence before positions become the source of an edit in OpenStreetMap.

### Certificate errors

`unable to get local issuer certificate` usually means that the server does not send its whole
chain. Do not switch the check off. Get the missing certificates and name them as `ca_file`:

```
echo | openssl s_client -connect HOST:443 -servername HOST 2>/dev/null | openssl x509 -noout -ext authorityInfoAccess
```

This prints the address of the next certificate. Convert it with `openssl x509 -inform der`, and
repeat until the issuer is one that the system knows. `examples/ca.pem` was made like this. If it
stops working, the server probably has a certificate from another issuer.

## Tests

```
venv/bin/python -m unittest test_live_check.py
```
