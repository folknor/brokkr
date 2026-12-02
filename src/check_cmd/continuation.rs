// The diagnostic continuation report: what a run left unresolved.
//
// A run stopped early - a watchdog kill, a per-test timeout, an interrupt, a
// fail-fast - leaves executions that never reached a verdict. The report names
// every killed, hung, interrupted or otherwise unresolved one (no cap),
// grouped lane -> resolution -> binary, with its outcome and why. The one
// exception is the plain fail-fast casualty (never started because an earlier
// failure stopped the run): the text counts those per binary, since listing
// them buries the failure; `--json` still names each. It is built from the
// plan and the journal alone, by the same reconciliation the audit uses.
//
// A DIAGNOSTIC and nothing else. It certifies nothing, it never reruns
// anything, and a failed run never turns green because of it. The words it
// uses mean exactly this and no more:
//
// timed_out means the execution exceeded its attributed budget, not that it
// is proven to be the cause of a hang. Interrupted means a start was observed
// without an acceptable terminal. Unobserved means no start and no terminal
// were recorded: it may have run if records were lost, and missing evidence is
// not proof of non-execution.

/// The statement every report makes about itself, in the `--json` trailer
/// and (in prose) in the text.
const CONTINUATION_STATEMENT: &str = "diagnostic only: the listed executions did not reach a verdict in this \
     run; the report certifies nothing and never changes the verdict of the run it describes";

/// Every unresolved execution, in reconciliation order. Borrow identities
/// until they are copied into the public continuation report.
fn candidates_of(recon: &Reconciliation) -> impl Iterator<Item = &Accounted> {
    recon
        .accounted
        .iter()
        .filter(|a| matches!(a.outcome, Outcome::Interrupted | Outcome::Unobserved))
}

/// Close the focused test's journal and pass its marker result to reconciliation.
pub(crate) fn close_run_journal(console: &ConsoleSession) -> bool {
    active_check_run().is_some_and(|run| run.close_journal(console))
}

/// Read the persisted journal and reconcile it against the plan. The
/// returned records are only the named terminations continuation can use.
pub(crate) fn reconcile_run(
    plan: &AccountingPlan,
    journal: Option<&Path>,
    journal_marker_unconfirmed: bool,
) -> (Vec<JournalRecord>, Reconciliation) {
    let (suspects, mut recon) = reconcile_journal(plan, journal);
    if journal.is_some() && journal_marker_unconfirmed {
        recon
            .journal_errors
            .push("the watchdog's stop marker was not confirmed before journal close".into());
    }
    (suspects, recon)
}

#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct CandidateOut {
    pub(crate) lane: String,
    pub(crate) resolution: Option<String>,
    pub(crate) package: String,
    pub(crate) binary: String,
    pub(crate) test: String,
    pub(crate) outcome: Outcome,
    pub(crate) detail: Option<Detail>,
    /// The execution's full identity.
    pub(crate) execution: ExecutionId,
}

#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct LaneInventoryOut {
    pub(crate) lane: LaneIdx,
    pub(crate) label: String,
    pub(crate) kind: LaneKind,
    /// `complete`, `partial` (some of its binaries answer no libtest
    /// listing), `unavailable`, `skipped`, or `doctests` (a doctest-only lane
    /// has no enumerable inventory, by nature).
    pub(crate) availability: LaneAvailability,
    pub(crate) reason: Option<String>,
    pub(crate) expected_executions: usize,
}

/// One lane/resolution/binary group with any observed execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReachedGroup {
    pub(crate) lane: LaneIdx,
    pub(crate) resolution: Resolution,
    pub(crate) unit: BinaryUnit,
}

/// A test name a lane whose streams cannot be attributed to binaries blamed
/// at a stop: a suspect, named by the shared stream, with no binary.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct SuspectOut {
    pub(crate) lane: String,
    pub(crate) test: String,
    pub(crate) cause: TerminationCause,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LaneAvailability {
    Complete,
    Partial,
    Unavailable,
    Skipped,
    Doctests,
}

impl std::fmt::Display for LaneAvailability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let value = match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::Unavailable => "unavailable",
            Self::Skipped => "skipped",
            Self::Doctests => "doctests",
        };
        f.write_str(value)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum InventoryAvailability {
    Complete,
    Partial,
    Unavailable,
}

