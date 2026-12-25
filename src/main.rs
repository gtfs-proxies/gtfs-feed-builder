use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use gtfs_feed_builder::{Config, Day, Options, build};
use lexopt::prelude::*;

const HELP: &str = "\
Build one GTFS feed from archives that each cover different dates.

Usage: gtfs-feed-builder --config FILE --output FILE [options] ARCHIVE...

For every date, the archive with the highest file name that has service on it is used.

Options:
  --config FILE           Feed-specific rules (feed.toml)
  --output FILE           ZIP to write; left untouched if the build fails
  --feed-version TEXT     Value for feed_info.txt
  --keep-past-days N      Keep service from the last N days [default: 0]
  --require-days N        Fail unless today and the following days, N in total,
                          all have trips [default: 1]
  --today YYYY-MM-DD      Pretend it is this date [default: the current UTC date]
  --osm FILE              Move shapes onto the roads and tram tracks of this OpenStreetMap
                          extract (.osm.pbf), and give trains shapes along its railways
  --report FILE           Write a JSON report
  -h, --help              Show this help
  -V, --version           Show the version
";

struct Args {
    options: Options,
    config: PathBuf,
    report: Option<PathBuf>,
}

fn parse_args() -> Result<Option<Args>> {
    let (mut config, mut output, mut report, mut today) = (None, None, None, None);
    let (mut inputs, mut feed_version) = (Vec::new(), String::new());
    let (mut keep_past_days, mut require_days, mut osm) = (0, 1, None);
    let mut parser = lexopt::Parser::from_env();
    let path = |value: OsString| Some(PathBuf::from(value));
    while let Some(arg) = parser.next()? {
        match arg {
            Long("config") => config = path(parser.value()?),
            Long("output") => output = path(parser.value()?),
            Long("report") => report = path(parser.value()?),
            Long("feed-version") => feed_version = parser.value()?.string()?,
            Long("keep-past-days") => keep_past_days = parser.value()?.parse()?,
            Long("require-days") => require_days = parser.value()?.parse()?,
            Long("osm") => osm = path(parser.value()?),
            Long("today") => today = Some(Day::parse(&parser.value()?.string()?)?),
            Short('h') | Long("help") => {
                print!("{HELP}");
                return Ok(None);
            }
            Short('V') | Long("version") => {
                println!("gtfs-feed-builder {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            Value(value) => inputs.push(PathBuf::from(value)),
            _ => bail!(arg.unexpected()),
        }
    }
    Ok(Some(Args {
        options: Options {
            inputs,
            output: output.context("missing --output")?,
            feed_version,
            today: today.map_or_else(Day::today, Ok)?,
            keep_past_days,
            require_days,
            osm,
        },
        config: config.context("missing --config")?,
        report,
    }))
}

fn run() -> Result<()> {
    let Some(args) = parse_args()? else {
        return Ok(());
    };
    let started = Instant::now();
    let config = Config::load(&args.config)?;
    let report = build(&args.options, &config)?;
    for archive in &report.archives {
        eprintln!("{}: {}", archive.name, archive.days.join(" "));
    }
    for warning in &report.warnings {
        eprintln!("warning: {warning}");
    }
    eprintln!(
        "{} trips and {} services on {} days in {:.1}s",
        report.trips,
        report.services,
        report.trips_per_day.len(),
        started.elapsed().as_secs_f64()
    );
    if let Some(path) = &args.report {
        let json = serde_json::to_string_pretty(&report)? + "\n";
        std::fs::write(path, json).with_context(|| format!("cannot write {}", path.display()))?;
    }
    Ok(())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}
