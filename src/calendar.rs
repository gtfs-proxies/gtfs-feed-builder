//! Service dates: which archive speaks for which day, and how to write the result
//! with exactly one calendar row per service.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};

use crate::archive::Table;
use crate::text::clean;

/// A calendar date, counted in days since 1970-01-01.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Day(pub i32);

pub type Days = BTreeSet<Day>;

pub const WEEKDAYS: [&str; 7] = [
    "monday",
    "tuesday",
    "wednesday",
    "thursday",
    "friday",
    "saturday",
    "sunday",
];

impl Day {
    /// Days from a civil date in the proleptic Gregorian calendar.
    pub fn from_ymd(year: i32, month: i32, day: i32) -> Self {
        // Count years from March so that a leap day is the last day of its year.
        let (y, m) = if month > 2 {
            (year, month - 3)
        } else {
            (year - 1, month + 9)
        };
        let day_of_year = (153 * m + 2) / 5 + day - 1;
        Self(
            365 * y + y.div_euclid(4) - y.div_euclid(100) + y.div_euclid(400) + day_of_year
                - 719_468,
        )
    }

    pub fn ymd(self) -> (i32, i32, i32) {
        let days = self.0 + 719_468;
        let era = days.div_euclid(146_097);
        let day_of_era = days.rem_euclid(146_097);
        let year_of_era =
            (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
        let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
        let m = (5 * day_of_year + 2) / 153;
        let month = if m < 10 { m + 3 } else { m - 9 };
        let year = year_of_era + era * 400 + i32::from(month <= 2);
        (year, month, day_of_year - (153 * m + 2) / 5 + 1)
    }

    /// Parse `YYYYMMDD`, or `YYYY-MM-DD`.
    pub fn parse(text: &str) -> Result<Self> {
        let digits = text.replace('-', "");
        let number = |range| digits.get(range).and_then(|part: &str| part.parse().ok());
        if digits.len() == 8
            && digits.bytes().all(|b| b.is_ascii_digit())
            && let (Some(y), Some(m), Some(d)) = (number(0..4), number(4..6), number(6..8))
        {
            let day = Self::from_ymd(y, m, d);
            if day.ymd() == (y, m, d) {
                return Ok(day);
            }
        }
        bail!("invalid date {text:?}")
    }

    /// The current date in UTC.
    pub fn today() -> Result<Self> {
        let seconds = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        Ok(Self(i32::try_from(seconds / 86_400)?))
    }

    /// Monday is 0.
    pub fn weekday(self) -> usize {
        (self.0 + 3).rem_euclid(7) as usize
    }

    pub fn iso(self) -> String {
        let (y, m, d) = self.ymd();
        format!("{y:04}-{m:02}-{d:02}")
    }
}

/// The GTFS form, `YYYYMMDD`.
impl fmt::Display for Day {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (y, m, d) = self.ymd();
        write!(f, "{y:04}{m:02}{d:02}")
    }
}

/// The dates on which each service of one archive runs.
pub fn service_days(
    calendar: Option<&Table>,
    exceptions: Option<&Table>,
) -> Result<BTreeMap<String, Days>> {
    let mut services: BTreeMap<String, Days> = BTreeMap::new();
    if let Some(table) = calendar {
        let id = table.require("service_id")?;
        let start = table.require("start_date")?;
        let end = table.require("end_date")?;
        let mut flags = [0; 7];
        for (flag, name) in flags.iter_mut().zip(WEEKDAYS) {
            *flag = table.require(name)?;
        }
        table.for_each(|_, row| {
            let day = |column: usize| {
                Day::parse(&clean(&row[column])).with_context(|| format!("calendar.txt: {row:?}"))
            };
            let days = services.entry(clean(&row[id]).into_owned()).or_default();
            days.extend(
                (day(start)?.0..=day(end)?.0)
                    .map(Day)
                    .filter(|d| clean(&row[flags[d.weekday()]]) == "1"),
            );
            Ok(())
        })?;
    }
    if let Some(table) = exceptions {
        let id = table.require("service_id")?;
        let date = table.require("date")?;
        let kind = table.require("exception_type")?;
        table.for_each(|_, row| {
            let day = Day::parse(&clean(&row[date]))
                .with_context(|| format!("calendar_dates.txt: {row:?}"))?;
            let days = services.entry(clean(&row[id]).into_owned()).or_default();
            match &*clean(&row[kind]) {
                "1" => days.insert(day),
                "2" => days.remove(&day),
                _ => bail!("calendar_dates.txt: unknown exception_type in {row:?}"),
            };
            Ok(())
        })?;
    }
    Ok(services)
}

