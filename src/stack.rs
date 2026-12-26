//! A declared stack's resolved plan and its digest.
//!
//! `config::stacks` validates the declaration at load. An operation on a
//! stack resolves it here into a [`Plan`]: per member, the program selection
//! after `command.SUB` on the fixed args plus the member's, the effective
//! profile and the peer selection, with every default applied. The plan's
//! [`PlanDigest`] is how a running instance is compared with the config: it
//! covers exactly that resolved declaration, and nothing the machine
//! supplies at launch - executable bytes, the inherited environment, input
//! files.
//!
//! The digest has its own versioned encoding, independent of anything that
//! records a running instance, so a stored record never has to decode a plan
//! to tear its instance down.

pub(crate) mod cli;
pub(crate) mod once;
pub(crate) mod ops;
pub(crate) mod ownership;
pub(crate) mod state;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

use crate::build::RustProfile;
use crate::config::{DevConfig, MemberKind, SelectedKind};
use crate::error::DevError;

/// One stack, resolved against the config it was declared in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Plan {
    pub(crate) stack: String,
    pub(crate) members: BTreeMap<String, PlannedMember>,
    /// Startup order, each member after its prerequisites. Derived from the
    /// edges, so not itself digested.
    pub(crate) order: Vec<String>,
    pub(crate) digest: PlanDigest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlannedMember {
    pub(crate) program: String,
    pub(crate) launch: Launch,
    /// The program's fixed args, taken literally: a template is only ever
    /// the member's.
    pub(crate) fixed_args: Vec<String>,
    /// The member's args, after the fixed ones, `{peer:TARGET}` unexpanded.
    pub(crate) args: Vec<String>,
    /// The member's env additions, `{peer:TARGET}` unexpanded.
    pub(crate) env: BTreeMap<String, String>,
    /// The inherited variables this member claims (`env_private`).
    pub(crate) env_private: BTreeSet<String>,
    /// Every other member's claims: removed from this member's launch
    /// environment and its peers'.
    pub(crate) env_excluded: BTreeSet<String>,
    /// Direct prerequisites: `after` together with `restarts_with`.
    pub(crate) prerequisites: BTreeSet<String>,
    /// Once or serve, with readiness, grace and restart edges.
    pub(crate) kind: MemberKind,
}

/// What a member launches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Launch {
    Cargo {
        /// A named runnable, a bin or an example.
        bin: String,
        profile: RustProfile,
        build: crate::runnables::BuildArgs,
        /// In declaration order: a peer's slot is its position.
        peers: Vec<String>,
    },
    Command {
        argv: Vec<String>,
    },
}

impl Plan {
    /// Every claimed private variable in the stack: no member's supervisor
    /// carries one, the owner's included, since it starts its server from
    /// the saved environment.
    pub(crate) fn private_names(&self) -> BTreeSet<String> {
        self.members
            .values()
            .flat_map(|member| member.env_private.iter().cloned())
            .collect()
    }
}

/// The digest of a resolved plan, as 32 lowercase hex digits.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct PlanDigest(String);

impl PlanDigest {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }

    /// A digest as a stored record spells it: 32 lowercase hex digits.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        (text.len() == 32
            && text
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
        .then(|| Self(text.to_owned()))
    }
}

impl fmt::Display for PlanDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Resolve stack `name` from `config`. Pure: the `[bin]` profile conflict
/// warning belongs to `run` and `serve`, which emit it on their own path.
pub(crate) fn resolve(config: &DevConfig, name: &str) -> Result<Plan, DevError> {
    let Some(stack) = config.stacks.get(name) else {
        let known: Vec<&str> = config.stacks.keys().map(String::as_str).collect();
        return Err(DevError::Usage(if known.is_empty() {
            format!("no stack named '{name}': brokkr.toml declares no [stack.NAME]")
        } else {
            format!("no stack named '{name}'; declared: {}", known.join(", "))
        }));
    };
    let bin_default = config
        .bin
        .as_ref()
        .and_then(crate::config::BinConfig::profile_choice);
    let mut members = BTreeMap::new();
    for (member_name, member) in &stack.members {
        let program = config.programs.get(&member.program).ok_or_else(|| {
            DevError::Internal(format!(
                "stack {name} member {member_name}: program {} vanished after load",
                member.program
            ))
        })?;
        let selection = program.select(&member.args);
        let launch = match selection.kind {
            SelectedKind::Cargo {
                bin,
                profile,
                peers,
                features,
                rustflags,
            } => Launch::Cargo {
                build: crate::runnables::BuildArgs {
                    features: features.to_vec(),
                    rustflags: rustflags.to_vec(),
                    ..Default::default()
                },
                bin: bin.to_owned(),
                profile: profile
                    .cloned()
                    .or_else(|| bin_default.clone())
                    .unwrap_or_default(),
                peers: peers.unwrap_or(&[]).to_vec(),
            },
            SelectedKind::Command { argv } => Launch::Command {
                argv: argv.to_vec(),
            },
        };
        members.insert(
            member_name.clone(),
            PlannedMember {
                program: member.program.clone(),
                launch,
                fixed_args: program.args.clone(),
                args: member.args.clone(),
                env: member.env.clone(),
                env_private: member.env_private.clone(),
                env_excluded: stack.private_to_others(member_name),
                prerequisites: member
                    .prerequisites()
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                kind: member.kind.clone(),
            },
        );
    }
    let digest = digest(&members);
    Ok(Plan {
        stack: name.to_owned(),
        members,
        order: stack.order.clone(),
        digest,
    })
}

