//! Stored bench configuration snapshots. The writer emits marked TOML.
//! Historical TOML and the historical JSON fallback have a shared reader.
//! [`Value`] is that reader's view of either format: how a value compares and
//! how it is shown. A run's record is JSON and is read through it too.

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

    /// The keys, sorted, whatever order the text or the map had them in.
    pub(super) fn keys(self) -> Vec<&'a String> {
        let mut keys: Vec<&String> = match self {
            Self::Toml(table) => table.keys().collect(),
            Self::Json(map) => map.keys().collect(),
        };
        keys.sort();
        keys
    }
}

#[derive(Clone, Copy)]
pub(super) enum List<'a> {
    Toml(&'a [toml::Value]),
    Json(&'a [Json]),
}

impl<'a> List<'a> {
    pub(super) fn len(self) -> usize {
        match self {
            Self::Toml(items) => items.len(),
            Self::Json(items) => items.len(),
        }
    }

    pub(super) fn at(self, index: usize) -> Value<'a> {
        match self {
            Self::Toml(items) => Value::Toml(&items[index]),
            Self::Json(items) => Value::Json(&items[index]),
        }
    }

    pub(super) fn slice(self, range: std::ops::Range<usize>) -> Self {
        match self {
            Self::Toml(items) => Self::Toml(&items[range]),
            Self::Json(items) => Self::Json(&items[range]),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Value<'a> {
    Toml(&'a toml::Value),
    Json(&'a Json),
}

/// A key as a path segment and in a shown TOML table: bare when TOML would
/// write it bare, quoted otherwise.
pub(super) fn segment(key: &str) -> String {
    let bare = !key.is_empty()
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if bare {
        key.to_owned()
    } else {
        format!("{key:?}")
    }
}

impl<'a> Value<'a> {
    pub(super) fn table(self) -> Option<Table<'a>> {
        match self {
            Self::Toml(toml::Value::Table(table)) => Some(Table::Toml(table)),
            Self::Json(Json::Object(map)) => Some(Table::Json(map)),
            _ => None,
        }
    }

    pub(super) fn list(self) -> Option<List<'a>> {
        match self {
            Self::Toml(toml::Value::Array(items)) => Some(List::Toml(items)),
            Self::Json(Json::Array(items)) => Some(List::Json(items)),
            _ => None,
        }
    }

    fn string(self) -> Option<&'a str> {
        match self {
            Self::Toml(toml::Value::String(text)) | Self::Json(Json::String(text)) => Some(text),
            _ => None,
        }
    }

    fn integer(self) -> Option<i64> {
        match self {
            Self::Toml(value) => value.as_integer(),
            Self::Json(value) => value.as_i64(),
        }
    }

    /// Tables are equal by key and lists by item, and two scalars are equal
    /// exactly when they are spelled alike. So a NaN is equal to a NaN, 0.0
    /// is not equal to -0.0, and neither changes how its neighbours compare.
    /// Two values of one format are then unequal exactly when their shown
    /// text differs, so a difference in the text is one in the value.
    pub(super) fn equal(self, other: Self) -> bool {
        if let (Some(a), Some(b)) = (self.table(), other.table()) {
            let keys = a.keys();
            return keys == b.keys()
                && keys.iter().all(|key| match (a.get(key), b.get(key)) {
                    (Some(x), Some(y)) => x.equal(y),
                    _ => false,
                });
        }
        if let (Some(a), Some(b)) = (self.list(), other.list()) {
            return a.len() == b.len() && (0..a.len()).all(|i| a.at(i).equal(b.at(i)));
        }
        if let (Some(a), Some(b)) = (self.integer(), other.integer()) {
            return a == b;
        }
        match (self.string(), other.string()) {
            (Some(a), Some(b)) => a == b,
            (None, None) => self.to_string() == other.to_string(),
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

/// One line in the shape of the value's format, keys sorted. Strings are
/// escaped as Rust does it, which also spells out a newline, a zero-width
/// character or a change of direction. For reading, not for parsing back.
impl std::fmt::Display for Value<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(table) = self.table() {
            return table.fmt(f);
        }
        if let Some(list) = self.list() {
            return list.fmt(f);
        }
        if let Some(text) = self.string() {
            return write!(f, "{text:?}");
        }
        match self {
            Self::Toml(value) => value.fmt(f),
            Self::Json(value) => value.fmt(f),
        }
    }
}

impl std::fmt::Display for Table<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let toml = matches!(self, Self::Toml(_));
        let keys = self.keys();
        if keys.is_empty() {
            return f.write_str("{}");
        }
        f.write_str(if toml { "{ " } else { "{" })?;
        for (i, key) in keys.into_iter().enumerate() {
            if i > 0 {
                f.write_str(if toml { ", " } else { "," })?;
            }
            if toml {
                write!(f, "{} = ", segment(key))?;
            } else {
                write!(f, "{key:?}:")?;
            }
            if let Some(value) = self.get(key) {
                value.fmt(f)?;
            }
        }
        f.write_str(if toml { " }" } else { "}" })
    }
}

impl std::fmt::Display for List<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let toml = matches!(self, Self::Toml(_));
        f.write_str("[")?;
        for i in 0..self.len() {
            if i > 0 {
                f.write_str(if toml { ", " } else { "," })?;
            }
            self.at(i).fmt(f)?;
        }
        f.write_str("]")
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