impl std::fmt::Display for InventoryAvailability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let value = match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::Unavailable => "unavailable",
        };
        f.write_str(value)
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct InventoryOut {
    /// Enumerable binary tests only; doctests have no inventory.
    pub(crate) scope: &'static str,
    /// `complete` (every enumerable lane has an inventory and the plan is
    /// whole), `partial`, or `unavailable` (no lane has one).
    pub(crate) availability: InventoryAvailability,
    pub(crate) plan_complete: bool,
    pub(crate) journal_closed: bool,
    pub(crate) expected_executions: usize,
    pub(crate) unresolved: usize,
    pub(crate) anomalies: usize,
    pub(crate) lanes: Vec<LaneInventoryOut>,
    pub(crate) suspects: Vec<SuspectOut>,
}

/// The continuation report, as the `--json` trailer carries it.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct ContinuationReport {
    pub(crate) source_run_id: String,
    /// Always false: nothing in a continuation certifies anything.
    pub(crate) certifies: bool,
    pub(crate) statement: &'static str,
    pub(crate) inventory: InventoryOut,
    pub(crate) candidates: Vec<CandidateOut>,
    /// The (lane, resolution, binary) groups of which something was observed:
    /// a start, a terminal, anything but silence. A group missing from it was
    /// never reached; the report says so. Not part of the trailer.
    #[serde(skip)]
    pub(crate) reached: Vec<ReachedGroup>,
}

fn lane_inventory(plan: &AccountingPlan, recon: &Reconciliation) -> Vec<LaneInventoryOut> {
    plan.lanes
        .iter()
        .map(|l| {
            let expected = recon.accounted.iter().filter(|a| a.id.lane == l.lane).count();
            let (availability, reason) = if let Some(why) = recon.superseded.get(&l.lane.get()) {
                (LaneAvailability::Unavailable, Some(format!("the plan stopped describing this lane: {why}")))
            } else {
                match &l.inventory {
                    Inventory::Skipped(why) => (LaneAvailability::Skipped, Some(why.clone())),
                    Inventory::Unavailable(why) => (LaneAvailability::Unavailable, Some(why.to_string())),
                    Inventory::DocTests => (
                        LaneAvailability::Doctests,
                        Some("doctests cannot be enumerated".to_owned()),
                    ),
                    Inventory::Prepared { unlisted, .. } if !unlisted.is_empty() => (
                        LaneAvailability::Partial,
                        Some(format!(
                            "{} cannot be enumerated, so the tests in {} are outside the inventory: {}",
                            output::count(unlisted.len(), "binary"),
                            if unlisted.len() == 1 { "it" } else { "them" },
                            unlisted.iter().map(|(id, why)| format!("{id} ({why})")).collect::<Vec<_>>().join("; ")
                        )),
                    ),
                    Inventory::Prepared { .. } => (LaneAvailability::Complete, None),
                }
            };
            LaneInventoryOut {
                lane: l.lane,
                label: l.label.clone(),
                kind: l.kind,
                availability,
                reason,
                expected_executions: expected,
            }
        })
        .collect()
}

/// The tests a lane without a complete inventory blamed when it was stopped:
/// the per-test cap names a suspect on an unattributed stream. A partial lane
/// contributes only uncharged terminations, since an attributed termination
/// already belongs to an execution. Named with no binary, never turned into
/// an execution.
fn suspects(
    plan: &AccountingPlan,
    recon: &Reconciliation,
    records: &[JournalRecord],
) -> Vec<SuspectOut> {
    let blind: BTreeSet<usize> = plan
        .lanes
        .iter()
        .filter(|l| l.inventory.is_unavailable())
        .map(|l| l.lane.get())
        .chain(recon.superseded.keys().copied())
        .collect();
    let mut out: Vec<SuspectOut> = Vec::new();
    for r in records {
        let JournalRecord::Terminated(t) = r else {
            continue;
        };
        let (Some(lane), Some(test)) = (t.lane, &t.test) else {
            continue;
        };
        let lane_idx = LaneIdx::new(lane);
        let partial_unattributed = t.charged.is_none()
            && plan
                .lane(lane_idx)
                .is_some_and(|l| !l.inventory.unlisted().is_empty());
        if !blind.contains(&lane) && !partial_unattributed {
            continue;
        }
        let label = plan
            .lane(lane_idx)
            .map_or_else(|| format!("lane {lane}"), |l| l.label.clone());
        let s = SuspectOut {
            lane: label,
            test: test.clone(),
            cause: t.cause,
        };
        if !out.iter().any(|o| o.lane == s.lane && o.test == s.test) {
            out.push(s);
        }
    }
    out
}

