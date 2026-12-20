//! Pure read-authority recovery policy.
//!
//! I/O adapters classify their concrete relay result into this vocabulary, ask
//! this module for the next transition, and then apply the selected effect. Disk
//! reads, plugin refreshes, sleeps, and logging remain at the adapter boundary.

/// The authority observation shared by realtime and preflight read adapters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorityObservation {
    Current,
    Detached,
    MissingReplica,
    SyncPending,
    Error,
}

/// Facts needed to select the next read-authority recovery transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthorityRecoveryFacts {
    pub observation: AuthorityObservation,
    pub editor_open: bool,
    pub retries_remaining: bool,
    /// Some adapters own a distinct model-rebuild effect after their bounded
    /// retry loop. Others already performed that work and must not repeat it.
    pub rebuild_after_retry_exhaustion: bool,
    /// The live editor endpoint ANSWERED and refused to serve this document.
    ///
    /// This is proof, not a guess, and it is the fact `editor_open` cannot
    /// supply: attachment is a latch that outlives the endpoint's own refusal.
    /// Without it the resolver had a reachable state with no outgoing
    /// transition — an attached latch plus a missing replica plus an endpoint
    /// that will never rebuild it — and only an operator reopening the editor
    /// tab could clear it. `formal/tla/EditorReplicaStrand.tla` proves that state
    /// is a genuine state-graph deadlock, and that this fact is what removes it.
    ///
    /// Must never be set for a timeout, a refused connection, or a missing
    /// socket: those are retryable, and treating them as refusals would turn the
    /// disk-descent guard into a silent `--force-disk`.
    pub endpoint_definitively_refused: bool,
}

/// The effect an I/O adapter must apply next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthorityRecoveryDecision {
    AcceptCurrent,
    Retry { request_plugin_refresh: bool },
    RebuildFromPlugin,
    DescendToDisk,
    FailClosed,
}

/// Why the IPC build-mismatch recovery definitively refused another editor
/// native-library reload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildMismatchRefusal {
    SenderExecutableReplaced,
    ReloadAlreadyRequested,
}

/// Which side of an install's IPC build boundary is stale when an attached
/// editor cannot serve current text.
///
/// This is the one classification of a sender/listener build mismatch. The
/// recovery effect (re-exec, bounded wait for the marked recycle, or no wait)
/// and the rendered advice are both derived from it, so the two cannot
/// disagree. Every variant means the editor already runs, or was already asked
/// to run, the installed build, so none of them may prescribe
/// `agent-doc admin reload-lib`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BuildBoundary {
    /// This process is executing replaced agent-doc bytes. The editor listener
    /// rejects its handshake correctly; this process's own re-exec is the
    /// recovery, so it must not wait on itself.
    SenderIsThisProcess,
    /// The document's route-owned host supervisor is executing replaced bytes
    /// and the install already marked its `install_fanout` recycle. Wait a
    /// bounded window for that re-exec, then retry.
    SenderIsRouteSupervisor,
    /// The listener already accepted a reload for this build and the mismatch
    /// survived it. Wait for a new endpoint generation.
    ListenerReloadSpent,
}

impl BuildBoundary {
    pub const fn token(self) -> &'static str {
        match self {
            Self::SenderIsThisProcess => "sender_is_this_process",
            Self::SenderIsRouteSupervisor => "sender_is_route_supervisor",
            Self::ListenerReloadSpent => "listener_reload_spent",
        }
    }
}

/// Facts behind [`classify_build_boundary`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BuildBoundaryFacts {
    /// A typed refusal receipt an IPC send in this process produced.
    pub observed_refusal: Option<BuildMismatchRefusal>,
    /// This process's executable was replaced on disk after it started.
    pub this_process_executable_replaced: bool,
    /// The document's route-owned host supervisor is proven stale, and an
    /// `install_fanout` recycle request for it is outstanding.
    pub route_supervisor_awaiting_install_recycle: bool,
}

