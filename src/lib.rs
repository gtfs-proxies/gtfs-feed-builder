//! Builds one GTFS feed from archives that each cover different dates.

mod archive;
mod calendar;
mod check;
mod config;
mod course;
mod merge;
mod osm;
mod rail;
mod report;
mod shapes;
mod text;
mod write;

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use rayon::prelude::*;

pub use calendar::Day;
pub use config::Config;
pub use report::Report;

use calendar::Days;
use merge::Source;
use report::ArchiveUse;

pub struct Options {
    pub inputs: Vec<PathBuf>,
    pub output: PathBuf,
    pub feed_version: String,
    pub today: Day,
    pub keep_past_days: u16,
    /// How many dates from `today` on must have trips.
    pub require_days: u16,
    /// OpenStreetMap extract (`.osm.pbf`) whose roads and tracks the shapes should follow.
    pub osm: Option<PathBuf>,
}

/// The part of an archive that decides which dates it can speak for.
struct Candidate {
    path: PathBuf,
    name: String,
    services: BTreeMap<String, Days>,
    trips_per_service: HashMap<String, usize>,
    /// Trips whose service is not in the calendar, so that they have no dates.
    unknown_service: usize,
}

fn read_candidate(path: PathBuf) -> Result<Candidate> {
    let small = ["calendar.txt", "calendar_dates.txt", "trips.txt"];
    let tables = archive::read_tables(&path, |name| small.contains(&name))?;
    let context = || format!("cannot use {}", path.display());
    let mut services =
        calendar::service_days(tables.get("calendar.txt"), tables.get("calendar_dates.txt"))
            .with_context(context)?;
    // A service without trips must not claim a date that another archive can fill.
    let trips = tables
        .get("trips.txt")
        .context("missing trips.txt")
        .with_context(context)?;
    let mut trips_per_service: HashMap<String, usize> = HashMap::new();
    let service = trips.require("service_id").with_context(context)?;
    trips
        .for_each(|_, row| {
            let id = text::clean(&row[service]);
            match trips_per_service.get_mut(&*id) {
                Some(trips) => *trips += 1,
                None => {
                    trips_per_service.insert(id.into_owned(), 1);
                }
            }
            Ok(())
        })
        .with_context(context)?;
    let unknown_service = trips_per_service
        .iter()
        .filter(|(id, _)| !services.contains_key(*id))
        .map(|(_, trips)| trips)
        .sum();
    services.retain(|id, _| trips_per_service.contains_key(id));
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    Ok(Candidate {
        path,
        name,
        services,
        trips_per_service,
        unknown_service,
    })
}

/// For every date from `from` on, the most trips that any archive lists, and its name.
fn most_trips(candidates: &[Candidate], from: Day) -> BTreeMap<Day, (usize, String)> {
    let mut most: BTreeMap<Day, (usize, String)> = BTreeMap::new();
    for candidate in candidates {
        let mut trips_per_day: BTreeMap<Day, usize> = BTreeMap::new();
        for (service, days) in &candidate.services {
            for day in days.range(from..) {
                *trips_per_day.entry(*day).or_default() += candidate.trips_per_service[service];
            }
        }
        for (day, trips) in trips_per_day {
            if most.get(&day).is_none_or(|(most, _)| trips > *most) {
                most.insert(day, (trips, candidate.name.clone()));
            }
        }
    }
    most
}

/// Build the feed and write it to `options.output`. Nothing is written on failure.
pub fn build(options: &Options, config: &Config) -> Result<Report> {
    ensure!(!options.inputs.is_empty(), "no input archives");
    let mut candidates = options
        .inputs
        .par_iter()
        .map(|path| read_candidate(path.clone()))
        .collect::<Result<Vec<_>>>()?;
    // Archive names carry their version, so a later name is a newer archive.
    candidates.sort_by(|a, b| b.name.cmp(&a.name));
    if let Some(pair) = candidates
        .windows(2)
        .find(|pair| pair[0].name == pair[1].name)
    {
        anyhow::bail!("two input archives are called {}", pair[0].name);
    }

    let covered: Vec<Days> = candidates
        .iter()
        .map(|c| c.services.values().flatten().copied().collect())
        .collect();
    let from = Day(options.today.0 - i32::from(options.keep_past_days));
    let chosen = calendar::choose_archives(&covered, from);
    ensure!(
        !chosen.is_empty(),
        "no archive has trips on {} or later",
        from.iso()
    );
    let listed = most_trips(&candidates, from);

    let mut report = Report {
        feed_version: options.feed_version.clone(),
        ..Report::default()
    };
    let mut selected = Vec::new();
    for (index, candidate) in candidates.into_iter().enumerate() {
        let days: Days = chosen
            .iter()
            .filter(|(_, i)| **i == index)
            .map(|(day, _)| *day)
            .collect();
        if days.is_empty() {
            report.unused_archives.push(candidate.name);
            continue;
        }
        if candidate.unknown_service > 0 {
            report.dropped_trips.unknown_service += candidate.unknown_service;
            report.warnings.push(format!(
                "{}: trips left out because their service is not in the calendar: {}",
                candidate.name, candidate.unknown_service
            ));
        }
        report.archives.push(ArchiveUse {
            name: candidate.name.clone(),
            days: days.iter().map(|day| day.iso()).collect(),
        });
        let services = candidate
            .services
            .into_iter()
            .map(|(id, own)| (id, own.intersection(&days).copied().collect::<Days>()))
            .filter(|(_, own)| !own.is_empty())
            .collect();
        selected.push((candidate.name, candidate.path, services));
    }
    let sources = selected
        .into_par_iter()
        .map(|(name, path, days)| {
            Ok(Source {
                name,
                tables: archive::read_tables(&path, |_| true)?,
                days,
            })
        })
        .collect::<Result<Vec<_>>>()?;

    let merged = merge::merge(&sources, config, options, &mut report)?;
    let mut trips_per_day = BTreeMap::new();
    for day in merged.trips.iter().flat_map(|trip| &trip.days) {
        *trips_per_day.entry(*day).or_default() += 1;
    }
    check::require_service(&trips_per_day, options.today, options.require_days)?;
    check::require_full_days(&trips_per_day, &listed)?;
    let blocks: Vec<check::BlockTrip> = merged
        .trips
        .iter()
        .filter_map(|trip| {
            let (block, start, end) = trip.block()?;
            Some(check::BlockTrip {
                block,
                days: &trip.days,
                start,
                end,
            })
        })
        .collect();
    report.trips_overlapping_in_block = check::overlapping_blocks(&blocks);
    write::write_zip(&options.output, &merged.tables)?;
    Ok(report)
}