/// Build the report for run `plan.run_id`, or `None` when there is nothing to
/// report: no unresolved execution and no suspect a blind lane named.
pub(crate) fn build_continuation(
    plan: &AccountingPlan,
    recon: &Reconciliation,
    records: &[JournalRecord],
) -> Option<ContinuationReport> {
    let mut unresolved = candidates_of(recon).peekable();
    let suspects = suspects(plan, recon, records);
    if unresolved.peek().is_none() && suspects.is_empty() {
        return None;
    }
    let lanes = lane_inventory(plan, recon);
    let enumerable: Vec<&LaneInventoryOut> = lanes
        .iter()
        .filter(|l| {
            matches!(
                l.availability,
                LaneAvailability::Complete
                    | LaneAvailability::Partial
                    | LaneAvailability::Unavailable
            )
        })
        .collect();
    let available = enumerable
        .iter()
        .filter(|l| l.availability != LaneAvailability::Unavailable)
        .count();
    let availability = if enumerable.is_empty() || available == 0 {
        InventoryAvailability::Unavailable
    } else if enumerable
        .iter()
        .all(|l| l.availability == LaneAvailability::Complete)
        && plan.complete
        && recon.superseded.is_empty()
    {
        InventoryAvailability::Complete
    } else {
        InventoryAvailability::Partial
    };

    let label_of = |lane: usize| {
        plan.lane(LaneIdx::new(lane))
            .map_or_else(|| format!("lane {lane}"), |l| l.label.clone())
    };
    // The diagnostic and JSON contracts include every unresolved identity.
    let candidates: Vec<CandidateOut> = unresolved
        .map(|c| CandidateOut {
            lane: label_of(c.id.lane.get()),
            resolution: c.id.pair.resolution.as_option().map(str::to_owned),
            package: c.id.pair.unit.package.clone(),
            binary: format!("{}:{}", c.id.pair.unit.kind, c.id.pair.unit.target),
            test: c.id.pair.test.as_str().to_owned(),
            outcome: c.outcome,
            detail: c.detail,
            execution: c.id.clone(),
        })
        .collect();

    Some(ContinuationReport {
        source_run_id: plan.run_id.clone(),
        certifies: false,
        statement: CONTINUATION_STATEMENT,
        inventory: InventoryOut {
            scope: "binary_tests",
            availability,
            plan_complete: plan.complete,
            journal_closed: recon.journal_closed,
            expected_executions: recon.accounted.len(),
            unresolved: candidates.len(),
            anomalies: recon.anomalies.len(),
            lanes,
            suspects,
        },
        candidates,
        reached: recon
            .accounted
            .iter()
            .filter(|a| a.outcome != Outcome::Unobserved)
            .map(|a| ReachedGroup {
                lane: a.id.lane,
                resolution: a.id.pair.resolution.clone(),
                unit: a.id.pair.unit.clone(),
            })
            .collect(),
    })
}

