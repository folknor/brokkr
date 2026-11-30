//! Parsed bounding boxes and geometry conversions.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, de};

/// Four finite bbox coordinates in `lon_min,lat_min,lon_max,lat_max` order.
///
/// Parsing enforces geographic bounds and min/max ordering. The original
/// spelling is retained for config reporting.
#[derive(Debug, Clone, PartialEq)]
pub struct Bbox {
    coordinates: [f64; 4],
    source: String,
}

impl FromStr for Bbox {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let parts: Vec<&str> = value.split(',').collect();
        if parts.len() != 4 {
            return Err(format!(
                "config: bbox must have 4 comma-separated values, got {}: '{value}'",
                parts.len()
            ));
        }

        let mut coordinates = [0.0; 4];
        for (index, part) in parts.iter().enumerate() {
            let trimmed = part.trim();
            let coordinate = trimmed.parse::<f64>().map_err(|_| {
                format!("config: bbox component {index} is not a number: '{trimmed}'")
            })?;
            if !coordinate.is_finite() {
                return Err(format!(
                    "config: bbox component {index} is not finite: '{trimmed}'"
                ));
            }
            coordinates[index] = coordinate;
        }

        let [lon_min, lat_min, lon_max, lat_max] = coordinates;
        if !(-180.0..=180.0).contains(&lon_min) || !(-180.0..=180.0).contains(&lon_max) {
            return Err(format!(
                "bbox longitude coordinates must be between -180 and 180: '{value}'"
            ));
        }
        if !(-90.0..=90.0).contains(&lat_min) || !(-90.0..=90.0).contains(&lat_max) {
            return Err(format!(
                "bbox latitude coordinates must be between -90 and 90: '{value}'"
            ));
        }
        if lon_min > lon_max {
            return Err(format!(
                "bbox longitude minimum ({lon_min}) must be <= maximum ({lon_max})"
            ));
        }
        if lat_min > lat_max {
            return Err(format!(
                "bbox latitude minimum ({lat_min}) must be <= maximum ({lat_max})"
            ));
        }

        Ok(Self {
            coordinates,
            source: value.to_owned(),
        })
    }
}

impl<'de> Deserialize<'de> for Bbox {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        value.parse().map_err(de::Error::custom)
    }
}

impl fmt::Display for Bbox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.source)
    }
}
