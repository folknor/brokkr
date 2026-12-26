//! `ProjectConfig`: the one project-owned section a config may hold.
//!
//! Load rejects a known project section when `project` names another
//! project, and the litehtml-rs and sluggrs parsers require their section.
//! `[dellingr]`, `[mogwai]`, `[piners]` and `[ratatoskr]` are retired with their
//! commands: a matching project gets a warning, and the table loads
//! unvalidated and stays in the composed config a script sees. `[pbfhogg]` is
//! an ordinary host-name section, not a project section. `Detection` holds
//! the parsed variant, so handlers match on it instead of re-checking
//! presence.

use crate::output::ConsoleSession;
pub mod litehtml;
pub mod sluggrs;

use crate::error::DevError;
use crate::project::Project;

#[derive(Debug, Clone)]
pub enum ProjectConfig {
    Litehtml(litehtml::LitehtmlConfig),
    Sluggrs(sluggrs::SluggrsConfig),
    Generic,
}

impl ProjectConfig {
    /// Parse only the section owned by this project and reject any known
    /// project section attached to a different project identity.
    pub(crate) fn parse(
        console: &ConsoleSession,
        project: &Project,
        table: &toml::Table,
    ) -> Result<Self, DevError> {
        for section in PROJECT_SECTIONS {
            if table.contains_key(section.key) && project != &section.owner {
                return Err(DevError::Config(format!(
                    "[{}] belongs to project \"{}\" (current project: \"{}\")",
                    section.key,
                    section.owner.name(),
                    project.name(),
                )));
            }
        }
        let Some(section) = PROJECT_SECTIONS
            .iter()
            .find(|section| project == &section.owner)
        else {
            return Ok(Self::Generic);
        };
        let value = table.get(section.key);
        match section.handler {
            SectionHandler::Active(parse) => parse(console, value),
            SectionHandler::Retired(warning) => {
                // Raw values, even non-tables, stay visible through config()
                // and from paths. The warning is the only action on this key.
                if value.is_some() {
                    console.startup_warn(warning);
                }
                Ok(Self::Generic)
            }
        }
    }
}

pub(crate) struct ProjectSection {
    pub(crate) key: &'static str,
    owner: Project,
    handler: SectionHandler,
}

#[derive(Clone, Copy)]
enum SectionHandler {
    Active(fn(&ConsoleSession, Option<&toml::Value>) -> Result<ProjectConfig, DevError>),
    Retired(&'static str),
}

/// Project section names belong here alongside the acceptance rule. Host
/// detection and the config reference can use the same names.
pub(crate) const PROJECT_SECTIONS: &[ProjectSection] = &[
    ProjectSection {
        key: "litehtml",
        owner: Project::Litehtml,
        handler: SectionHandler::Active(|console, value| {
            litehtml::parse(console, value).map(ProjectConfig::Litehtml)
        }),
    },
    ProjectSection {
        key: "sluggrs",
        owner: Project::Sluggrs,
        handler: SectionHandler::Active(|console, value| {
            sluggrs::parse(console, value).map(ProjectConfig::Sluggrs)
        }),
    },
    ProjectSection {
        key: "ratatoskr",
        owner: Project::Ratatoskr,
        handler: SectionHandler::Retired(
            "[ratatoskr] is retired with brokkr service, sync and mock-serve: brokkr no longer \
             validates or requires it, scripts still see it; it can be removed",
        ),
    },
    ProjectSection {
        key: "piners",
        owner: Project::Piners,
        handler: SectionHandler::Retired(
            "[piners] is retired with brokkr corpus and corpus-results: brokkr no longer \
             validates it, scripts still see it; piners runs its corpus through its own tool",
        ),
    },
    ProjectSection {
        key: "dellingr",
        owner: Project::Dellingr,
        handler: SectionHandler::Retired(
            "[dellingr] is retired with the brokkr dellingr driver: brokkr no longer validates \
             it, scripts still see it; dellingr benchmarks through [bench.*] (brokkr man bench)",
        ),
    },
    ProjectSection {
        key: "mogwai",
        owner: Project::Mogwai,
        handler: SectionHandler::Retired(
            "[mogwai] is retired with the brokkr mogwai command: brokkr no longer validates \
             it, scripts still see it; mogwai benchmarks through [bench.*] (brokkr man bench)",
        ),
    },
];
