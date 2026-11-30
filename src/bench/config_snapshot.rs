//! Stored bench configuration snapshots. The writer emits marked TOML.
//! Historical TOML and the historical JSON fallback have a shared reader.

use serde_json::Value as Json;

const PREFIX: &str = "# brokkr-config-v";
const VERSION: &str = "1";

/// The key the historical TOML serializer used for datetimes in JSON.
const DATETIME_KEY: &str = "$__toml_private_datetime";

pub(super) enum Snapshot {
    Toml(toml::Table),
    LegacyJson(serde_json::Map<String, Json>),
}

impl Snapshot {
    pub(super) fn encode(table: &toml::Table) -> Result<String, toml::ser::Error> {
        Ok(format!("{PREFIX}{VERSION}\n{}", toml::to_string(table)?))
    }

    pub(super) fn decode(text: &str) -> Result<Self, &'static str> {
        if let Some(version) = text.strip_prefix(PREFIX) {
            if version.lines().next() != Some(VERSION) {
                return Err("its stored config has an unsupported snapshot version");
            }
            return toml::from_str(text)
                .map(Self::Toml)
                .map_err(|_| "its versioned stored config is invalid TOML");
        }
        if let Ok(table) = toml::from_str(text) {
            return Ok(Self::Toml(table));
        }
        match serde_json::from_str(text) {
            Ok(Json::Object(map)) => Ok(Self::LegacyJson(map)),
            _ => Err("its stored config is readable as neither TOML nor JSON"),
        }
    }

    pub(super) fn table(&self) -> Table<'_> {
        match self {
            Self::Toml(table) => Table::Toml(table),
            Self::LegacyJson(map) => Table::Json(map),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Table<'a> {
    Toml(&'a toml::Table),
    Json(&'a serde_json::Map<String, Json>),
}

impl<'a> Table<'a> {
    pub(super) fn get(self, key: &str) -> Option<Value<'a>> {
        match self {
            Self::Toml(table) => table.get(key).map(Value::Toml),
            Self::Json(map) => map.get(key).map(Value::Json),
        }
    }

    pub(super) fn keys(self) -> Vec<&'a String> {
        match self {
            Self::Toml(table) => table.keys().collect(),
            Self::Json(map) => map.keys().collect(),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Value<'a> {
    Toml(&'a toml::Value),
    Json(&'a Json),
}

impl<'a> Value<'a> {
    pub(super) fn table(self) -> Option<Table<'a>> {
        match self {
            Self::Toml(toml::Value::Table(table)) => Some(Table::Toml(table)),
            Self::Json(Json::Object(map)) => Some(Table::Json(map)),
            _ => None,
        }
    }

    pub(super) fn equal(self, other: Self) -> bool {
        match (self, other) {
            // NaN is unequal to itself, so equal TOML spellings also count.
            (Self::Toml(a), Self::Toml(b)) => a == b || a.to_string() == b.to_string(),
            (Self::Json(a), Self::Json(b)) => a == b,
            _ => false,
        }
    }

    pub(super) fn annotation(self, key: &str) -> Result<toml::Value, String> {
        match self {
            Self::Toml(value) => Ok(value.clone()),
            Self::Json(value) => field_from_json(key, value),
        }
    }
}

impl std::fmt::Display for Value<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Toml(value) => value.fmt(f),
            Self::Json(value) => value.fmt(f),
        }
    }
}

/// One annotation key's JSON value as the TOML value it was serialized
/// from, a datetime wrapper decoded only where a date belongs: `date`
/// itself and a changelog entry's `date`.
fn field_from_json(key: &str, value: &serde_json::Value) -> Result<toml::Value, String> {
    match (key, value) {
        ("date", _) => date_from_json(value),
        ("changelog", serde_json::Value::Array(items)) => Ok(toml::Value::Array(
            items
                .iter()
                .enumerate()
                .map(|(idx, item)| match item {
                    serde_json::Value::Object(entry) => {
                        let mut table = toml::Table::new();
                        for (k, v) in entry {
                            let v = if k == "date" {
                                date_from_json(v)
                            } else {
                                from_json(v)
                            };
                            let v = v.map_err(|why| format!("entry {idx}: {k} {why}"))?;
                            table.insert(k.clone(), v);
                        }
                        Ok(toml::Value::Table(table))
                    }
                    other => from_json(other).map_err(|why| format!("entry {idx} {why}")),
                })
                .collect::<Result<_, String>>()?,
        )),
        _ => from_json(value),
    }
}

fn date_from_json(value: &serde_json::Value) -> Result<toml::Value, String> {
    if let serde_json::Value::Object(map) = value
        && map.len() == 1
        && let Some(serde_json::Value::String(text)) = map.get(DATETIME_KEY)
        && let Ok(dt) = text.parse::<toml::value::Datetime>()
    {
        return Ok(toml::Value::Datetime(dt));
    }
    from_json(value)
}

/// A JSON value as TOML, every object a table. A null has no TOML form.
fn from_json(value: &serde_json::Value) -> Result<toml::Value, String> {
    Ok(match value {
        serde_json::Value::Null => return Err("holds a null, which TOML has no form for".into()),
        serde_json::Value::Bool(b) => toml::Value::Boolean(*b),
        serde_json::Value::Number(n) => match n.as_i64() {
            Some(i) => toml::Value::Integer(i),
            None => toml::Value::Float(n.as_f64().unwrap_or(f64::NAN)),
        },
        serde_json::Value::String(s) => toml::Value::String(s.clone()),
        serde_json::Value::Array(items) => {
            toml::Value::Array(items.iter().map(from_json).collect::<Result<_, _>>()?)
        }
        serde_json::Value::Object(map) => {
            let mut table = toml::Table::new();
            for (key, value) in map {
                table.insert(key.clone(), from_json(value)?);
            }
            toml::Value::Table(table)
        }
    })
}