/// Length-prefixed, explicitly tagged and versioned, so neither a `Debug`
/// rendering nor a field reorder can move a digest silently. Members are in
/// name order; sets sorted; peers in their slot order.
///
/// A plan that uses neither `env_private` nor `kill_mode = "mixed"` keeps
/// the v2 bytes exactly, so every declaration made before them keeps its
/// digest; one that uses either is a v3 plan, which adds both per member.
fn digest(members: &BTreeMap<String, PlannedMember>) -> PlanDigest {
    let v3 = members.values().any(|member| {
        !member.env_private.is_empty()
            || matches!(&member.kind, MemberKind::Serve { kill_mode, .. } if !kill_mode.is_group())
    });
    let mut out = Encoder::default();
    out.string(if v3 {
        "brokkr.stack-plan.v3"
    } else {
        "brokkr.stack-plan.v2"
    });
    out.count(members.len());
    for (name, member) in members {
        out.string(name);
        out.string(&member.program);
        match &member.launch {
            Launch::Cargo {
                bin,
                profile,
                peers,
                build,
            } => {
                // Keep the original bytes for programs with no additions.
                if build.features.is_empty() && build.rustflags.is_empty() {
                    out.tag(0);
                } else {
                    out.tag(2);
                    out.strings(&build.features);
                    out.strings(&build.rustflags);
                }
                out.string(bin);
                out.string(profile.label());
                out.strings(peers);
            }
            Launch::Command { argv } => {
                out.tag(1);
                out.strings(argv);
            }
        }
        // Apart, since only the member's args are templates: moving a
        // string across the boundary can change what launches.
        out.strings(&member.fixed_args);
        out.strings(&member.args);
        out.count(member.env.len());
        for (key, value) in &member.env {
            out.string(key);
            out.string(value);
        }
        out.strings(&member.prerequisites);
        if v3 {
            // The exclusions follow from the claims, so only these are
            // encoded.
            out.strings(&member.env_private);
        }
        match &member.kind {
            MemberKind::Once => out.tag(0),
            MemberKind::Serve {
                ready,
                grace,
                kill_mode,
                restarts_with,
                optional,
            } => {
                // Optional is its own kind tag, not a new field, so every
                // declaration without one keeps the digest it had.
                out.tag(if *optional { 2 } else { 1 });
                out.duration(*grace);
                match ready {
                    None => out.tag(0),
                    Some(ready) => {
                        out.tag(1);
                        out.string(&ready.text);
                        out.duration(ready.timeout);
                    }
                }
                out.strings(restarts_with);
                if v3 {
                    out.tag(match kill_mode {
                        crate::serve::KillMode::Group => 0,
                        crate::serve::KillMode::Mixed => 1,
                    });
                }
            }
        }
    }
    PlanDigest(format!("{:032x}", xxhash_rust::xxh3::xxh3_128(&out.0)))
}

#[derive(Default)]
struct Encoder(Vec<u8>);

impl Encoder {
    fn tag(&mut self, value: u8) {
        self.0.push(value);
    }

    fn count(&mut self, value: usize) {
        self.0.extend_from_slice(&(value as u64).to_be_bytes());
    }

    fn string(&mut self, value: &str) {
        self.count(value.len());
        self.0.extend_from_slice(value.as_bytes());
    }