/// Classify an install's IPC build boundary.
///
/// A typed receipt wins over inference. Otherwise this process's own replaced
/// executable wins over the route supervisor, because a process must never wait
/// for a recycle that only its own idle boundary can perform. `None` means no
/// sender is proven stale.
pub const fn classify_build_boundary(facts: BuildBoundaryFacts) -> Option<BuildBoundary> {
    match facts.observed_refusal {
        Some(BuildMismatchRefusal::SenderExecutableReplaced) => {
            return Some(BuildBoundary::SenderIsThisProcess);
        }
        Some(BuildMismatchRefusal::ReloadAlreadyRequested) => {
            return Some(BuildBoundary::ListenerReloadSpent);
        }
        None => {}
    }
    if facts.this_process_executable_replaced {
        Some(BuildBoundary::SenderIsThisProcess)
    } else if facts.route_supervisor_awaiting_install_recycle {
        Some(BuildBoundary::SenderIsRouteSupervisor)
    } else {
        None
    }
}

/// Facts used to choose terminal guidance after attached-editor authority
/// recovery is exhausted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttachedEditorRecoveryFacts {
    pub build_boundary: Option<BuildBoundary>,
    pub endpoints_found: bool,
    pub all_endpoints_unreachable: bool,
}

/// The only terminal actions an attached-editor refusal may prescribe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachedEditorRecoveryDecision {
    /// The command sender is the stale side. Replacing editor bytes cannot
    /// resolve the mismatch; wait for the route-owned supervisor replacement.
    WaitForSenderRecycle,
    /// The document's route-owned supervisor is the stale sender and its
    /// install-fanout recycle is already marked. The editor already runs the
    /// installed build. Wait a bounded window for that re-exec, then retry; the
    /// replica returns on its own.
    WaitForRouteSenderRecycle,
    /// A reload already landed against this listener build and the mismatch
    /// survived it. Wait for a new endpoint generation instead of repeating it.
    WaitForEndpointGeneration,
    RestartEditor,
    ReregisterEditor,
    ReloadEditor,
}

/// Facts for [`decide_route_missing_replica_recovery`].
///
/// The route already holds an attached-editor disk-read refusal. These facts
/// say whether that refusal may be shown, or whether an `install_fanout`
/// recycle already scheduled for the installed build has to run first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteMissingReplicaRecoveryFacts {
    /// The refusal's terminal class is [`AttachedEditorRecoveryDecision::ReloadEditor`]
    /// or [`AttachedEditorRecoveryDecision::WaitForRouteSenderRecycle`] (the same
    /// state once the install boundary is classified). Restart and reregister
    /// remedies are not this conflict.
    pub attached_reload_editor_refusal: bool,
    /// A safe-boundary recycle with an install-fanout reason is already requested.
    /// The route must not schedule another one.
    pub outstanding_install_fanout: bool,
    /// The route-owned host supervisor is already executing the installed build.
    pub sender_on_installed_build: bool,
    /// This resolve is the stale supervisor. Waiting here holds the idle
    /// boundary its re-exec needs.
    pub resolve_blocks_sender_reexec: bool,
}

/// What `route_queue_activation` does with an exhausted missing-replica refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteMissingReplicaRecovery {
    /// No outstanding install-fanout recycle. Keep the refusal's own remedy
    /// (#84 `reload-lib` when the class is reload) and retry only if the editor
    /// replica witness changes.
    WitnessGate,
    /// The sender is already on the installed build. Retry the resolve once.
    RetrySenderInstalled,
    /// Wait for the already-scheduled idle-boundary re-exec, then retry if the
    /// sender lands on the installed build.
    WaitForScheduledRecycle,
    /// Waiting would hold the stale sender's idle boundary. Stop this resolve
    /// without prescribing `reload-lib` and without another recycle.
    DeferToScheduledRecycle,
}