/// For every date from `from` on, pick the newest archive that has service on it.
/// `archives` is ordered newest first; the result maps dates to indexes into it.
pub fn choose_archives(archives: &[Days], from: Day) -> BTreeMap<Day, usize> {
    let mut chosen = BTreeMap::new();
    for (index, days) in archives.iter().enumerate() {
        for day in days.range(from..) {
            chosen.entry(*day).or_insert(index);
        }
    }
    chosen
}

/// Name every (original service, set of dates) pair. A service with a single date set
/// keeps its ID; otherwise the first date, and a counter if needed, tell the sets apart.
pub fn name_services(pairs: &BTreeSet<(String, Days)>) -> BTreeMap<(String, Days), String> {
    let mut sets_per_base: BTreeMap<&str, usize> = BTreeMap::new();
    for (base, _) in pairs {
        *sets_per_base.entry(base).or_default() += 1;
    }
    let mut taken: HashSet<String> = sets_per_base
        .iter()
        .filter(|(_, sets)| **sets == 1)
        .map(|(base, _)| (*base).to_owned())
        .collect();
    let mut names = BTreeMap::new();
    for pair in pairs {
        let (base, days) = pair;
        let name = match days.first() {
            Some(first) if sets_per_base[base.as_str()] > 1 => {
                let stem = format!("{base}_{first}");
                let name = std::iter::once(stem.clone())
                    .chain((2..).map(|n| format!("{stem}_{n}")))
                    .find(|name| !taken.contains(name))
                    .expect("the counter never runs out");
                taken.insert(name.clone());
                name
            }
            _ => base.clone(),
        };
        names.insert(pair.clone(), name);
    }
    names
}

/// One `calendar.txt` row plus the exceptions needed to describe a set of dates.
#[derive(Debug, PartialEq, Eq)]
pub struct Pattern {
    pub weekdays: [bool; 7],
    pub start: Day,
    pub end: Day,
    /// Dates to add (`true`) or remove (`false`).
    pub exceptions: Vec<(Day, bool)>,
}

