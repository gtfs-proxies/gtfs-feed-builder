//! Feed-specific rules, read from `feed.toml` in the repository that publishes the feed.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::de::Error;
use serde::{Deserialize, Deserializer};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub feed_info: FeedInfo,
    #[serde(default)]
    pub attribution: Vec<Attribution>,
    /// Stops that are not for passengers. A stop is dropped if any rule matches.
    #[serde(default)]
    pub drop_stops: Vec<DropStop>,
    /// Key columns of tables that are not part of the GTFS specification.
    #[serde(default)]
    pub tables: BTreeMap<String, Vec<String>>,
    /// Columns to leave out, by table.
    #[serde(default)]
    pub drop_columns: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub shapes: Shapes,
    #[serde(default)]
    pub osm: Osm,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeedInfo {
    pub publisher_name: String,
    pub publisher_url: String,
    pub lang: String,
    #[serde(default)]
    pub contact_url: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attribution {
    pub organization_name: String,
    pub url: String,
    #[serde(default)]
    pub producer: bool,
    #[serde(default)]
    pub operator: bool,
    #[serde(default)]
    pub authority: bool,
}

/// All given conditions must hold. Names are compared in lower case.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DropStop {
    pub code_prefix: Option<String>,
    pub name_prefix: Option<String>,
    pub name_contains: Option<String>,
}

impl DropStop {
    pub fn matches(&self, code: &str, name: &str) -> bool {
        let name = name.to_lowercase();
        let holds =
            |rule: &Option<String>, test: &dyn Fn(&str) -> bool| rule.as_deref().is_none_or(test);
        let any = self.code_prefix.is_some()
            || self.name_prefix.is_some()
            || self.name_contains.is_some();
        any && holds(&self.code_prefix, &|p| code.starts_with(p))
            && holds(&self.name_prefix, &|p| name.starts_with(&p.to_lowercase()))
            && holds(&self.name_contains, &|p| name.contains(&p.to_lowercase()))
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Shapes {
    /// How far a simplified or shared shape may stray from the original, in metres.
    pub tolerance_m: f64,
    /// Metres per unit of the source's `stop_times.shape_dist_traveled`. The values
    /// only guide which pass of a loop a stop belongs to. Leave out if they are unusable.
    pub source_distance_unit_m: Option<f64>,
}

/// How to read OpenStreetMap, which is only used with `--osm`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Osm {
    /// The tags of stops in the map that have the feed's `stop_code`, such as `ref`, separated
    /// by commas and the most important first. Stops are always found by `gtfs:stop_id`.
    #[serde(deserialize_with = "comma_separated")]
    pub stop_code_tag: Vec<String>,
}

fn comma_separated<'de, D: Deserializer<'de>>(source: D) -> Result<Vec<String>, D::Error> {
    let text = String::deserialize(source)?;
    let names: Vec<String> = text.split(',').map(|name| name.trim().to_owned()).collect();
    if names.iter().any(String::is_empty) {
        return Err(D::Error::custom(format!("a name is missing in \"{text}\"")));
    }
    Ok(names)
}

impl Default for Shapes {
    fn default() -> Self {
        Self {
            tolerance_m: 0.64,
            source_distance_unit_m: None,
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        toml::from_str(&text).with_context(|| format!("invalid config {}", path.display()))
    }
}