/// The report as text, line by line (the caller prefixes them). Fail-fast
/// casualties are counted per binary, not listed; `--json` names each.
pub(crate) fn render_continuation(report: &ContinuationReport) -> Vec<String> {
    let mut out = Vec::new();
    let n = report.candidates.len();
    out.push(format!(
        "diagnostic continuation: {n} unresolved {} (of {} expected)",
        if n == 1 { "execution" } else { "executions" },
        report.inventory.expected_executions
    ));

    // lane -> resolution -> binary, in the plan's order. A group none of whose
    // executions was ever seen was never reached: the binary a stop actually
    // killed is the one with an `interrupted` line.
    // Grouped on the execution's typed lane, resolution and unit, then
    // rendered: the heading is display only, and two lanes can render the
    // same one (lane `a/b` with resolution `p` against lane `a/b / p` with
    // none), which as a key would merge their groups and mark a binary that
    // never ran as reached.
    let mut groups: Vec<(String, Vec<&CandidateOut>)> = Vec::new();
    let mut keys = Vec::new();
    for c in &report.candidates {
        let id = (
            c.execution.lane,
            &c.execution.pair.resolution,
            &c.execution.pair.unit,
        );
        match keys.iter().position(|k| *k == id) {
            Some(i) => groups[i].1.push(c),
            None => {
                let heading = match &c.resolution {
                    Some(r) => format!("{} / {r} / {} / {}", c.lane, c.package, c.binary),
                    None => format!("{} / {} / {}", c.lane, c.package, c.binary),
                };
                keys.push(id);
                groups.push((heading, vec![c]));
            }
        }
    }
    for (key, members) in &groups {
        let seen = members.iter().any(|c| {
            report.reached.iter().any(|group| {
                group.lane == c.execution.lane
                    && group.resolution == c.execution.pair.resolution
                    && group.unit == c.execution.pair.unit
            })
        });
        // Fail-fast casualties are summarised by count: the failure that
        // stopped the run is already reported, and its casualties would bury
        // it. Every other unresolved execution (killed, hung, interrupted,
        // deadline) stays named; the full list is in `--json`.
        let (casualties, named): (Vec<&&CandidateOut>, Vec<&&CandidateOut>) =
            members.iter().partition(|c| is_fail_fast_casualty(c));
        out.push(String::new());
        // A binary never reached at all folds into one line; one that ran
        // (its failure stopped the run) keeps its heading, so the count reads
        // as the rest of that binary, not as a binary that never started.
        if named.is_empty() && !seen {
            out.push(format!(
                "{key}: not reached, {}",
                output::count(casualties.len(), "test")
            ));
            continue;
        }
        out.push(if seen {
            key.clone()
        } else {
            format!("{key} (not reached)")
        });
        for c in named {
            let detail = c.detail.map_or_else(String::new, |d| {
                format!("  {}", d.as_str().replace('_', " "))
            });
            out.push(format!("  {:<11}  {}{detail}", c.outcome.as_str(), c.test));
        }
        if !casualties.is_empty() {
            out.push(format!(
                "  not reached: {}",
                output::count(casualties.len(), "test")
            ));
        }
    }

    for lane in report.inventory.lanes.iter().filter(|l| {
        matches!(
            l.availability,
            LaneAvailability::Unavailable | LaneAvailability::Partial
        )
    }) {
        out.push(String::new());
        out.push(format!(
            "inventory {} for {}: {}",
            lane.availability,
            lane.label,
            lane.reason.as_deref().unwrap_or("not recorded")
        ));
        for s in report
            .inventory
            .suspects
            .iter()
            .filter(|s| s.lane == lane.label)
        {
            out.push(format!(
                "  suspect      {}  {} (named by a shared stream; its binary is unknown)",
                s.test,
                s.cause.as_str().replace('_', " ")
            ));
        }
    }

    out.push(String::new());
    out.push(format!("note: {}.", report.statement));
    out.push(
        "note: an unobserved execution may have run if records were lost; missing evidence is not \
         proof of non-execution. A timed-out test exceeded its budget; that is not proof it caused a hang."
            .to_owned(),
    );
    out
}

/// An execution that never started only because an earlier failure stopped
/// the run (fail fast), as opposed to one a kill, hang or interrupt left.
fn is_fail_fast_casualty(c: &CandidateOut) -> bool {
    c.outcome == Outcome::Unobserved && c.detail == Some(Detail::FailFast)
}