/// Describe a non-empty set of dates. A weekday is switched on if the service runs on
/// most of its occurrences in the range, which keeps the exceptions few.
pub fn describe(days: &Days) -> Option<Pattern> {
    let (start, end) = (*days.first()?, *days.last()?);
    let mut balance = [0i32; 7];
    for day in (start.0..=end.0).map(Day) {
        balance[day.weekday()] += if days.contains(&day) { 1 } else { -1 };
    }
    let weekdays = balance.map(|b| b > 0);
    let exceptions = (start.0..=end.0)
        .map(Day)
        .filter(|day| days.contains(day) != weekdays[day.weekday()])
        .map(|day| (day, days.contains(&day)))
        .collect();
    Some(Pattern {
        weekdays,
        start,
        end,
        exceptions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(text: &str) -> Day {
        Day::parse(text).unwrap()
    }

    fn days(texts: &[&str]) -> Days {
        texts.iter().map(|t| day(t)).collect()
    }

    fn table(name: &str, text: &str) -> Table {
        Table::parse(name, text.as_bytes().to_vec()).unwrap()
    }

    #[test]
    fn dates_round_trip_through_leap_days_and_year_ends() {
        assert_eq!(Day::from_ymd(1970, 1, 1), Day(0));
        for text in ["20240229", "20261231", "20270101", "20000229", "21000301"] {
            assert_eq!(day(text).to_string(), text);
        }
        for number in -800_000..800_000 {
            let (y, m, d) = Day(number).ymd();
            assert_eq!(Day::from_ymd(y, m, d), Day(number));
        }
        assert_eq!(day("2026-12-24").weekday(), 3);
        assert_eq!(day("20261224").iso(), "2026-12-24");
    }

    #[test]
    fn rejects_impossible_dates() {
        for text in ["20260229", "20261301", "2026122", "", "2026122x"] {
            assert!(Day::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn service_days_follow_weekdays_and_exceptions_across_a_year_end() {
        let calendar = table(
            "calendar.txt",
            "service_id,monday,tuesday,wednesday,thursday,friday,saturday,sunday,start_date,end_date\n\
             W,1,1,1,1,1,0,0,20261230,20270104\n",
        );
        let exceptions = table(
            "calendar_dates.txt",
            "service_id,date,exception_type\nW,20270101,2\nS,20270101,1\n",
        );
        let services = service_days(Some(&calendar), Some(&exceptions)).unwrap();
        assert_eq!(services["W"], days(&["20261230", "20261231", "20270104"]));
        assert_eq!(services["S"], days(&["20270101"]));
    }

    #[test]
    fn newest_archive_wins_and_older_ones_fill_the_rest() {
        let newest = days(&["20261224", "20261225"]);
        let older = days(&["20261223", "20261225", "20261226"]);
        let chosen = choose_archives(&[newest, older], day("20261224"));
        assert_eq!(
            chosen.into_iter().collect::<Vec<_>>(),
            [
                (day("20261224"), 0),
                (day("20261225"), 0),
                (day("20261226"), 1)
            ]
        );
    }

    #[test]
    fn services_keep_their_id_only_when_it_is_unambiguous() {
        let one = days(&["20261227"]);
        let both = days(&["20261229", "20261230"]);
        let first = days(&["20261229"]);
        let pairs = BTreeSet::from([
            ("7".to_owned(), one.clone()),
            ("4".to_owned(), both.clone()),
            ("4".to_owned(), first.clone()),
        ]);
        let names = name_services(&pairs);
        assert_eq!(names[&("7".to_owned(), one)], "7");
        assert_eq!(names[&("4".to_owned(), first)], "4_20261229");
        assert_eq!(names[&("4".to_owned(), both)], "4_20261229_2");
    }

    #[test]
    fn generated_names_never_collide_with_an_original_id() {
        let a = days(&["20261229"]);
        let b = days(&["20261230"]);
        let pairs = BTreeSet::from([
            ("4".to_owned(), a.clone()),
            ("4".to_owned(), b.clone()),
            ("4_20261229".to_owned(), a),
        ]);
        let names: HashSet<String> = name_services(&pairs).into_values().collect();
        assert_eq!(names.len(), 3);
    }

    #[test]
    fn describing_dates_loses_nothing() {
        let sets = [
            days(&["20261229"]),
            days(&["20261229", "20261230", "20270107"]),
            days(&["20270104", "20270105", "20270107", "20270108", "20270111"]),
            days(&["20261201", "20261215", "20270105"]),
        ];
        for set in sets {
            let pattern = describe(&set).unwrap();
            let mut rebuilt: Days = (pattern.start.0..=pattern.end.0)
                .map(Day)
                .filter(|d| pattern.weekdays[d.weekday()])
                .collect();
            for (day, added) in pattern.exceptions {
                if added {
                    assert!(rebuilt.insert(day));
                } else {
                    assert!(rebuilt.remove(&day));
                }
            }
            assert_eq!(rebuilt, set);
        }
        assert_eq!(describe(&Days::new()), None);
    }
}
