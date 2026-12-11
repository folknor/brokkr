//! What shapes the processes brokkr launches: `[cargo_env]`, `capture_env`,
//! `strip_rustflags` and `disable_toolchain`. `cargo_env` and `capture_env`
//! share one matcher, so a variable capture would record stale is refused.

use crate::error::DevError;

/// Parse the optional `[cargo_env]` table: variable name -> a shell command
/// string, or an inline table `{ command = "...", if_exists = "path" }`.
///
/// Refused: a name that is not an environment variable name; one in a
/// namespace brokkr, cargo, rustc, rustup or the loader owns (the run's own
/// plumbing would be displaced); a blank command; and a name a `capture_env`
/// pattern matches - capture reads brokkr's inherited environment, which never
/// carries the per-invocation value, so it would record a stale one. In the
/// table form: a missing or blank `command`, a blank or absolute `if_exists`
/// (it names a path in the tree cargo runs in, so it must be relative to that
/// tree), and any other key.
pub(super) fn parse_cargo_env(
    table: &toml::map::Map<String, toml::Value>,
    capture_env: &[String],
) -> Result<std::collections::BTreeMap<String, crate::cargo_env::Entry>, DevError> {
    let mut out = std::collections::BTreeMap::new();
    let Some(value) = table.get("cargo_env") else {
        return Ok(out);
    };
    let entries = value.as_table().ok_or_else(|| {
        DevError::Config("[cargo_env] must be a table of NAME = \"command\"".into())
    })?;
    for (name, value) in entries {
        let valid = name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid {
            return Err(DevError::Config(format!(
                "[cargo_env] {name:?} is not an environment variable name"
            )));
        }
        // Install root selection relies on CARGO_INSTALL_ROOT remaining reserved.
        let owned = [brokkr_child_env::BROKKR_PREFIX, "CARGO", "RUST", "LD_"]
            .iter()
            .any(|p| name.starts_with(p))
            || matches!(name.as_str(), "PATH" | "HOME");
        if owned {
            return Err(DevError::Config(format!(
                "[cargo_env] {name}: the name belongs to brokkr, cargo, rustc or the loader - pick a project-owned name"
            )));
        }
        let entry = parse_cargo_env_entry(name, value)?;
        if let Some(pattern) = capture_env
            .iter()
            .find(|p| matches_capture(name, std::slice::from_ref(*p)))
        {
            return Err(DevError::Config(format!(
                "[cargo_env] {name} is matched by capture_env {pattern:?}: capture reads brokkr's own environment, \
                 which never carries the value brokkr computes per cargo invocation"
            )));
        }
        out.insert(name.clone(), entry);
    }
    Ok(out)
}

/// One `[cargo_env]` value: a command string, or the inline table form.
fn parse_cargo_env_entry(
    name: &str,
    value: &toml::Value,
) -> Result<crate::cargo_env::Entry, DevError> {
    let blank_command = || {
        DevError::Config(format!(
            "[cargo_env] {name}: the command must be a non-blank string"
        ))
    };
    match value {
        toml::Value::String(command) if !command.trim().is_empty() => Ok(crate::cargo_env::Entry {
            command: command.clone(),
            if_exists: None,
        }),
        toml::Value::String(_) => Err(blank_command()),
        toml::Value::Table(t) => {
            if let Some(key) = t
                .keys()
                .find(|k| !matches!(k.as_str(), "command" | "if_exists"))
            {
                return Err(DevError::Config(format!(
                    "[cargo_env] {name}: unknown key `{key}` (an entry takes `command` and `if_exists`)"
                )));
            }
            let command = t
                .get("command")
                .and_then(toml::Value::as_str)
                .filter(|c| !c.trim().is_empty())
                .ok_or_else(blank_command)?;
            let if_exists = match t.get("if_exists") {
                None => None,
                Some(v) => {
                    let path = v.as_str().filter(|p| !p.trim().is_empty()).ok_or_else(|| {
                        DevError::Config(format!(
                            "[cargo_env] {name}: `if_exists` must be a non-blank path string"
                        ))
                    })?;
                    let path = std::path::PathBuf::from(path);
                    if path.is_absolute() {
                        return Err(DevError::Config(format!(
                            "[cargo_env] {name}: `if_exists` must be relative - it names a path in the tree \
                             cargo runs in, which a --commit build moves to a worktree"
                        )));
                    }
                    Some(path)
                }
            };
            Ok(crate::cargo_env::Entry {
                command: command.to_owned(),
                if_exists,
            })
        }
        _ => Err(DevError::Config(format!(
            "[cargo_env] {name}: the value must be a command string or a table {{ command = \"...\", if_exists = \"path\" }}"
        ))),
    }
}