/// Route recovery when missing-replica exhaustion would otherwise prescribe
/// `reload-lib` while an `install_fanout` recycle is already outstanding.
///
/// Disk stays refused for an attached editor. This chooses the route's next
/// step only; it does not read disk and it does not request a recycle.
pub const fn decide_route_missing_replica_recovery(
    facts: RouteMissingReplicaRecoveryFacts,
) -> RouteMissingReplicaRecovery {
    if !facts.attached_reload_editor_refusal || !facts.outstanding_install_fanout {
        return RouteMissingReplicaRecovery::WitnessGate;
    }
    if facts.sender_on_installed_build {
        RouteMissingReplicaRecovery::RetrySenderInstalled
    } else if facts.resolve_blocks_sender_reexec {
        RouteMissingReplicaRecovery::DeferToScheduledRecycle
    } else {
        RouteMissingReplicaRecovery::WaitForScheduledRecycle
    }
}

/// Decide terminal recovery without consulting presentation strings.
pub const fn decide_attached_editor_recovery(
    facts: AttachedEditorRecoveryFacts,
) -> AttachedEditorRecoveryDecision {
    if let Some(boundary) = facts.build_boundary {
        return match boundary {
            BuildBoundary::SenderIsThisProcess => {
                AttachedEditorRecoveryDecision::WaitForSenderRecycle
            }
            BuildBoundary::SenderIsRouteSupervisor => {
                AttachedEditorRecoveryDecision::WaitForRouteSenderRecycle
            }
            BuildBoundary::ListenerReloadSpent => {
                AttachedEditorRecoveryDecision::WaitForEndpointGeneration
            }
        };
    }
    if facts.all_endpoints_unreachable {
        AttachedEditorRecoveryDecision::RestartEditor
    } else if !facts.endpoints_found {
        AttachedEditorRecoveryDecision::ReregisterEditor
    } else {
        AttachedEditorRecoveryDecision::ReloadEditor
    }
}

/// GH #272 (`#runtypingadmit`): what preflight admission does when its initial
/// read meets the attached-editor refusal.
///
/// The refusal is correct at the instant it is taken: the editor holds the
/// document, its replica is not answering, and disk must not be adopted. But
/// for some recovery classes the replica comes back on its own seconds later —
/// a rebuild still in flight after a controller recycle, or a plugin
/// re-registration racing the operator's keystrokes. Refusing outright there
/// dropped the operator's `Run Agent Doc` ("did not run") for a state nobody
/// had to fix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionReplicaHold {
    /// The replica can return without operator action. Hold admission for a
    /// bounded window, observing only, and resolve again when it returns.
    Hold,
    /// Waiting cannot change the facts behind the refusal (an unreachable
    /// endpoint or a build-mismatch refusal). Refuse now
    /// with the named remedy instead of spending the admission budget.
    RefuseNow,
}

/// Decide whether an admission refusal is worth holding for.
pub const fn decide_admission_replica_hold(
    recovery: AttachedEditorRecoveryDecision,
) -> AdmissionReplicaHold {
    match recovery {
        AttachedEditorRecoveryDecision::ReloadEditor
        | AttachedEditorRecoveryDecision::ReregisterEditor
        | AttachedEditorRecoveryDecision::WaitForRouteSenderRecycle => AdmissionReplicaHold::Hold,
        AttachedEditorRecoveryDecision::RestartEditor
        | AttachedEditorRecoveryDecision::WaitForSenderRecycle
        | AttachedEditorRecoveryDecision::WaitForEndpointGeneration => {
            AdmissionReplicaHold::RefuseNow
        }
    }
}

/// One step of the bounded admission hold (`#runtypingadmit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionReplicaHoldStep {
    /// The authority answers again: resolve the document through the normal
    /// precedence (editor buffer first), which is the only path that may admit.
    Reresolve,
    /// Still unavailable and inside the hold budget: keep observing.
    Wait,
    /// The budget is spent with the replica still unavailable: the refusal
    /// stands, with its cause named.
    Expired,
}

