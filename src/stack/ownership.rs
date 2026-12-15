//! Who may start a serve identity: one admission rule for plain serves and
//! stack members alike.
//!
//! A serve identity is a state root and a name. A stack instance reserves
//! its serve members' identities from the moment it begins until it
//! retires, whether or not a generation is outstanding for them. A start,
//! plain or by a stack, is admitted only if:
//!
//! 1. no slot other than the requester's own reserves the identity, and no
//!    stack record that could reserve it (one unreadable or misplaced at
//!    this root) is in the way;
//! 2. every outstanding generation of the identity is the requester's own:
//!    a plain serve for a plain start, a member of the same stack slot for a
//!    stack start (any instance of it, since a fresh startup replaces its
//!    older instance's generations);
//! 3. no outstanding generation has an intent that cannot be read, since
//!    its identity, and so what it could conflict with, is unknown. Such an
//!    entry blocks every start until the operator clears it, as it already
//!    blocks every measurement.
//!
//! [`admit`] is called by `serve::prepare`, the funnel every start passes
//! through under the dispatch hold, with the final name; that call is the
//! decisive one. Plain serve and the stack operations also call it before
//! building, so a refusal never waits on Cargo. The hold makes the answer
//! stable until publication: every start that adds a claim (a plain serve,
//! a stack up or restart) holds it, and the operations that run without it
//! (down, member stop, settling) only ever release claims. Both stores are
//! synced after reading, so an absence acted on survives a crash.
//!
//! What a plain start may replace is exactly what admission returns.
//! A stack start ignores it and stops its own recorded generations.

use std::path::Path;

use brokkr_lock::RunToken;

use super::once::state_error;
use super::state::{Claim, Store};
use crate::error::DevError;
use crate::serve::{self, Holder};

/// A live generation of the identity the admitted start may replace.
#[derive(Debug)]
pub(crate) struct Replaced {
    pub(crate) token: RunToken,
    pub(crate) describe: String,
}

/// Admit a start of serve identity (`root`, `name`) by stack `stack` of
/// that root, or by a plain serve when `stack` is `None`, returning the
/// generations it may replace. Call under the dispatch hold.
pub(crate) fn admit(
    root: &Path,
    name: &str,
    stack: Option<&str>,
) -> Result<Vec<Replaced>, DevError> {
    let claims = match Store::existing().map_err(state_error)? {
        Some(store) => store.claims_at(root).map_err(state_error)?,
        None => Vec::new(),
    };
    decide(name, stack, claims, serve::holders(root, name)?)
}

fn decide(
    name: &str,
    stack: Option<&str>,
    claims: Vec<Claim>,
    holders: Vec<Holder>,
) -> Result<Vec<Replaced>, DevError> {
    let what = match stack {
        Some(stack) => format!("member {name} of stack {stack}"),
        None => format!("serve {name}"),
    };
    for claim in claims {
        match claim {
            Claim::Reserves {
                stack: owner,
                members,
            } if members.contains(name) && Some(owner.as_str()) != stack => {
                return Err(DevError::Refused(format!(
                    "{what}: stack {owner} of this project reserves {name} until it is taken down"
                )));
            }
            Claim::Reserves { .. } => {}
            Claim::Unreadable(error) => {
                return Err(DevError::Refused(format!(
                    "{what}: cannot tell whether a stack of this project reserves {name}: {error}"
                )));
            }
        }
    }
    let mut replaced = Vec::new();
    for holder in holders {
        match holder {
            Holder::Unreadable { describe } => {
                return Err(DevError::Refused(format!(
                    "{what}: {describe}; its intent cannot be read, so the identity it holds is \
                     unknown and no serve starts until it is cleared"
                )));
            }
            Holder::Holds {
                token,
                stack: owner,
                describe,
            } => match (owner.as_deref(), stack) {
                (None, None) => replaced.push(Replaced { token, describe }),
                (Some(owner), Some(stack)) if owner == stack => {
                    replaced.push(Replaced { token, describe });
                }
                (Some(owner), _) => {
                    return Err(DevError::Refused(format!(
                        "{what}: {describe} is a member of stack {owner}, which manages it"
                    )));
                }
                (None, Some(_)) => {
                    return Err(DevError::Refused(format!(
                        "{what}: {describe} is a plain serve of the same name; stop it first"
                    )));
                }
            },
        }
    }
    Ok(replaced)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::collections::BTreeSet;

    fn reserves(stack: &str, members: &[&str]) -> Claim {
        Claim::Reserves {
            stack: stack.into(),
            members: members
                .iter()
                .map(|m| (*m).to_owned())
                .collect::<BTreeSet<_>>(),
        }
    }

    fn holds(stack: Option<&str>) -> Holder {
        Holder::Holds {
            token: RunToken::mint().unwrap(),
            stack: stack.map(str::to_owned),
            describe: "p/api [id:x] serving".into(),
        }
    }

    #[test]
    fn a_reservation_admits_only_its_own_stack() {
        let claims = || vec![reserves("dev", &["api", "mock"]), reserves("ci", &["db"])];
        assert!(decide("api", None, claims(), vec![]).is_err());
        assert!(decide("api", Some("ci"), claims(), vec![]).is_err());
        assert!(decide("api", Some("dev"), claims(), vec![]).is_ok());
        assert!(decide("web", None, claims(), vec![]).is_ok());
    }

    #[test]
    fn an_unreadable_record_or_intent_refuses_every_start() {
        let unreadable = || {
            vec![Claim::Unreadable(super::super::state::StateError::Refused(
                "x".into(),
            ))]
        };
        assert!(decide("api", None, unreadable(), vec![]).is_err());
        assert!(decide("api", Some("dev"), unreadable(), vec![]).is_err());
        let corrupt = || {
            vec![Holder::Unreadable {
                describe: "unreadable serve".into(),
            }]
        };
        assert!(decide("api", None, vec![], corrupt()).is_err());
        assert!(decide("api", Some("dev"), vec![], corrupt()).is_err());
    }

    #[test]
    fn a_start_replaces_only_generations_it_owns() {
        assert_eq!(
            decide("api", None, vec![], vec![holds(None)])
                .unwrap()
                .len(),
            1
        );
        assert!(decide("api", None, vec![], vec![holds(Some("dev"))]).is_err());
        assert!(decide("api", Some("dev"), vec![], vec![holds(None)]).is_err());
        assert!(decide("api", Some("ci"), vec![], vec![holds(Some("dev"))]).is_err());
        assert_eq!(
            decide("api", Some("dev"), vec![], vec![holds(Some("dev"))])
                .unwrap()
                .len(),
            1
        );
    }
}