    fn strings<'a>(
        &mut self,
        values: impl IntoIterator<Item = &'a String, IntoIter: ExactSizeIterator>,
    ) {
        let values = values.into_iter();
        self.count(values.len());
        for value in values {
            self.string(value);
        }
    }

    // Accept collisions past 584 million years: no stack can observe those
    // deadlines, and changing the encoding would break existing digests.
    fn duration(&mut self, value: Duration) {
        self.0.extend_from_slice(
            &u64::try_from(value.as_millis())
                .unwrap_or(u64::MAX)
                .to_be_bytes(),
        );
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    const PROGRAMS: &str = "project = \"p\"\n\
        [program.app]\nbin = \"app\"\nwith = [\"svg\"]\n\
        [program.app.command.check]\nprofile = \"release\"\n\
        [program.tool]\ncommand = [\"tool\"]\n";

    fn plan(body: &str) -> Plan {
        let table: toml::Table = toml::from_str(&format!("{PROGRAMS}{body}")).unwrap();
        let config = crate::config::parse_table_for_tests(&table).unwrap();
        resolve(&config, "dev").unwrap()
    }

    const BASE: &str = "[stack.dev.layout]\nprogram = \"tool\"\nkind = \"once\"\n\
        [stack.dev.daemon]\nprogram = \"app\"\nkind = \"serve\"\nafter = [\"layout\"]\n\
        env = { SVG = \"{peer:svg}\" }\n";

    #[test]
    fn a_plan_resolves_selection_profile_and_peers() {
        let plan = plan(BASE);
        assert_eq!(plan.order, ["layout", "daemon"]);
        let daemon = &plan.members["daemon"];
        assert_eq!(
            daemon.launch,
            Launch::Cargo {
                bin: "app".into(),
                build: Default::default(),
                profile: RustProfile::default(),
                peers: vec!["svg".into()],
            }
        );
        assert_eq!(plan.digest.as_str().len(), 32);
    }

    #[test]
    fn program_flags_change_the_stack_digest_only_when_selected() {
        let base = plan(BASE);
        let changed = |key: &str| {
            let settings = format!("[program.app.command.instrument]\n{key} = ['audit']\n");
            assert_eq!(plan(&format!("{BASE}{settings}")).digest, base.digest);
            plan(&format!("{BASE}args = ['instrument']\n{settings}")).digest
        };
        let features = changed("features");
        let rustflags = changed("rustflags");
        assert_ne!(features, rustflags);
        let plain = plan(&format!("{BASE}args = ['instrument']\n"));
        assert_ne!(plain.digest, features);
        assert_ne!(plain.digest, rustflags);
    }

    #[test]
    fn the_digest_follows_the_resolved_declaration() {
        let base = plan(BASE).digest;
        // Defaults spelled out, a redundant edge and formatting resolve the
        // same.
        let same = [
            format!("{BASE}grace = 5\n"),
            format!("{BASE}optional = false\n"),
            format!("{BASE}kill_mode = \"group\"\n"),
            format!("{BASE}env_private = []\n"),
            BASE.replace("after = [\"layout\"]", "after = [ \"layout\" ]"),
        ];
        for body in &same {
            assert_eq!(plan(body).digest, base, "{body}");
        }
        let redundant = "[stack.dev.a]\nprogram = \"tool\"\nkind = \"serve\"\n\
            [stack.dev.b]\nprogram = \"tool\"\nkind = \"serve\"\nrestarts_with = [\"a\"]\n";
        assert_eq!(
            plan(redundant).digest,
            plan(&format!("{redundant}after = [\"a\"]\n")).digest
        );

        // A changed selection, profile, edge or setting does not.
        let differ = [
            format!("{BASE}grace = 6\n"),
            format!("{BASE}args = [\"check\"]\n"),
            format!("{BASE}ready = \"up\"\n"),
            BASE.replace("after = [\"layout\"]", ""),
            BASE.replace("kind = \"once\"", "kind = \"serve\""),
            format!("{BASE}optional = true\n"),
            format!("{BASE}kill_mode = \"mixed\"\n"),
            format!("{BASE}env_private = [\"TOKEN\"]\n"),
            format!("[bin]\nprofile = \"dev\"\n{BASE}"),
        ];
        for body in &differ {
            assert_ne!(plan(body).digest, base, "{body}");
        }
        // The claim's owner is part of the declaration.
        let claim = BASE.replace(
            "kind = \"once\"\n",
            "kind = \"once\"\nenv_private = [\"TOKEN\"]\n",
        );
        assert_ne!(
            plan(&claim).digest,
            plan(&format!("{BASE}env_private = [\"TOKEN\"]\n")).digest
        );
        // The [bin] default only matters where it is the effective profile.
        let pinned = format!("{BASE}args = [\"check\"]\n");
        assert_eq!(
            plan(&pinned).digest,
            plan(&format!("[bin]\nprofile = \"dev\"\n{pinned}")).digest
        );
    }

    /// A claim is excluded from every other member and kept by its owner,
    /// and the supervisors drop every claim.
    #[test]
    fn a_claim_is_excluded_from_every_other_member() {
        let body = format!(
            "{BASE}[stack.dev.runner]\nprogram = \"tool\"\nkind = \"serve\"\n\
             optional = true\nenv_private = [\"TOKEN\"]\n"
        );
        let plan = plan(&body);
        assert!(plan.members["runner"].env_excluded.is_empty());
        for other in ["layout", "daemon"] {
            assert_eq!(
                plan.members[other].env_excluded,
                BTreeSet::from(["TOKEN".to_owned()])
            );
        }
        assert_eq!(plan.private_names(), BTreeSet::from(["TOKEN".to_owned()]));
    }

    #[test]
    fn an_unknown_stack_names_the_declared_ones() {
        let table: toml::Table = toml::from_str(&format!("{PROGRAMS}{BASE}")).unwrap();
        let config = crate::config::parse_table_for_tests(&table).unwrap();
        let error = resolve(&config, "prod").unwrap_err().to_string();
        assert!(error.contains("declared: dev"), "{error}");
    }
}