/// Parse the optional top-level `disable_toolchain = true`. Absent is `false`.
pub(super) fn parse_disable_toolchain(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<bool, DevError> {
    match table.get("disable_toolchain") {
        None => Ok(false),
        Some(value) => value
            .as_bool()
            .ok_or_else(|| DevError::Config("disable_toolchain must be a boolean".into())),
    }
}

/// Parse the optional top-level `strip_rustflags = [...]`: flags removed from
/// the tree's own cargo config for the locked window. Each entry is validated
/// here, and two entries naming the same units (`-Cx` and `-C x`) are refused
/// as duplicates. A `[strip_rustflags]` *table* is not this key but a
/// hostname section, as it always was ([`VALUE_KEYS`](super::keys::VALUE_KEYS)).
pub(super) fn parse_strip_rustflags(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Vec<crate::cargo_config_strip::StripSpec>, DevError> {
    let Some(value) = table
        .get("strip_rustflags")
        .filter(|value| !value.is_table())
    else {
        return Ok(Vec::new());
    };
    let entries = value
        .as_array()
        .ok_or_else(|| DevError::Config("strip_rustflags must be an array".into()))?;
    let mut specs: Vec<crate::cargo_config_strip::StripSpec> = Vec::with_capacity(entries.len());
    for entry in entries {
        let spec = crate::cargo_config_strip::StripSpec::parse(entry)?;
        if let Some(earlier) = specs.iter().find(|earlier| earlier.same_as(&spec)) {
            return Err(DevError::Config(format!(
                "strip_rustflags lists {:?} and {:?}, which name the same flag",
                earlier.raw(),
                spec.raw()
            )));
        }
        specs.push(spec);
    }
    Ok(specs)
}

/// Parse the optional top-level `capture_env = ["PBFHOGG*", "MALLOC_CONF"]`
/// list. Each entry is either an exact env var name or a `PREFIX*` glob;
/// `*` is only supported as the final character.
///
/// Validated eagerly to catch three footguns before they silently do
/// the wrong thing: bare `"*"` (would match *every* env var, including
/// PATH, SSH_AUTH_SOCK, and any API tokens - those would then land in
/// the results DB); empty strings; and patterns with `*` anywhere
/// other than the tail (like `"FOO*BAR"`, which today is treated as an
/// exact name and silently matches nothing).
pub(super) fn parse_capture_env(
    table: &toml::map::Map<String, toml::Value>,
) -> Result<Vec<String>, DevError> {
    let Some(value) = table.get("capture_env") else {
        return Ok(Vec::new());
    };
    let arr = value
        .as_array()
        .ok_or_else(|| DevError::Config("capture_env must be an array of strings".into()))?;
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        let raw = entry.as_str().ok_or_else(|| {
            DevError::Config(format!("capture_env entries must be strings (got {entry})"))
        })?;
        let s = raw.trim();
        if s.is_empty() {
            return Err(DevError::Config(
                "capture_env contains an empty string".into(),
            ));
        }
        if s == "*" {
            return Err(DevError::Config(
                "capture_env pattern '*' would capture every env var \
                 (PATH, credentials, ...) into every stored run - refusing. \
                 List the specific prefixes you want."
                    .into(),
            ));
        }
        // `*` is only legal as the last character. `FOO*BAR` and `*FOO`
        // are rejected rather than silently treated as exact names that
        // never match.
        let star_count = s.matches('*').count();
        if star_count > 0 && !s.ends_with('*') {
            return Err(DevError::Config(format!(
                "capture_env pattern {s:?}: '*' is only supported as the \
                 trailing character (got '*' elsewhere)"
            )));
        }
        if star_count > 1 {
            return Err(DevError::Config(format!(
                "capture_env pattern {s:?}: only a single trailing '*' \
                 is supported"
            )));
        }
        out.push(s.to_owned());
    }
    Ok(out)
}

/// The variables `capture_env` selects from brokkr's own environment, by
/// name, unredacted: a script-bench run's captured environment, which the
/// caller redacts before storing it.
pub fn captured_env_map(config: &super::DevConfig) -> std::collections::BTreeMap<String, String> {
    let vars = crate::startup::environment()
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()));
    capture_env_entries(vars, &config.capture_env)
}