/// Decide the next hold step from an observation-only authority read.
///
/// The hold never reads disk and never admits on its own: `Reresolve` hands the
/// decision back to [`decide_authority_recovery`], so a replica that returns is
/// read as the editor's coherent current text and a proven-detached editor is
/// the only way to disk, exactly as without the hold.
pub fn admission_replica_hold_step(
    observation: AuthorityObservation,
    held: std::time::Duration,
    budget: std::time::Duration,
) -> AdmissionReplicaHoldStep {
    match observation {
        AuthorityObservation::Current | AuthorityObservation::Detached => {
            AdmissionReplicaHoldStep::Reresolve
        }
        AuthorityObservation::MissingReplica
        | AuthorityObservation::SyncPending
        | AuthorityObservation::Error
            if held < budget =>
        {
            AdmissionReplicaHoldStep::Wait
        }
        AuthorityObservation::MissingReplica
        | AuthorityObservation::SyncPending
        | AuthorityObservation::Error => AdmissionReplicaHoldStep::Expired,
    }
}

/// Decide the next read-authority transition.
///
/// The load-bearing invariant is that disk is reachable only after the editor is
/// proven not to be serving this document. An attached editor with an unavailable
/// model retries, rebuilds, or fails closed; it never silently adopts disk as
/// current text.
///
/// "Proven not serving" has two witnesses, and for months there was only one.
/// `Detached` is the ordinary witness. The second is
/// `endpoint_definitively_refused`: a live endpoint that answers and rejects has
/// told us it will not serve this document, which the `editor_open` latch cannot
/// express. With only the first witness, an attachment latch left over from a
/// cdylib generation swap made this function total in appearance only — its
/// `FailClosed` arm was a dead end no in-binary action could leave, so every
/// recovery attempt was a retry of an already-exhausted path and the operator had
/// to reopen the editor tab. `formal/tla/EditorReplicaStrand.tla` checks that
/// dead end as a state-graph deadlock, and its wedge configuration is required to
/// keep failing so this arm cannot quietly become unreachable-by-modelling.
///
/// A refusal is only consulted after the retry budget is spent, so a plugin that
/// rejects while mid-reload still gets every retry it would have had.
pub const fn decide_authority_recovery(facts: AuthorityRecoveryFacts) -> AuthorityRecoveryDecision {
    use AuthorityObservation::{Current, Detached, Error, MissingReplica, SyncPending};
    use AuthorityRecoveryDecision::{
        AcceptCurrent, DescendToDisk, FailClosed, RebuildFromPlugin, Retry,
    };

    match facts.observation {
        Current => AcceptCurrent,
        Detached => DescendToDisk,
        MissingReplica | SyncPending | Error if facts.retries_remaining => Retry {
            request_plugin_refresh: matches!(facts.observation, MissingReplica),
        },
        // Retries are spent and the endpoint itself said no. Rebuilding from the
        // plugin would ask the same endpoint that just refused, and failing
        // closed would park in the dead end, so descend on the proof.
        MissingReplica | SyncPending | Error if facts.endpoint_definitively_refused => {
            DescendToDisk
        }
        MissingReplica | SyncPending
            if facts.editor_open && facts.rebuild_after_retry_exhaustion =>
        {
            RebuildFromPlugin
        }
        MissingReplica | SyncPending | Error if facts.editor_open => FailClosed,
        MissingReplica | SyncPending | Error => DescendToDisk,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// GH #272: only the recovery classes whose replica can return on its own
    /// hold admission; every class that needs an operator action refuses now.
    #[test]
    fn admission_replica_hold_is_limited_to_self_healing_recovery_classes() {
        use AttachedEditorRecoveryDecision::{
            ReloadEditor, ReregisterEditor, RestartEditor, WaitForEndpointGeneration,
            WaitForRouteSenderRecycle, WaitForSenderRecycle,
        };
        for (recovery, expected) in [
            (ReloadEditor, AdmissionReplicaHold::Hold),
            (ReregisterEditor, AdmissionReplicaHold::Hold),
            (WaitForRouteSenderRecycle, AdmissionReplicaHold::Hold),
            (RestartEditor, AdmissionReplicaHold::RefuseNow),
            (WaitForSenderRecycle, AdmissionReplicaHold::RefuseNow),
            (WaitForEndpointGeneration, AdmissionReplicaHold::RefuseNow),
        ] {
            assert_eq!(
                decide_admission_replica_hold(recovery),
                expected,
                "{recovery:?}"
            );
        }
    }

    /// GH #272: the hold only ever re-resolves (never reads or admits by
    /// itself), waits while unavailable inside the budget, and expires at it.
    #[test]
    fn admission_replica_hold_step_reresolves_waits_and_expires() {
        use std::time::Duration;
        let budget = Duration::from_secs(20);
        let early = Duration::from_secs(3);
        for observation in OBSERVATIONS {
            let expected_early = match observation {
                AuthorityObservation::Current | AuthorityObservation::Detached => {
                    AdmissionReplicaHoldStep::Reresolve
                }
                _ => AdmissionReplicaHoldStep::Wait,
            };
            assert_eq!(
                admission_replica_hold_step(observation, early, budget),
                expected_early,
                "{observation:?}"
            );
            let expected_late = match observation {
                AuthorityObservation::Current | AuthorityObservation::Detached => {
                    AdmissionReplicaHoldStep::Reresolve
                }
                _ => AdmissionReplicaHoldStep::Expired,
            };
            assert_eq!(
                admission_replica_hold_step(observation, budget, budget),
                expected_late,
                "{observation:?}"
            );
        }
    }

    #[test]
    fn outstanding_install_fanout_does_not_prescribe_reload_while_the_sender_is_stale() {
        let base = RouteMissingReplicaRecoveryFacts {
            attached_reload_editor_refusal: true,
            outstanding_install_fanout: true,
            sender_on_installed_build: false,
            resolve_blocks_sender_reexec: false,
        };
        assert_eq!(
            decide_route_missing_replica_recovery(base),
            RouteMissingReplicaRecovery::WaitForScheduledRecycle,
        );
        assert_eq!(
            decide_route_missing_replica_recovery(RouteMissingReplicaRecoveryFacts {
                resolve_blocks_sender_reexec: true,
                ..base
            }),
            RouteMissingReplicaRecovery::DeferToScheduledRecycle,
        );
        assert_eq!(
            decide_route_missing_replica_recovery(RouteMissingReplicaRecoveryFacts {
                sender_on_installed_build: true,
                ..base
            }),
            RouteMissingReplicaRecovery::RetrySenderInstalled,
        );
    }

    #[test]
    fn reload_lib_remains_when_no_install_fanout_recycle_is_outstanding() {
        for attached in [false, true] {
            for sender_on_installed_build in [false, true] {
                for resolve_blocks_sender_reexec in [false, true] {
                    assert_eq!(
                        decide_route_missing_replica_recovery(RouteMissingReplicaRecoveryFacts {
                            attached_reload_editor_refusal: attached,
                            outstanding_install_fanout: false,
                            sender_on_installed_build,
                            resolve_blocks_sender_reexec,
                        }),
                        RouteMissingReplicaRecovery::WitnessGate,
                        "attached={attached} installed={sender_on_installed_build} blocks={resolve_blocks_sender_reexec}",
                    );
                }
            }
        }
        assert_eq!(
            decide_route_missing_replica_recovery(RouteMissingReplicaRecoveryFacts {
                attached_reload_editor_refusal: false,
                outstanding_install_fanout: true,
                sender_on_installed_build: false,
                resolve_blocks_sender_reexec: false,
            }),
            RouteMissingReplicaRecovery::WitnessGate,
        );
    }

    #[test]
    fn definitive_build_mismatch_refusals_override_reload_shaped_fallbacks() {
        let base = AttachedEditorRecoveryFacts {
            build_boundary: None,
            endpoints_found: true,
            all_endpoints_unreachable: false,
        };
        let observed = |refusal| {
            classify_build_boundary(BuildBoundaryFacts {
                observed_refusal: Some(refusal),
                ..BuildBoundaryFacts::default()
            })
        };

        assert_eq!(
            decide_attached_editor_recovery(AttachedEditorRecoveryFacts {
                build_boundary: observed(BuildMismatchRefusal::SenderExecutableReplaced),
                ..base
            }),
            AttachedEditorRecoveryDecision::WaitForSenderRecycle,
        );
        assert_eq!(
            decide_attached_editor_recovery(AttachedEditorRecoveryFacts {
                build_boundary: observed(BuildMismatchRefusal::ReloadAlreadyRequested),
                ..base
            }),
            AttachedEditorRecoveryDecision::WaitForEndpointGeneration,
        );
    }

    /// The install boundary is classified once. A
    /// typed receipt wins, then this process's own replaced executable (it
    /// must never wait for its own recycle), then the route supervisor's marked
    /// install recycle. No fact means no stale sender.
    #[test]
    fn build_boundary_classification_orders_receipt_then_self_then_route_supervisor() {
        use BuildBoundary::{ListenerReloadSpent, SenderIsRouteSupervisor, SenderIsThisProcess};
        let receipts = [
            None,
            Some(BuildMismatchRefusal::SenderExecutableReplaced),
            Some(BuildMismatchRefusal::ReloadAlreadyRequested),
        ];
        for observed_refusal in receipts {
            for this_process_executable_replaced in [false, true] {
                for route_supervisor_awaiting_install_recycle in [false, true] {
                    let expected = match observed_refusal {
                        Some(BuildMismatchRefusal::SenderExecutableReplaced) => {
                            Some(SenderIsThisProcess)
                        }
                        Some(BuildMismatchRefusal::ReloadAlreadyRequested) => {
                            Some(ListenerReloadSpent)
                        }
                        None if this_process_executable_replaced => Some(SenderIsThisProcess),
                        None if route_supervisor_awaiting_install_recycle => {
                            Some(SenderIsRouteSupervisor)
                        }
                        None => None,
                    };
                    assert_eq!(
                        classify_build_boundary(BuildBoundaryFacts {
                            observed_refusal,
                            this_process_executable_replaced,
                            route_supervisor_awaiting_install_recycle,
                        }),
                        expected,
                        "{observed_refusal:?} self={this_process_executable_replaced} \
                         route={route_supervisor_awaiting_install_recycle}",
                    );
                }
            }
        }
    }

    /// Install boundary: a stale route supervisor whose install recycle
    /// is marked is self-healing, so admission holds for it, unlike a stale
    /// sender in this very process, whose recycle a hold would only delay.
    #[test]
    fn route_supervisor_install_boundary_holds_admission_and_never_reloads() {
        let recovery = decide_attached_editor_recovery(AttachedEditorRecoveryFacts {
            build_boundary: Some(BuildBoundary::SenderIsRouteSupervisor),
            endpoints_found: true,
            all_endpoints_unreachable: false,
        });
        assert_eq!(
            recovery,
            AttachedEditorRecoveryDecision::WaitForRouteSenderRecycle
        );
        assert_eq!(
            decide_admission_replica_hold(recovery),
            AdmissionReplicaHold::Hold
        );
    }

    #[test]
    fn attached_editor_terminal_recovery_table_is_exhaustive() {
        use AttachedEditorRecoveryDecision::{
            ReloadEditor, ReregisterEditor, RestartEditor, WaitForEndpointGeneration,
            WaitForRouteSenderRecycle, WaitForSenderRecycle,
        };

        let cases = [
            (
                Some(BuildBoundary::SenderIsThisProcess),
                true,
                false,
                WaitForSenderRecycle,
            ),
            (
                Some(BuildBoundary::SenderIsRouteSupervisor),
                true,
                false,
                WaitForRouteSenderRecycle,
            ),
            (
                Some(BuildBoundary::ListenerReloadSpent),
                true,
                false,
                WaitForEndpointGeneration,
            ),
            (None, true, true, RestartEditor),
            (None, false, false, ReregisterEditor),
            (None, true, false, ReloadEditor),
        ];
        for (build_boundary, endpoints_found, unreachable, expected) in cases {
            assert_eq!(
                decide_attached_editor_recovery(AttachedEditorRecoveryFacts {
                    build_boundary,
                    endpoints_found,
                    all_endpoints_unreachable: unreachable,
                }),
                expected,
            );
        }
    }

    fn decide(
        observation: AuthorityObservation,
        editor_open: bool,
        retries_remaining: bool,
        rebuild_after_retry_exhaustion: bool,
    ) -> AuthorityRecoveryDecision {
        decide_authority_recovery(AuthorityRecoveryFacts {
            observation,
            editor_open,
            retries_remaining,
            rebuild_after_retry_exhaustion,
            endpoint_definitively_refused: false,
        })
    }

    const OBSERVATIONS: [AuthorityObservation; 5] = [
        AuthorityObservation::Current,
        AuthorityObservation::Detached,
        AuthorityObservation::MissingReplica,
        AuthorityObservation::SyncPending,
        AuthorityObservation::Error,
    ];

    fn all_facts() -> impl Iterator<Item = AuthorityRecoveryFacts> {
        OBSERVATIONS.into_iter().flat_map(|observation| {
            [false, true].into_iter().flat_map(move |editor_open| {
                [false, true]
                    .into_iter()
                    .flat_map(move |retries_remaining| {
                        [false, true].into_iter().flat_map(move |rebuild| {
                            [false, true]
                                .into_iter()
                                .map(move |refused| AuthorityRecoveryFacts {
                                    observation,
                                    editor_open,
                                    retries_remaining,
                                    rebuild_after_retry_exhaustion: rebuild,
                                    endpoint_definitively_refused: refused,
                                })
                        })
                    })
            })
        })
    }

    /// The totality property `formal/tla/EditorReplicaStrand.tla` checks, asserted
    /// here over the WHOLE fact space this policy can be asked about (5 x 2^4 = 80
    /// combinations, exhaustive — not a sample).
    ///
    /// `FailClosed` is the only decision an attached document cannot leave on its
    /// own, so it may be selected only while the endpoint has NOT refused. If a
    /// refusal can still reach `FailClosed`, the dead end is back: the attachment
    /// latch is held by an endpoint that will never rebuild the replica, and no
    /// in-binary action makes progress.
    #[test]
    fn a_definitive_refusal_never_selects_the_one_decision_that_cannot_make_progress() {
        for facts in all_facts() {
            if !facts.endpoint_definitively_refused {
                continue;
            }
            let decision = decide_authority_recovery(facts);
            assert_ne!(
                decision,
                AuthorityRecoveryDecision::FailClosed,
                "a proven refusal must never park in the dead end: {facts:?}"
            );
            assert_ne!(
                decision,
                AuthorityRecoveryDecision::RebuildFromPlugin,
                "rebuilding asks the endpoint that just refused: {facts:?}"
            );
        }
    }

    /// The safety half. A refusal is the ONLY thing that may unlock disk for an
    /// attached document; without one, an attached document must never descend.
    /// This is what keeps the fix from becoming a disguised `--force-disk`.
    #[test]
    fn an_attached_document_descends_only_on_a_proven_refusal() {
        for facts in all_facts() {
            if decide_authority_recovery(facts) != AuthorityRecoveryDecision::DescendToDisk {
                continue;
            }
            assert!(
                !facts.editor_open
                    || facts.endpoint_definitively_refused
                    || facts.observation == AuthorityObservation::Detached,
                "disk descended for an attached document with no proof it stopped serving: {facts:?}"
            );
        }
    }

    /// A refusal must not short-circuit the retry budget: a plugin that rejects
    /// while mid-reload still gets every retry it would have had.
    #[test]
    fn a_refusal_is_consulted_only_after_the_retry_budget_is_spent() {
        for observation in [
            AuthorityObservation::MissingReplica,
            AuthorityObservation::SyncPending,
            AuthorityObservation::Error,
        ] {
            assert_eq!(
                decide_authority_recovery(AuthorityRecoveryFacts {
                    observation,
                    editor_open: true,
                    retries_remaining: true,
                    rebuild_after_retry_exhaustion: false,
                    endpoint_definitively_refused: true,
                }),
                AuthorityRecoveryDecision::Retry {
                    request_plugin_refresh: matches!(
                        observation,
                        AuthorityObservation::MissingReplica
                    ),
                },
                "retries outrank a refusal while any remain"
            );
        }
    }

    /// The exact production shape: attached latch, replica gone, endpoint answers
    /// and rejects, retries spent, rebuild already performed. Before the fix this
    /// was `FailClosed` forever.
    #[test]
    fn the_stranded_replica_shape_descends_instead_of_wedging() {
        assert_eq!(
            decide_authority_recovery(AuthorityRecoveryFacts {
                observation: AuthorityObservation::MissingReplica,
                editor_open: true,
                retries_remaining: false,
                rebuild_after_retry_exhaustion: true,
                endpoint_definitively_refused: true,
            }),
            AuthorityRecoveryDecision::DescendToDisk
        );
        // And with no refusal proof it still fails closed, unchanged.
        assert_eq!(
            decide_authority_recovery(AuthorityRecoveryFacts {
                observation: AuthorityObservation::MissingReplica,
                editor_open: true,
                retries_remaining: false,
                rebuild_after_retry_exhaustion: false,
                endpoint_definitively_refused: false,
            }),
            AuthorityRecoveryDecision::FailClosed
        );
    }

    #[test]
    fn current_is_accepted_and_detached_descends() {
        assert_eq!(
            decide(AuthorityObservation::Current, true, true, true),
            AuthorityRecoveryDecision::AcceptCurrent
        );
        assert_eq!(
            decide(AuthorityObservation::Detached, false, true, true),
            AuthorityRecoveryDecision::DescendToDisk
        );
    }

    #[test]
    fn bounded_retries_refresh_only_a_missing_replica() {
        assert_eq!(
            decide(AuthorityObservation::MissingReplica, true, true, false),
            AuthorityRecoveryDecision::Retry {
                request_plugin_refresh: true,
            }
        );
        assert_eq!(
            decide(AuthorityObservation::SyncPending, true, true, false),
            AuthorityRecoveryDecision::Retry {
                request_plugin_refresh: false,
            }
        );
        assert_eq!(
            decide(AuthorityObservation::Error, false, true, false),
            AuthorityRecoveryDecision::Retry {
                request_plugin_refresh: false,
            }
        );
    }

    #[test]
    fn attached_transients_rebuild_or_fail_closed_after_retries() {
        for observation in [
            AuthorityObservation::MissingReplica,
            AuthorityObservation::SyncPending,
        ] {
            assert_eq!(
                decide(observation, true, false, true),
                AuthorityRecoveryDecision::RebuildFromPlugin
            );
            assert_eq!(
                decide(observation, true, false, false),
                AuthorityRecoveryDecision::FailClosed
            );
        }
    }

    #[test]
    fn unavailable_authority_descends_only_after_editor_detaches() {
        for observation in [
            AuthorityObservation::MissingReplica,
            AuthorityObservation::SyncPending,
            AuthorityObservation::Error,
        ] {
            assert_eq!(
                decide(observation, false, false, false),
                AuthorityRecoveryDecision::DescendToDisk
            );
        }
        assert_eq!(
            decide(AuthorityObservation::Error, true, false, false),
            AuthorityRecoveryDecision::FailClosed
        );
    }
}