#[cfg(test)]
mod continuation_tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn unit(target: &str) -> BinaryUnit {
        BinaryUnit {
            package_id: "path+file:///x/crate-a#crate-a@0.1.0".into(),
            package: "crate-a".into(),
            kind: "test".into(),
            target: target.into(),
        }
    }

    fn pair(u: &BinaryUnit, test: &str) -> PairId {
        PairId {
            shape: "s".into(),
            resolution: Resolution::Combined,
            unit: u.clone(),
            test: test.into(),
        }
    }

    fn obs(lane: usize, stream: u64, u: &BinaryUnit, event: ObsEvent) -> JournalRecord {
        JournalRecord::Observed {
            lane,
            stream,
            origin: StreamOrigin::Binary {
                resolution: None,
                unit: u.clone(),
                one_test: None,
            },
            event,
        }
    }

    fn lane(idx: usize, label: &str, kind: LaneKind, tests: &[(&BinaryUnit, &str)]) -> LaneRecord {
        let inventory = if kind == LaneKind::DocOnly {
            Inventory::DocTests
        } else {
            Inventory::Prepared {
                executions: tests.iter().map(|(u, t)| pair(u, t)).collect(),
                ignored_selected: Vec::new(),
                outside_claim: Vec::new(),
                artifacts: Vec::new(),
                unlisted: Vec::new(),
            }
        };
        LaneRecord {
            inventory,
            ..LaneRecord::empty(LaneIdx::new(idx), label.into(), kind, "s".into())
        }
    }

    fn plan_of(lanes: Vec<LaneRecord>) -> AccountingPlan {
        AccountingPlan {
            run_id: "123456-2".into(),
            complete: true,
            lanes,
            ..AccountingPlan::default()
        }
    }

    fn deadline() -> JournalRecord {
        JournalRecord::Terminated(Termination {
            scope: TerminationScope::Run,
            lane: None,
            stream: None,
            cause: TerminationCause::PhaseDeadline,
            test: None,
            charged: None,
        })
    }

    /// Validation case: a partial-profile serial lane killed mid-run names the
    /// interrupted test and the ones never reached.
    #[test]
    fn a_killed_lane_names_its_unresolved_tests() {
        let u = unit("integration");
        let p = plan_of(vec![lane(
            0,
            "default",
            LaneKind::Serial,
            &[
                (&u, "detector::alpha"),
                (&u, "detector::beta"),
                (&u, "detector::gamma"),
            ],
        )]);
        let records = vec![
            obs(0, 1, &u, ObsEvent::SuiteStarted { test_count: 3 }),
            obs(
                0,
                1,
                &u,
                ObsEvent::Started {
                    name: "detector::alpha".into(),
                },
            ),
            deadline(),
        ];
        let recon = reconcile(&p, &records, false, Vec::new());
        let report = build_continuation(&p, &recon, &records).unwrap();
        assert_eq!(report.candidates.len(), 3);
        assert_eq!(report.candidates[0].outcome, Outcome::Interrupted);
        assert_eq!(report.candidates[0].detail, Some(Detail::PhaseDeadline));
        assert_eq!(report.candidates[1].outcome, Outcome::Unobserved);
        assert!(!report.certifies);
        assert_eq!(
            report.inventory.availability,
            InventoryAvailability::Complete
        );

        let text = render_continuation(&report).join("\n");
        assert!(
            text.contains("diagnostic continuation: 3 unresolved executions"),
            "{text}"
        );
        assert!(
            text.contains("default / crate-a / test:integration\n"),
            "{text}"
        );
        assert!(
            text.contains("  interrupted  detector::alpha  phase deadline"),
            "{text}"
        );
        assert!(
            text.contains("  unobserved   detector::gamma  phase deadline"),
            "{text}"
        );
        assert!(text.contains("certifies nothing"), "{text}");
    }

    /// Two lanes whose groups render the same heading stay two groups: the
    /// one never reached reads so, rather than borrowing the other's start.
    #[test]
    fn groups_key_on_the_execution_not_its_heading() {
        let u = unit("integration");
        let p = plan_of(vec![
            lane(0, "dup", LaneKind::Serial, &[(&u, "a")]),
            lane(1, "dup", LaneKind::Serial, &[(&u, "a")]),
        ]);
        let records = vec![
            obs(0, 1, &u, ObsEvent::SuiteStarted { test_count: 1 }),
            obs(0, 1, &u, ObsEvent::Started { name: "a".into() }),
            deadline(),
        ];
        let recon = reconcile(&p, &records, false, Vec::new());
        let report = build_continuation(&p, &recon, &records).unwrap();
        assert_eq!(report.candidates.len(), 2);
        let text = render_continuation(&report).join("\n");
        assert!(
            text.contains("dup / crate-a / test:integration\n"),
            "{text}"
        );
        assert!(
            text.contains("dup / crate-a / test:integration (not reached)"),
            "{text}"
        );
    }

    /// Validation case: a lane with no attribution reports its inventory
    /// unavailable and names no invented execution; only the suspect the
    /// shared stream blamed is mentioned.
    #[test]
    fn a_lane_with_no_attribution_reports_unavailable_instead_of_inventing_names() {
        let mut l = LaneRecord::empty(
            LaneIdx::new(0),
            "threaded".into(),
            LaneKind::Serial,
            "s".into(),
        );
        l.inventory = Inventory::Unavailable(UnavailableReason::CargoThreaded);
        let p = plan_of(vec![l]);
        let records = vec![JournalRecord::Terminated(Termination {
            scope: TerminationScope::Lane,
            lane: Some(0),
            stream: Some(7),
            cause: TerminationCause::PerTestDeadline,
            test: Some("suite::hung".into()),
            charged: None,
        })];
        let recon = reconcile(&p, &records, false, Vec::new());
        let report = build_continuation(&p, &recon, &records).unwrap();
        assert!(report.candidates.is_empty());
        assert_eq!(
            report.inventory.availability,
            InventoryAvailability::Unavailable
        );
        assert_eq!(report.inventory.suspects.len(), 1);
        assert_eq!(report.inventory.suspects[0].test, "suite::hung");
        let text = render_continuation(&report).join("\n");
        assert!(
            text.contains("inventory unavailable for threaded"),
            "{text}"
        );
        assert!(text.contains("suspect"), "{text}");
        assert!(text.contains(CONTINUATION_STATEMENT), "{text}");
        assert!(
            text.contains("missing evidence is not proof of non-execution"),
            "{text}"
        );
    }

    /// A partial lane can also stop in an unenumerable binary. Its shared
    /// stream names a suspect, but cannot identify a binary or an execution.
    #[test]
    fn a_partial_lane_reports_unattributed_termination_suspects() {
        let mut l = LaneRecord::empty(
            LaneIdx::new(0),
            "default".into(),
            LaneKind::Serial,
            "s".into(),
        );
        l.inventory = Inventory::Prepared {
            executions: Vec::new(),
            ignored_selected: Vec::new(),
            outside_claim: Vec::new(),
            artifacts: Vec::new(),
            unlisted: vec![("crate-a::custom".into(), "no libtest listing".into())],
        };
        let p = plan_of(vec![l]);
        let records = vec![JournalRecord::Terminated(Termination {
            scope: TerminationScope::Stream,
            lane: Some(0),
            stream: Some(7),
            cause: TerminationCause::PerTestDeadline,
            test: Some("suite::hung".into()),
            charged: None,
        })];
        let recon = reconcile(&p, &records, false, Vec::new());
        let report = build_continuation(&p, &recon, &records).unwrap();
        assert!(report.candidates.is_empty());
        assert_eq!(
            report.inventory.lanes[0].availability,
            LaneAvailability::Partial
        );
        assert_eq!(report.inventory.suspects.len(), 1);
        assert_eq!(report.inventory.suspects[0].test, "suite::hung");
        let text = render_continuation(&report).join("\n");
        assert!(text.contains("suspect      suite::hung"), "{text}");
    }

    /// A partial inventory must not repeat an attributed execution as a
    /// binary-less suspect.
    #[test]
    fn a_partial_lane_does_not_repeat_a_charged_termination_as_a_suspect() {
        let u = unit("integration");
        let mut l = lane(0, "default", LaneKind::Serial, &[(&u, "suite::hung")]);
        if let Inventory::Prepared { unlisted, .. } = &mut l.inventory {
            *unlisted = vec![("crate-a::custom".into(), "no libtest listing".into())];
        }
        let p = plan_of(vec![l]);
        let records = vec![JournalRecord::Terminated(Termination {
            scope: TerminationScope::Stream,
            lane: Some(0),
            stream: Some(7),
            cause: TerminationCause::PerTestDeadline,
            test: Some("suite::hung".into()),
            charged: Some(ChargedTo {
                resolution: None,
                unit: u,
            }),
        })];
        let recon = reconcile(&p, &records, false, Vec::new());
        assert!(suspects(&p, &recon, &records).is_empty());
    }

    /// Validation case: the same test selected by two lanes is two candidates.
    #[test]
    fn the_same_test_in_two_lanes_is_two_candidates() {
        let u = unit("integration");
        let p = plan_of(vec![
            lane(0, "serial", LaneKind::Serial, &[(&u, "t::a")]),
            lane(1, "parallel", LaneKind::Parallel, &[(&u, "t::a")]),
        ]);
        let records = vec![deadline()];
        let recon = reconcile(&p, &records, false, Vec::new());
        let report = build_continuation(&p, &recon, &records).unwrap();
        assert_eq!(report.candidates.len(), 2);
        assert_ne!(
            report.candidates[0].execution,
            report.candidates[1].execution
        );
        assert_eq!(report.candidates[0].lane, "serial");
        assert_eq!(report.candidates[1].lane, "parallel");
    }

    /// Failed, timed-out and passed executions stand as results; only the
    /// unresolved ones are candidates.
    #[test]
    fn only_interrupted_and_unobserved_are_candidates() {
        let u = unit("integration");
        let p = plan_of(vec![lane(
            0,
            "default",
            LaneKind::Serial,
            &[(&u, "a"), (&u, "b"), (&u, "c"), (&u, "d")],
        )]);
        let records = vec![
            obs(0, 1, &u, ObsEvent::SuiteStarted { test_count: 4 }),
            obs(0, 1, &u, ObsEvent::Started { name: "a".into() }),
            obs(
                0,
                1,
                &u,
                ObsEvent::Finished {
                    name: "a".into(),
                    result: TestResult::Ok,
                },
            ),
            obs(0, 1, &u, ObsEvent::Started { name: "b".into() }),
            obs(
                0,
                1,
                &u,
                ObsEvent::Finished {
                    name: "b".into(),
                    result: TestResult::Failed,
                },
            ),
            obs(0, 1, &u, ObsEvent::Started { name: "c".into() }),
            deadline(),
        ];
        let recon = reconcile(&p, &records, false, Vec::new());
        let names: Vec<&str> = candidates_of(&recon)
            .map(|c| c.id.pair.test.as_str())
            .collect();
        assert_eq!(names, vec!["c", "d"]);
    }

    /// A run with nothing unresolved has no continuation.
    #[test]
    fn a_clean_run_has_nothing_to_continue() {
        let u = unit("integration");
        let p = plan_of(vec![lane(0, "default", LaneKind::Serial, &[(&u, "a")])]);
        let records = vec![
            obs(0, 1, &u, ObsEvent::SuiteStarted { test_count: 1 }),
            obs(0, 1, &u, ObsEvent::Started { name: "a".into() }),
            obs(
                0,
                1,
                &u,
                ObsEvent::Finished {
                    name: "a".into(),
                    result: TestResult::Ok,
                },
            ),
        ];
        let recon = reconcile(&p, &records, true, Vec::new());
        assert!(build_continuation(&p, &recon, &records).is_none());
    }

    /// A superseded lane's observations are not read, and the lane reads
    /// unavailable with the reason.
    #[test]
    fn a_superseded_lane_is_unavailable_with_its_reason() {
        let u = unit("integration");
        let p = plan_of(vec![
            lane(0, "first", LaneKind::Serial, &[(&u, "a")]),
            lane(1, "second", LaneKind::Parallel, &[(&u, "b")]),
        ]);
        let records = vec![
            JournalRecord::LaneSuperseded {
                lane: 1,
                reason: "artifacts changed since the plan".into(),
            },
            obs(
                1,
                3,
                &u,
                ObsEvent::Started {
                    name: "other".into(),
                },
            ),
            deadline(),
        ];
        let recon = reconcile(&p, &records, false, Vec::new());
        assert!(recon.anomalies.is_empty(), "{:?}", recon.anomalies);
        assert_eq!(
            recon.accounted.len(),
            1,
            "the superseded lane expects nothing"
        );
        let report = build_continuation(&p, &recon, &records).unwrap();
        let second = report
            .inventory
            .lanes
            .iter()
            .find(|l| l.label == "second")
            .unwrap();
        assert_eq!(second.availability, LaneAvailability::Unavailable);
        assert!(
            second
                .reason
                .as_deref()
                .unwrap()
                .contains("artifacts changed")
        );
        assert_eq!(
            report.inventory.availability,
            InventoryAvailability::Partial
        );
    }

    /// The `--json` shape: the source run id, an explicit statement that it
    /// certifies nothing, the inventory's availability and completeness, and
    /// every candidate's full execution identity, outcome and detail.
    #[test]
    fn the_report_serializes_the_documented_object() {
        let u = unit("integration");
        let p = plan_of(vec![lane(
            0,
            "default",
            LaneKind::Serial,
            &[(&u, "a"), (&u, "b")],
        )]);
        let records = vec![
            obs(0, 1, &u, ObsEvent::Started { name: "a".into() }),
            deadline(),
        ];
        let recon = reconcile(&p, &records, false, Vec::new());
        let report = build_continuation(&p, &recon, &records).unwrap();
        let v: serde_json::Value = serde_json::to_value(&report).unwrap();
        assert_eq!(v["source_run_id"], "123456-2");
        assert_eq!(v["certifies"], false);
        assert!(
            v["statement"]
                .as_str()
                .unwrap()
                .contains("certifies nothing")
        );
        assert_eq!(v["inventory"]["scope"], "binary_tests");
        assert_eq!(v["inventory"]["availability"], "complete");
        assert_eq!(v["inventory"]["plan_complete"], true);
        assert_eq!(v["inventory"]["journal_closed"], false);
        assert_eq!(v["inventory"]["unresolved"], 2);
        assert_eq!(v["inventory"]["lanes"][0]["availability"], "complete");
        let first = &v["candidates"][0];
        assert_eq!(first["outcome"], "interrupted");
        assert_eq!(first["detail"], "phase_deadline");
        assert_eq!(first["test"], "a");
        assert_eq!(first["execution"]["lane"], 0);
        assert_eq!(first["execution"]["attempt"], 1);
        assert_eq!(first["execution"]["pair"]["unit"]["target"], "integration");
        assert_eq!(v["candidates"][1]["outcome"], "unobserved");
        assert!(
            v.get("reached").is_none(),
            "the rendering aid is not part of the trailer"
        );
    }

    /// A binary of a partial lane the listing could not enumerate is stated,
    /// not hidden: the lane's inventory is partial, with the binary and why.
    #[test]
    fn an_unenumerable_binary_makes_its_lane_partial_and_says_so() {
        let u = unit("integration");
        let mut l = lane(0, "default", LaneKind::Serial, &[(&u, "a")]);
        if let Inventory::Prepared { unlisted, .. } = &mut l.inventory {
            *unlisted = vec![("crate-a::custom".into(), "no libtest listing".into())];
        }
        let p = plan_of(vec![l]);
        let records = vec![deadline()];
        let recon = reconcile(&p, &records, false, Vec::new());
        let report = build_continuation(&p, &recon, &records).unwrap();
        assert_eq!(
            report.inventory.availability,
            InventoryAvailability::Partial
        );
        let text = render_continuation(&report).join("\n");
        assert!(text.contains("inventory partial for default"), "{text}");
        assert!(
            text.contains("crate-a::custom (no libtest listing)"),
            "{text}"
        );
    }

    /// Fail-fast casualties are counted, not listed; an execution a kill left
    /// is still named. The full list stays in the `--json` candidates.
    #[test]
    fn fail_fast_casualties_are_counted_not_named() {
        let first = unit("first");
        let later = unit("second");
        let p = plan_of(vec![lane(
            0,
            "default",
            LaneKind::Serial,
            &[(&first, "a"), (&first, "b"), (&later, "c"), (&later, "d")],
        )]);
        let records = vec![
            obs(0, 1, &first, ObsEvent::Started { name: "a".into() }),
            obs(
                0,
                1,
                &first,
                ObsEvent::Finished {
                    name: "a".into(),
                    result: TestResult::Failed,
                },
            ),
            JournalRecord::Terminated(Termination {
                scope: TerminationScope::Lane,
                lane: Some(0),
                stream: None,
                cause: TerminationCause::FailFast,
                test: None,
                charged: None,
            }),
        ];
        let recon = reconcile(&p, &records, false, Vec::new());
        let report = build_continuation(&p, &recon, &records).unwrap();
        assert_eq!(report.candidates.len(), 3, "--json still carries every one");
        let text = render_continuation(&report).join("\n");
        assert!(
            text.contains("default / crate-a / test:first\n  not reached: 1 test"),
            "{text}"
        );
        assert!(
            text.contains("default / crate-a / test:second: not reached, 2 tests"),
            "{text}"
        );
        assert!(!text.contains("  unobserved"), "{text}");
        assert!(!text.contains(" c "), "{text}");
    }

    /// A group of which nothing was observed is "not reached"; the binary a
    /// stop actually killed is not.
    #[test]
    fn later_binaries_are_distinguished_from_the_one_killed() {
        let killed = unit("first");
        let later = unit("second");
        let p = plan_of(vec![lane(
            0,
            "default",
            LaneKind::Serial,
            &[(&killed, "a"), (&later, "b")],
        )]);
        let records = vec![
            obs(0, 1, &killed, ObsEvent::Started { name: "a".into() }),
            deadline(),
        ];
        let recon = reconcile(&p, &records, false, Vec::new());
        let text =
            render_continuation(&build_continuation(&p, &recon, &records).unwrap()).join("\n");
        assert!(text.contains("default / crate-a / test:first\n"), "{text}");
        assert!(
            text.contains("default / crate-a / test:second (not reached)"),
            "{text}"
        );
    }
}
