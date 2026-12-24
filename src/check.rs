//! Checks on the merged feed.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Result, ensure};

use crate::calendar::{Day, Days};

/// Fail unless every one of the next `days` dates has at least one trip.
pub fn require_service(trips_per_day: &BTreeMap<Day, usize>, today: Day, days: u16) -> Result<()> {
    let empty: Vec<String> = (0..i32::from(days))
        .map(|offset| Day(today.0 + offset))
        .filter(|day| trips_per_day.get(day).copied().unwrap_or(0) == 0)
        .map(Day::iso)
        .collect();
    ensure!(
        empty.is_empty(),
        "no trips on {}; refusing to build a feed with empty days",
        empty.join(", ")
    );
    Ok(())
}

/// Fail if a date has less than a third of the trips that some archive lists for it: an
/// incomplete archive was chosen, or trips were lost on the way. In a normal batch, the
/// quietest holiday has about 40% of the trips of the busiest day.
pub fn require_full_days(
    trips_per_day: &BTreeMap<Day, usize>,
    listed: &BTreeMap<Day, (usize, String)>,
) -> Result<()> {
    let thin: Vec<String> = listed
        .iter()
        .filter_map(|(day, (most, archive))| {
            let trips = trips_per_day.get(day).copied().unwrap_or(0);
            let plural = if trips == 1 { "" } else { "s" };
            (trips * 3 < *most).then(|| {
                format!(
                    "{} has {trips} trip{plural}, {archive} has {most}",
                    day.iso()
                )
            })
        })
        .collect();
    ensure!(
        thin.is_empty(),
        "too few trips: {}; leave out the archive that is wrong",
        thin.join("; ")
    );
    Ok(())
}

pub struct BlockTrip<'a> {
    pub block: &'a str,
    pub days: &'a Days,
    /// Seconds after midnight.
    pub start: i32,
    pub end: i32,
}

/// Count trips that would need their vehicle to be in two places at once.
pub fn overlapping_blocks(trips: &[BlockTrip]) -> usize {
    let mut per_day: HashMap<(&str, Day), Vec<usize>> = HashMap::new();
    for (index, trip) in trips.iter().enumerate() {
        for day in trip.days {
            per_day.entry((trip.block, *day)).or_default().push(index);
        }
    }
    let mut overlapping = HashSet::new();
    for indexes in per_day.values_mut() {
        indexes.sort_by_key(|i| (trips[*i].start, trips[*i].end, *i));
        // The trip that ends last so far; it may contain several later ones.
        let mut longest = indexes[0];
        for &index in &indexes[1..] {
            if trips[index].start < trips[longest].end {
                overlapping.extend([index, longest]);
            }
            if trips[index].end > trips[longest].end {
                longest = index;
            }
        }
    }
    overlapping.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trip<'a>(days: &'a Days, start: i32, end: i32) -> BlockTrip<'a> {
        BlockTrip {
            block: "A/1",
            days,
            start,
            end,
        }
    }

    #[test]
    fn empty_days_are_named() {
        let trips = BTreeMap::from([(Day(10), 5), (Day(12), 5)]);
        let error = require_service(&trips, Day(10), 3).unwrap_err().to_string();
        assert!(error.contains(&Day(11).iso()), "{error}");
        assert!(!error.contains(&Day(12).iso()), "{error}");
        assert!(require_service(&trips, Day(10), 1).is_ok());
        assert!(require_service(&BTreeMap::new(), Day(10), 1).is_err());
    }

    #[test]
    fn finds_overlaps_hidden_behind_a_long_trip() {
        let day = Days::from([Day(1)]);
        let trips = [
            trip(&day, 0, 100),
            trip(&day, 10, 20),
            trip(&day, 30, 40),
            trip(&day, 100, 120),
        ];
        assert_eq!(overlapping_blocks(&trips), 3);
    }

    #[test]
    fn a_block_reused_on_another_day_does_not_overlap() {
        let (monday, tuesday) = (Days::from([Day(1)]), Days::from([Day(2)]));
        assert_eq!(
            overlapping_blocks(&[trip(&monday, 0, 100), trip(&tuesday, 50, 150)]),
            0
        );
    }
}