fn capture_env_entries(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
    patterns: &[String],
) -> std::collections::BTreeMap<String, String> {
    vars.into_iter()
        .filter_map(|(name, value)| {
            let name = name.into_string().ok()?;
            if matches_capture(&name, patterns) {
                // Captures store text. Skip binary values without substituting bytes.
                Some((name, value.into_string().ok()?))
            } else {
                None
            }
        })
        .collect()
}

fn matches_capture(name: &str, patterns: &[String]) -> bool {
    patterns.iter().any(|p| {
        if let Some(prefix) = p.strip_suffix('*') {
            name.starts_with(prefix)
        } else {
            name == p
        }
    })
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::unwrap_in_result,
        clippy::expect_used,
        clippy::panic,
        clippy::too_many_lines,
        clippy::needless_pass_by_value,
        clippy::useless_vec
    )]
    use super::*;

    #[test]
    fn captures_only_selected_utf8_environment_entries() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;

        let invalid = OsString::from_vec(b"SELECT_\xff".to_vec());
        let vars = [
            ("SELECT_EMPTY".into(), "".into()),
            ("SELECT_TEXT".into(), "kept".into()),
            ("SELECT_BINARY".into(), invalid.clone()),
            ("UNRELATED".into(), invalid.clone()),
            (invalid, "also skipped".into()),
        ];
        assert_eq!(
            capture_env_entries(vars, &["SELECT_*".into()]),
            std::collections::BTreeMap::from([
                ("SELECT_EMPTY".to_owned(), String::new()),
                ("SELECT_TEXT".to_owned(), "kept".to_owned()),
            ]),
        );
    }

    fn cargo_env_of(
        src: &str,
    ) -> Result<std::collections::BTreeMap<String, crate::cargo_env::Entry>, DevError> {
        let table: toml::map::Map<String, toml::Value> = toml::from_str(src).unwrap();
        parse_cargo_env(&table, &[])
    }

    #[test]
    fn cargo_env_takes_a_string_or_a_guarded_table() {
        let env = cargo_env_of(
            "[cargo_env]\nA = \"python3 s.py\"\nB = { command = \"python3 t.py\", if_exists = \"scripts/t.py\" }\n\
             C = { command = \"c\" }\n",
        )
        .unwrap();
        assert_eq!(
            env["A"],
            crate::cargo_env::Entry {
                command: "python3 s.py".into(),
                if_exists: None
            }
        );
        assert_eq!(
            env["B"],
            crate::cargo_env::Entry {
                command: "python3 t.py".into(),
                if_exists: Some(std::path::PathBuf::from("scripts/t.py")),
            }
        );
        assert_eq!(env["C"].if_exists, None);
        for bad in [
            "[cargo_env]\nA = \"  \"\n",
            "[cargo_env]\nA = 3\n",
            "[cargo_env]\nA = { if_exists = \"x\" }\n",
            "[cargo_env]\nA = { command = \" \" }\n",
            "[cargo_env]\nA = { command = \"c\", if_exists = \"\" }\n",
            "[cargo_env]\nA = { command = \"c\", if_exists = \"/abs/x\" }\n",
            "[cargo_env]\nA = { command = \"c\", if_exists = 1 }\n",
            "[cargo_env]\nA = { command = \"c\", when = \"x\" }\n",
        ] {
            assert!(cargo_env_of(bad).is_err(), "{bad} should be refused");
        }
    }

    #[test]
    fn capture_env_matcher() {
        let patterns = vec!["PBFHOGG*".to_owned(), "MALLOC_CONF".to_owned()];
        assert!(matches_capture("PBFHOGG_USE_NEW_PATH", &patterns));
        assert!(matches_capture("PBFHOGG", &patterns));
        assert!(matches_capture("MALLOC_CONF", &patterns));
        assert!(!matches_capture("MALLOC_ARENA_MAX", &patterns));
        assert!(!matches_capture("PATH", &patterns));
        assert!(!matches_capture("XPBFHOGG", &patterns));
    }

    #[test]
    fn capture_env_parse_array() {
        let text = r#"
project = "pbfhogg"
capture_env = ["PBFHOGG*", "MALLOC_CONF"]
"#;
        let root: toml::Value = toml::from_str(text).unwrap();
        let table = root.as_table().unwrap();
        let got = parse_capture_env(table).unwrap();
        assert_eq!(got, vec!["PBFHOGG*", "MALLOC_CONF"]);
    }

    #[test]
    fn capture_env_absent_ok() {
        let text = r#"project = "pbfhogg""#;
        let root: toml::Value = toml::from_str(text).unwrap();
        let table = root.as_table().unwrap();
        assert!(parse_capture_env(table).unwrap().is_empty());
    }

    #[test]
    fn capture_env_rejects_non_array() {
        let text = r#"
project = "pbfhogg"
capture_env = "oops"
"#;
        let root: toml::Value = toml::from_str(text).unwrap();
        let table = root.as_table().unwrap();
        assert!(parse_capture_env(table).is_err());
    }

    #[test]
    fn capture_env_rejects_bare_star() {
        // `"*"` would capture every env var into every stored run, including
        // PATH, SSH_AUTH_SOCK, and any API tokens. Validation is the
        // safety net.
        let text = r#"
project = "pbfhogg"
capture_env = ["*"]
"#;
        let root: toml::Value = toml::from_str(text).unwrap();
        let table = root.as_table().unwrap();
        let err = parse_capture_env(table).unwrap_err();
        assert!(matches!(err, DevError::Config(_)));
    }

    #[test]
    fn capture_env_rejects_middle_star() {
        // `"FOO*BAR"` would today be treated as an exact name (matches
        // nothing) - reject it loudly rather than silently no-op.
        let text = r#"
project = "pbfhogg"
capture_env = ["FOO*BAR"]
"#;
        let root: toml::Value = toml::from_str(text).unwrap();
        let table = root.as_table().unwrap();
        assert!(parse_capture_env(table).is_err());
    }

    #[test]
    fn capture_env_rejects_leading_star() {
        let text = r#"
project = "pbfhogg"
capture_env = ["*FOO"]
"#;
        let root: toml::Value = toml::from_str(text).unwrap();
        let table = root.as_table().unwrap();
        assert!(parse_capture_env(table).is_err());
    }

    #[test]
    fn capture_env_rejects_empty_string() {
        let text = r#"
project = "pbfhogg"
capture_env = [""]
"#;
        let root: toml::Value = toml::from_str(text).unwrap();
        let table = root.as_table().unwrap();
        assert!(parse_capture_env(table).is_err());
    }

    #[test]
    fn capture_env_rejects_multiple_stars() {
        let text = r#"
project = "pbfhogg"
capture_env = ["FOO**"]
"#;
        let root: toml::Value = toml::from_str(text).unwrap();
        let table = root.as_table().unwrap();
        assert!(parse_capture_env(table).is_err());
    }

    #[test]
    fn capture_env_trims_whitespace() {
        // Leading/trailing whitespace used to be accepted literally,
        // so " PBFHOGG*" silently never matched. Trim eagerly.
        let text = r#"
project = "pbfhogg"
capture_env = ["  PBFHOGG*  ", "MALLOC_CONF"]
"#;
        let root: toml::Value = toml::from_str(text).unwrap();
        let table = root.as_table().unwrap();
        let got = parse_capture_env(table).unwrap();
        assert_eq!(got, vec!["PBFHOGG*", "MALLOC_CONF"]);
    }
}
