//! L1 editor conformance: the bridge half of every scenario in
//! `editors/conformance-scenarios.tsv` (`editors/EDITOR-API.md` section 5.1).
//!
//! Each case is a scripted LSP client. It drives the real `agent-doc
//! editor-lsp --editor <kind>` process over stdio against a real controller
//! in a temporary project, for every bridge kind (`BridgeEditorKind::ALL`).
//! Nothing in the bridge or the controller is mocked; an agent-side peer is a
//! second CRDT replica registered with the same controller.
//!
//! Coverage is typed. The `scenarios!` table below names one disposition per
//! scenario id, and generates one test per scenario (`scenario::<id>`). The
//! manifest test fails when a manifest row has no table entry, when a table
//! entry has no manifest row, or when a row's `bridge_evidence` cell
//! disagrees with its disposition. A disposition is one of:
//!
//! - [`L1::Bridge`]: the case must pass for every kind. Its row cites
//!   `conformance::<id>`.
//! - [`L1::KnownGap`]: the bridge does not meet the scenario yet. The case
//!   still runs and must fail with a [`Violation`]; once it passes, the run
//!   fails until the entry becomes [`L1::Bridge`]. A capability whose scenario
//!   is a known gap cannot graduate.
//! - [`L1::AwaitsMessage`]: the scenario needs a `proposed` `agent-doc/*`
//!   message. The case proves the bridge does not serve it yet, and fails once
//!   `editor-protocol.tsv` marks the message shipped.
//! - [`L1::ClientOnly`]: the bridge has no half; the client's L2 harness
//!   proves it (P3 onward).
#![cfg(unix)]

use agent_doc_document_realtime::editor_contract::{
    BridgeEditorKind, LAZILY_TRANSPORT_RECEIPTS_CAPABILITY, OPERATOR_TEXT_AUTHORITY_CAPABILITY,
    PEER_REPLICA_PULL_CAPABILITY,
};
use agent_doc_reliable_sync_io::liveness::EditorRegistration;
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const SCENARIO_MANIFEST: &str = include_str!("../editors/conformance-scenarios.tsv");
const PARITY_MANIFEST: &str = include_str!("../editors/plugin-parity.tsv");
const PROTOCOL_MANIFEST: &str = include_str!("../editors/editor-protocol.tsv");
/// Columns of `plugin-parity.tsv`: feature, core, jetbrains, vscode, zed, nvim,
/// emacs, vim.
const PARITY_WIDTH: usize = 8;

/// `#integrationtesttargets`: the bridge launches the project controller as
/// production does, so every spawned command opts in with this reason.
const CONTROLLER_LAUNCH_REASON: &str = "editor conformance drives the real bridge, which launches the project controller as production does";

/// How long a scenario waits for one expected effect.
const WAIT: Duration = Duration::from_secs(30);
/// How long a scenario watches for an effect that must not happen.
const QUIET: Duration = Duration::from_millis(1_200);

// ---------------------------------------------------------------------------
// The typed coverage table.
// ---------------------------------------------------------------------------

type Case = fn(&Run) -> Result<()>;

/// What the L1 runner does with one scenario (see the module docs).
#[derive(Clone, Copy)]
enum L1 {
    Bridge(Case),
    // No scenario is a known gap today (EDITOR-API.md section 5.4); the
    // disposition stays for the next one the runner finds.
    #[allow(dead_code)]
    KnownGap {
        case: Case,
        gap: &'static str,
    },
    // Every `agent-doc/*` message shipped in P4 (EDITOR-API.md section 6);
    // the disposition stays for the next proposed message.
    #[allow(dead_code)]
    AwaitsMessage(&'static str),
    ClientOnly(&'static str),
}

macro_rules! scenarios {
    ($($id:ident => $l1:expr,)*) => {
        /// Every scenario the runner knows, named exactly as its manifest row.
        #[allow(non_camel_case_types)]
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        enum Scenario { $($id,)* }

        impl Scenario {
            const ALL: &'static [Scenario] = &[$(Scenario::$id,)*];

            fn id(self) -> &'static str {
                match self { $(Scenario::$id => stringify!($id),)* }
            }

            fn l1(self) -> L1 {
                match self { $(Scenario::$id => $l1,)* }
            }
        }

        /// One test per scenario, so a filter (`scenario::<id>`) runs one.
        mod scenario {
            $(
                #[test]
                fn $id() {
                    super::run_scenario(super::Scenario::$id);
                }
            )*
        }
    };
}

scenarios! {
    attach_bootstrap_from_canonical => L1::Bridge(attach_bootstrap_from_canonical),
    non_session_markdown_noop => L1::Bridge(non_session_markdown_noop),
    concurrent_edits_converge => L1::Bridge(concurrent_edits_converge),
    deleted_text_not_resurrected => L1::Bridge(deleted_text_not_resurrected),
    operator_edit_survives_binary_replacement => L1::Bridge(operator_edit_survives_binary_replacement),
    operator_edit_survives_client_reload => L1::Bridge(operator_edit_survives_client_reload),
    controller_restart_self_heal => L1::Bridge(controller_restart_self_heal),
    queue_claim_markers_roundtrip => L1::Bridge(queue_claim_markers_roundtrip),
    caret_outside_edit_stable => L1::Bridge(caret_outside_edit_stable),
    background_delivery_focus_neutral => L1::Bridge(background_delivery_focus_neutral),
    save_projects_exact_revision => L1::Bridge(save_projects_exact_revision),
    third_party_disk_change_not_adopted => L1::Bridge(third_party_disk_change_not_adopted),
    divergent_history_reregister => L1::Bridge(divergent_history_reregister),
    command_actions_invoke_cli => L1::ClientOnly(
        "Run, Start and Claim are client commands that shell out to the CLI; the bridge serves none of them"
    ),
    session_actions_invoke_cli => L1::ClientOnly(
        "the session actions are client commands that shell out to the CLI; the bridge serves none of them"
    ),
    terminal_attach_outside_tmux => L1::ClientOnly(
        "the terminal command is a client command that shells out to the CLI and opens an editor terminal; the bridge serves none of it"
    ),
    claim_artifact_invokes_cli => L1::ClientOnly(
        "Claim Artifact Session is a client command that shells out to the CLI; the bridge serves none of it"
    ),
    action_menu_invokes_actions => L1::ClientOnly(
        "the action menu is a client picker over the client's own commands; the bridge serves none of it"
    ),
    capabilities_match_parity => L1::Bridge(capabilities_match_parity),
    local_edit_bounded_splice => L1::Bridge(local_edit_bounded_splice),
    split_echo_publishes_nothing => L1::Bridge(split_echo_publishes_nothing),
    operator_edit_with_echo_survives => L1::Bridge(operator_edit_with_echo_survives),
    rapid_row_rewrites_keep_one_row => L1::Bridge(rapid_row_rewrites_keep_one_row),
    utf8_position_encoding => L1::Bridge(utf8_position_encoding),
    queue_view_matches_native => L1::Bridge(queue_view_matches_native),
    queue_tree_glyphs_and_folds => L1::Bridge(queue_tree_glyphs_and_folds),
    tree_status_action => L1::Bridge(tree_status_action),
    persist_current_exact => L1::Bridge(persist_current_exact),
    caret_presence_published => L1::Bridge(caret_presence_published),
    document_state_reports_attachment => L1::Bridge(document_state_reports_attachment),
    liveness_membership_published => L1::Bridge(liveness_membership_published),
    persist_receipt_recorded => L1::Bridge(persist_receipt_recorded),
    visual_tokens_match_native => L1::Bridge(visual_tokens_match_native),
    document_rename_moves_membership => L1::Bridge(document_rename_moves_membership),
    peer_replica_pull_rebuilds => L1::Bridge(peer_replica_pull_rebuilds),
    claim_new_pane_on_cross_session_reject => L1::ClientOnly(
        "cross-session claim recovery is a client prompt over the CLI's reject marker; the bridge serves none of it"
    ),
    nvim_surface_and_notices => L1::ClientOnly(
        "measured layout, session notices and section navigation are the Neovim client's surface over the bridge; the bridge half is the shared derivations"
    ),
}

/// The bridge kinds a scenario runs for. The bridge half is the same code for
/// every kind, so every scenario runs for all of them; only the client
/// profile (`clientInfo`, offered encodings) differs.
fn kinds_for(_scenario: Scenario) -> &'static [BridgeEditorKind] {
    &BridgeEditorKind::ALL
}

// ---------------------------------------------------------------------------
// Manifests, typed.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Requirement {
    Required,
    Optional,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Evidence {
    None,
    /// `conformance::<case>`: this runner.
    Conformance(&'static str),
    /// Another source the editor contract test resolves (unit tests).
    Other,
}

#[derive(Debug, Clone, Copy)]
struct ScenarioRow {
    id: &'static str,
    requirement: Requirement,
    capability: Option<&'static str>,
    bridge_evidence: Evidence,
}

fn manifest_lines(manifest: &'static str, width: usize) -> Vec<Vec<&'static str>> {
    manifest
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            let cells = line.split('\t').collect::<Vec<_>>();
            assert_eq!(cells.len(), width, "invalid manifest row: {line}");
            cells
        })
        .collect()
}

fn scenario_rows() -> Vec<ScenarioRow> {
    manifest_lines(SCENARIO_MANIFEST, 6)
        .into_iter()
        .map(|cells| ScenarioRow {
            id: cells[0],
            requirement: match cells[1] {
                "required" => Requirement::Required,
                "optional" => Requirement::Optional,
                other => panic!("scenario {} has requirement {other}", cells[0]),
            },
            capability: (cells[2] != "-").then_some(cells[2]),
            bridge_evidence: match cells[4] {
                "-" => Evidence::None,
                cell => match cell.split_once("::") {
                    Some(("conformance", case)) => Evidence::Conformance(case),
                    Some(_) => Evidence::Other,
                    None => panic!("scenario {} cites malformed evidence {cell}", cells[0]),
                },
            },
        })
        .collect()
}

/// `plugin-parity.tsv` cells of one bridge kind's column: `feature -> state`.
/// Every bridge kind has a column; a kind without one would have every
/// capability staged.
fn parity_column(kind: BridgeEditorKind) -> BTreeMap<&'static str, &'static str> {
    let header = PARITY_MANIFEST
        .lines()
        .find(|line| line.starts_with("# feature\t"))
        .expect("plugin-parity.tsv names its columns");
    let column = header
        .trim_start_matches("# ")
        .split('\t')
        .position(|name| name == kind.as_str());
    manifest_lines(PARITY_MANIFEST, PARITY_WIDTH)
        .into_iter()
        .map(|cells| (cells[0], column.map_or("staged", |index| cells[index])))
        .collect()
}

/// The capabilities a kind must advertise: its `supported` and
/// `conditional` parity cells, in manifest order.
fn selected_capabilities(kind: BridgeEditorKind) -> Vec<&'static str> {
    let column = parity_column(kind);
    manifest_lines(PARITY_MANIFEST, PARITY_WIDTH)
        .into_iter()
        .map(|cells| cells[0])
        .filter(|feature| matches!(column[feature], "supported" | "conditional"))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MessageStatus {
    Shipped,
    Proposed,
}

fn protocol_status(message: &str) -> Option<MessageStatus> {
    manifest_lines(PROTOCOL_MANIFEST, 6)
        .into_iter()
        .find(|cells| cells[0] == message)
        .map(|cells| match cells[4] {
            "shipped" => MessageStatus::Shipped,
            "proposed" => MessageStatus::Proposed,
            other => panic!("{message} has protocol status {other}"),
        })
}

// ---------------------------------------------------------------------------
// The runner.
// ---------------------------------------------------------------------------

/// A scenario expectation the bridge did not meet: a conformance failure, as
/// opposed to a harness error (spawn, I/O, setup). [`L1::KnownGap`] accepts
/// only this.
#[derive(Debug)]
struct Violation(String);

impl std::fmt::Display for Violation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Violation {}

/// Fail the scenario with a [`Violation`] unless `$cond` holds.
macro_rules! expect {
    ($cond:expr, $($message:tt)+) => {
        if !$cond {
            return Err(anyhow::Error::new(Violation(format!($($message)+))));
        }
    };
}

fn violation(message: String) -> anyhow::Error {
    anyhow::Error::new(Violation(message))
}

/// One scenario for one bridge kind.
struct Run {
    scenario: Scenario,
    kind: BridgeEditorKind,
}

fn row_for(scenario: Scenario) -> ScenarioRow {
    scenario_rows()
        .into_iter()
        .find(|row| row.id == scenario.id())
        .unwrap_or_else(|| {
            panic!(
                "runner case {} names no row of editors/conformance-scenarios.tsv",
                scenario.id()
            )
        })
}

fn run_scenario(scenario: Scenario) {
    let row = row_for(scenario);
    check_row_disposition(scenario, &row);
    let outcome = |kind: BridgeEditorKind, case: Case| {
        std::thread::Builder::new()
            .name(format!("{}-{kind}", scenario.id()))
            .spawn(move || {
                let run = Run { scenario, kind };
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| case(&run)))
            })
            .unwrap()
    };
    let cases = match scenario.l1() {
        L1::ClientOnly(why) => {
            eprintln!(
                "[conformance] {}: L1 skipped (client only: {why}); the client's L2 harness covers it",
                scenario.id()
            );
            return;
        }
        L1::AwaitsMessage(_) => awaits_message as Case,
        L1::Bridge(case) | L1::KnownGap { case, .. } => case,
    };
    let handles = kinds_for(scenario)
        .iter()
        .map(|&kind| (kind, outcome(kind, cases)))
        .collect::<Vec<_>>();
    let mut failures = Vec::new();
    for (kind, handle) in handles {
        let result = match handle.join().expect("scenario thread") {
            Ok(result) => result,
            Err(panic) => Err(anyhow!(
                "panicked: {}",
                panic
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| panic.downcast_ref::<&str>().copied())
                    .unwrap_or("<non-string panic>")
            )),
        };
        match (scenario.l1(), result) {
            (L1::KnownGap { gap, .. }, Ok(())) => failures.push(format!(
                "{kind}: known gap `{gap}` now passes; make {} an L1::Bridge case and cite conformance::{} in the manifest",
                scenario.id(),
                scenario.id()
            )),
            (L1::KnownGap { gap, .. }, Err(error)) if error.is::<Violation>() => {
                eprintln!(
                    "[conformance] {} {kind}: known gap `{gap}` still fails as expected: {error:#}",
                    scenario.id()
                );
            }
            (_, Ok(())) => {
                eprintln!("[conformance] {} {kind}: pass", scenario.id());
            }
            (_, Err(error)) => failures.push(format!("{kind}: {error:#}")),
        }
    }
    assert!(
        failures.is_empty(),
        "scenario {} ({:?}) failed:\n{}",
        scenario.id(),
        row.requirement,
        failures.join("\n")
    );
}

/// A row's `bridge_evidence` cell must state its disposition: a passing
/// bridge case cites itself, and nothing else cites this runner.
fn check_row_disposition(scenario: Scenario, row: &ScenarioRow) {
    match (scenario.l1(), row.bridge_evidence) {
        (L1::Bridge(_), Evidence::Conformance(case)) => assert_eq!(
            case,
            scenario.id(),
            "scenario {} must cite its own runner case",
            scenario.id()
        ),
        (L1::Bridge(_), _) => panic!(
            "scenario {} passes at L1; its bridge_evidence must be conformance::{}",
            scenario.id(),
            scenario.id()
        ),
        (_, Evidence::Conformance(_)) => panic!(
            "scenario {} has no passing L1 case, so its bridge_evidence must not cite this runner",
            scenario.id()
        ),
        _ => {}
    }
    if let L1::AwaitsMessage(message) = scenario.l1() {
        assert_eq!(
            protocol_status(message),
            Some(MessageStatus::Proposed),
            "scenario {} awaits {message}, which editor-protocol.tsv no longer lists as proposed; write its L1 case",
            scenario.id()
        );
    }
}

/// Every manifest row has exactly one runner disposition, and every runner
/// disposition has exactly one manifest row.
#[test]
fn every_scenario_row_has_one_l1_disposition() {
    let rows = scenario_rows();
    let known = Scenario::ALL
        .iter()
        .map(|scenario| scenario.id())
        .collect::<BTreeSet<_>>();
    let listed = rows.iter().map(|row| row.id).collect::<BTreeSet<_>>();
    let uncovered = listed.difference(&known).collect::<Vec<_>>();
    assert!(
        uncovered.is_empty(),
        "conformance-scenarios.tsv rows with no L1 runner case: {uncovered:?}"
    );
    let orphaned = known.difference(&listed).collect::<Vec<_>>();
    assert!(
        orphaned.is_empty(),
        "L1 runner cases naming no conformance-scenarios.tsv row: {orphaned:?}"
    );
    assert_eq!(rows.len(), listed.len(), "duplicate scenario rows");
    for &scenario in Scenario::ALL {
        check_row_disposition(scenario, &row_for(scenario));
        assert!(
            !kinds_for(scenario).is_empty(),
            "{} runs for no kind",
            scenario.id()
        );
    }
    // A required scenario never waits for a proposed message: it is met, a
    // named known gap, or (with no bridge half) proven by the client at L2.
    for row in rows {
        let scenario = *Scenario::ALL
            .iter()
            .find(|scenario| scenario.id() == row.id)
            .unwrap();
        if row.requirement == Requirement::Required {
            assert!(
                !matches!(scenario.l1(), L1::AwaitsMessage(_)),
                "required scenario {} cannot wait for a proposed message",
                row.id
            );
        }
    }
}

/// A bridge kind advertises a capability (its `plugin-parity.tsv` cell is
/// `supported` or `conditional`) only when every scenario that proves the
/// capability passes at L1 for that kind. The advertised list itself is the
/// kind's column; scenario `capabilities_match_parity` checks the wire.
#[test]
fn bridge_capabilities_graduate_only_with_passing_scenarios() {
    let rows = scenario_rows();
    for kind in BridgeEditorKind::ALL {
        let selected = selected_capabilities(kind);
        assert_eq!(
            kind.capabilities(),
            selected.as_slice(),
            "{kind} must advertise exactly its plugin-parity.tsv column",
        );
        for capability in selected {
            let proving = rows
                .iter()
                .filter(|row| row.capability == Some(capability))
                .collect::<Vec<_>>();
            assert!(
                !proving.is_empty(),
                "{kind} advertises {capability}, which no conformance scenario proves"
            );
            for row in proving {
                let scenario = *Scenario::ALL
                    .iter()
                    .find(|scenario| scenario.id() == row.id)
                    .unwrap();
                assert!(
                    matches!(scenario.l1(), L1::Bridge(_)) && kinds_for(scenario).contains(&kind),
                    "{kind} advertises {capability}, but scenario {} does not pass at L1 for it",
                    row.id
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The temporary project and its controller.
// ---------------------------------------------------------------------------

/// One private tmux server for this test process. The `-L` name is what
/// `AGENT_DOC_TMUX_SOCKET` selects. The handle is forgotten so its sentinel
/// kills the server when the process exits, not at the end of one test.
fn conformance_tmux_socket() -> &'static str {
    static SOCKET: OnceLock<String> = OnceLock::new();
    SOCKET.get_or_init(|| {
        let tmux = agent_doc_tmux_io::isolated_test_tmux("edconf");
        let name = tmux
            .socket_path()
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("edconf")
            .to_string();
        std::mem::forget(tmux);
        name
    })
}

fn isolate_tmux(command: &mut Command) {
    command.env_remove("TMUX");
    command.env_remove("TMUX_PANE");
    command.env("AGENT_DOC_TMUX_SOCKET", conformance_tmux_socket());
}

fn agent_doc_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_agent-doc"));
    command.env(
        agent_doc_controller_io::project_controller::TEST_CONTROLLER_LAUNCH_REASON_ENV,
        CONTROLLER_LAUNCH_REASON,
    );
    isolate_tmux(&mut command);
    command
}

/// A git project holding session documents, with its own controller.
struct Project {
    _temp: tempfile::TempDir,
    root: PathBuf,
}

impl Project {
    /// `docs` are `(name, body)`. Every name is opted in through
    /// `[documents] include`, so only the bridge's mode gate decides which
    /// buffer enters agent-doc mode.
    fn new(docs: &[(&str, &str)]) -> Result<Self> {
        Self::with_controller_env(docs, &[])
    }

    /// [`Self::new`], starting the controller with `env`.
    fn with_controller_env(docs: &[(&str, &str)], env: &[(&str, &str)]) -> Result<Self> {
        let temp = tempfile::Builder::new().prefix("conf-").tempdir()?;
        let root = temp.path().canonicalize()?;
        let git = |args: &[&str]| -> Result<()> {
            let status = Command::new("git")
                .current_dir(&root)
                .args(args)
                .stdout(Stdio::null())
                .status()?;
            anyhow::ensure!(status.success(), "git {args:?} failed");
            Ok(())
        };
        git(&["init", "-q", "--initial-branch=main"])?;
        git(&["config", "user.email", "conformance@example.com"])?;
        git(&["config", "user.name", "Conformance"])?;
        for (name, body) in docs {
            std::fs::write(root.join(name), body)?;
        }
        std::fs::create_dir_all(root.join(".agent-doc/logs"))?;
        std::fs::create_dir_all(root.join(".agent-doc/snapshots"))?;
        let include = docs
            .iter()
            .map(|(name, _)| format!("\"{name}\""))
            .collect::<Vec<_>>()
            .join(", ");
        std::fs::write(
            root.join(".agent-doc/config.toml"),
            format!("[documents]\ninclude = [{include}]\n"),
        )?;
        git(&["add", "-A"])?;
        git(&["commit", "-q", "-m", "seed"])?;
        let project = Self { _temp: temp, root };
        project.ensure_controller_with(env)?;
        Ok(project)
    }

    fn ensure_controller(&self) -> Result<()> {
        self.ensure_controller_with(&[])
    }

    fn ensure_controller_with(&self, env: &[(&str, &str)]) -> Result<()> {
        let output = agent_doc_command()
            .envs(env.iter().copied())
            .args(["controller", "status", "--project-root"])
            .arg(&self.root)
            .arg("--ensure")
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "controller did not start: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    fn controller_pid(&self) -> Result<u32> {
        let output = agent_doc_command()
            .args(["controller", "status", "--project-root"])
            .arg(&self.root)
            .output()?;
        let status: Value = serde_json::from_slice(&output.stdout)
            .with_context(|| String::from_utf8_lossy(&output.stdout).to_string())?;
        status["pid"]
            .as_u64()
            .and_then(|pid| u32::try_from(pid).ok())
            .ok_or_else(|| anyhow!("controller status names no pid: {status}"))
    }

    fn file(&self, name: &str) -> PathBuf {
        self.root.join(name)
    }

    fn uri(&self, name: &str) -> String {
        format!("file://{}", self.file(name).display())
    }

    fn ops_log(&self) -> String {
        std::fs::read_to_string(self.root.join(".agent-doc/logs/ops.log")).unwrap_or_default()
    }

    fn controller_text(&self, name: &str) -> Result<String> {
        let data = agent_doc_controller_io::project_controller::request_crdt_current_text_for_test(
            &self.root,
            &self.file(name),
            "editor-conformance",
        )?;
        anyhow::ensure!(
            data["status"].as_str() == Some("current"),
            "controller serves no current cut: {data}"
        );
        data["text"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| anyhow!("current cut omits text: {data}"))
    }

    /// The live editor registrations of `name` on the controller's
    /// reliable-sync liveness plane (`EDITOR-API.md` section 3.8).
    fn plane_registrations(&self, name: &str) -> Result<Vec<EditorRegistration>> {
        let document_hash = agent_doc_hash::document_id_for_path(&self.file(name));
        Ok(
            agent_doc_controller_io::project_controller::reliable_sync_status(&self.root)?
                .registrations
                .into_iter()
                .filter(|registration| registration.document_hash == document_hash)
                .collect(),
        )
    }

    /// Wait until the plane's registrations of `name` satisfy `done`.
    fn wait_plane(
        &self,
        name: &str,
        why: &str,
        done: impl Fn(&[EditorRegistration]) -> bool,
    ) -> Result<Vec<EditorRegistration>> {
        let deadline = Instant::now() + WAIT;
        loop {
            let live = self.plane_registrations(name)?;
            if done(&live) {
                return Ok(live);
            }
            if Instant::now() >= deadline {
                return Err(violation(format!("{why}; the plane holds {live:?}")));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn history_compactions(&self) -> usize {
        self.ops_log()
            .matches("crdt_history_auto_compacted")
            .count()
    }

    /// Wait until the controller's text of a document contains `needle`.
    fn controller_shows(&self, name: &str, needle: &str) -> Result<()> {
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if self
                .controller_text(name)
                .is_ok_and(|text| text.contains(needle))
            {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err(violation(format!(
            "controller text of {name} never contained {needle:?}"
        )))
    }

    /// Wait until the controller's canonical text is `expected`.
    fn converges_to(&self, name: &str, expected: &str) -> Result<()> {
        let deadline = Instant::now() + WAIT;
        let mut last = None;
        while Instant::now() < deadline {
            match self.controller_text(name) {
                Ok(text) if text == expected => return Ok(()),
                other => last = Some(other.map_err(|error| format!("{error:#}"))),
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err(violation(format!(
            "controller text of {name} never became {expected:?}; last {last:?}"
        )))
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = agent_doc_command()
            .args(["controller", "shutdown", "--project-root"])
            .arg(&self.root)
            .output();
    }
}

// ---------------------------------------------------------------------------
// The scripted LSP client.
// ---------------------------------------------------------------------------

/// The real bridge process and its framed stdio.
struct BridgeProcess {
    child: Child,
    stdin: Option<ChildStdin>,
    frames: Receiver<Value>,
    /// Frames read while waiting for another one.
    backlog: VecDeque<Value>,
    stderr: Arc<Mutex<Vec<String>>>,
    next_id: u64,
}

impl BridgeProcess {
    fn spawn(
        binary: &Path,
        kind: BridgeEditorKind,
        cwd: &Path,
        env: &[(&str, &Path)],
    ) -> Result<Self> {
        let mut command = Command::new(binary);
        command
            .args(["editor-lsp", "--editor", kind.as_str()])
            .current_dir(cwd)
            .env(
                agent_doc_controller_io::project_controller::TEST_CONTROLLER_LAUNCH_REASON_ENV,
                CONTROLLER_LAUNCH_REASON,
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in env {
            command.env(key, value);
        }
        let mut child = command.spawn().context("spawn agent-doc editor-lsp")?;
        let stdin = child.stdin.take();
        let mut stdout = BufReader::new(child.stdout.take().context("bridge stdout")?);
        let (frames_tx, frames) = mpsc::channel();
        std::thread::spawn(move || {
            while let Some(frame) = read_lsp_frame(&mut stdout) {
                if frames_tx.send(frame).is_err() {
                    break;
                }
            }
        });
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let lines = stderr.clone();
        let reader = BufReader::new(child.stderr.take().context("bridge stderr")?);
        let label = format!("[{kind}-bridge]");
        std::thread::spawn(move || {
            for line in reader.lines().map_while(Result::ok) {
                eprintln!("{label} {line}");
                lines.lock().unwrap().push(line);
            }
        });
        Ok(Self {
            child,
            stdin,
            frames,
            backlog: VecDeque::new(),
            stderr,
            next_id: 1,
        })
    }

    fn send(&mut self, message: &Value) -> Result<()> {
        let body = serde_json::to_vec(message)?;
        let stdin = self.stdin.as_mut().context("bridge stdin is closed")?;
        write!(stdin, "Content-Length: {}\r\n\r\n", body.len())?;
        stdin.write_all(&body)?;
        stdin.flush()?;
        Ok(())
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        self.send(&json!({ "jsonrpc": "2.0", "method": method, "params": params }))
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))?;
        self.wait_for(WAIT, |frame| {
            frame["id"] == id && frame.get("method").is_none()
        })
        .ok_or_else(|| anyhow!("the bridge never answered {method} #{id}"))
    }

    fn respond(&mut self, id: &Value, result: Value) -> Result<()> {
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "result": result }))
    }

    fn wait_for(&mut self, wait: Duration, matches: impl Fn(&Value) -> bool) -> Option<Value> {
        if let Some(index) = self.backlog.iter().position(&matches) {
            return self.backlog.remove(index);
        }
        let deadline = Instant::now() + wait;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match self.frames.recv_timeout(left) {
                Ok(frame) if matches(&frame) => return Some(frame),
                Ok(frame) => self.backlog.push_back(frame),
                Err(_) => break,
            }
        }
        None
    }

    /// Every frame the bridge sent on its own (requests and notifications),
    /// as of now.
    fn unsolicited(&mut self) -> Vec<Value> {
        while let Ok(frame) = self.frames.try_recv() {
            self.backlog.push_back(frame);
        }
        self.backlog
            .iter()
            .filter(|frame| frame.get("method").is_some())
            .cloned()
            .collect()
    }

    fn stderr_line(&self, needle: &str, wait: Duration) -> Option<String> {
        let deadline = Instant::now() + wait;
        loop {
            if let Some(line) = self
                .stderr
                .lock()
                .unwrap()
                .iter()
                .find(|line| line.contains(needle))
            {
                return Some(line.clone());
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    /// End the bridge without `shutdown`, `exit` or any `didClose`, as a
    /// crashed client's bridge ends.
    fn kill(mut self) -> Result<()> {
        self.child.kill()?;
        self.child.wait()?;
        Ok(())
    }

    fn shutdown(mut self) -> Result<()> {
        self.request("shutdown", Value::Null)?;
        self.notify("exit", Value::Null)?;
        drop(self.stdin.take());
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait()? {
                anyhow::ensure!(status.success(), "bridge exited with {status:?}");
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        bail!("the bridge did not exit after `exit`")
    }
}

impl Drop for BridgeProcess {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn read_lsp_frame(stdout: &mut impl BufRead) -> Option<Value> {
    let mut length = None;
    loop {
        let mut line = String::new();
        if stdout.read_line(&mut line).ok()? == 0 {
            return None;
        }
        if line.trim().is_empty() {
            break;
        }
        if let Some(value) = line.trim().strip_prefix("Content-Length:") {
            length = value.trim().parse::<usize>().ok();
        }
    }
    let mut body = vec![0; length?];
    stdout.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

/// LSP position units (`positionEncoding`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Encoding {
    Utf8,
    Utf16,
    Utf32,
}

impl Encoding {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "utf-8" => Some(Self::Utf8),
            "utf-16" => Some(Self::Utf16),
            "utf-32" => Some(Self::Utf32),
            _ => None,
        }
    }

    fn units(self, c: char) -> usize {
        match self {
            Self::Utf8 => c.len_utf8(),
            Self::Utf16 => c.len_utf16(),
            Self::Utf32 => 1,
        }
    }
}

/// `(line, character)` of a code-point offset, counted in `encoding`.
fn position_of(text: &str, offset: usize, encoding: Encoding) -> Value {
    let (mut line, mut character) = (0, 0);
    for c in text.chars().take(offset) {
        if c == '\n' {
            line += 1;
            character = 0;
        } else {
            character += encoding.units(c);
        }
    }
    json!({ "line": line, "character": character })
}

/// The code-point offset of an LSP position, counted in `encoding`.
fn offset_of(text: &str, position: &Value, encoding: Encoding) -> Result<usize> {
    let line = position["line"].as_u64().context("position line")? as usize;
    let character = position["character"]
        .as_u64()
        .context("position character")? as usize;
    let mut offset = 0;
    let mut chars = text.chars().peekable();
    for _ in 0..line {
        loop {
            let c = chars
                .next()
                .ok_or_else(|| violation(format!("line {line} is past the end of the buffer")))?;
            offset += 1;
            if c == '\n' {
                break;
            }
        }
    }
    let mut units = 0;
    while units < character {
        match chars.next() {
            Some('\n') | None => {
                return Err(violation(format!(
                    "character {character} is past the end of line {line}"
                )));
            }
            Some(c) => {
                units += encoding.units(c);
                offset += 1;
            }
        }
    }
    if units != character {
        return Err(violation(format!(
            "character {character} of line {line} splits a code point"
        )));
    }
    Ok(offset)
}

fn char_offset(text: &str, needle: &str) -> usize {
    let byte = text
        .find(needle)
        .unwrap_or_else(|| panic!("{needle:?} is not in {text:?}"));
    text[..byte].chars().count()
}

/// The whole line (with its newline) holding `needle`.
fn line_containing(text: &str, needle: &str) -> String {
    text.split_inclusive('\n')
        .find(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("no line holds {needle:?} in {text:?}"))
        .to_string()
}

fn splice_chars(text: &str, start: usize, end: usize, insert: &str) -> String {
    let mut chars = text.chars();
    let head = chars.by_ref().take(start).collect::<String>();
    let tail = chars.skip(end - start).collect::<String>();
    format!("{head}{insert}{tail}")
}

/// What the editor offers in `initialize`.
#[derive(Debug, Clone)]
struct ClientProfile {
    name: &'static str,
    version: &'static str,
    position_encodings: Vec<&'static str>,
    document_changes: bool,
    /// Offers the bridge-to-editor `agent-doc/*` messages
    /// (`agent-doc/persistCurrent`, `agent-doc/documentState`), as the
    /// Neovim client does. The typical profile offers none, as Zed's.
    agent_doc_extensions: bool,
    /// How the client reports reloading another program's write into an
    /// unmodified buffer. Zed 1.31 reloads it silently and sends the result
    /// as a `didChange`; the Vim client and eglot report a reopen
    /// (`didClose`, `didOpen`), as Neovim does.
    reload: ClientReload,
}

/// How a client reports a reload from disk (`editors/EDITOR-API.md` 3.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClientReload {
    /// One `didChange` that takes the buffer to the disk bytes, as Zed's.
    Change,
    /// `didClose`, then `didOpen` with the disk bytes.
    Reopen,
}

impl ClientProfile {
    /// The `clientInfo` and encodings each editor's own client sends.
    fn typical(kind: BridgeEditorKind) -> Self {
        let (name, position_encodings) = match kind {
            BridgeEditorKind::Zed => ("Zed", vec!["utf-16"]),
            BridgeEditorKind::Nvim => ("Neovim", vec!["utf-8", "utf-16", "utf-32"]),
            BridgeEditorKind::Vim => ("Vim", vec!["utf-8", "utf-16"]),
            BridgeEditorKind::Emacs => ("Eglot", vec!["utf-32", "utf-8", "utf-16"]),
        };
        Self {
            name,
            version: "0.0.0-conformance",
            position_encodings,
            // One profile applies only unversioned `changes`, so the matrix
            // covers both workspace-edit shapes.
            document_changes: kind != BridgeEditorKind::Vim,
            agent_doc_extensions: false,
            reload: if kind == BridgeEditorKind::Zed {
                ClientReload::Change
            } else {
                ClientReload::Reopen
            },
        }
    }

    /// The typical profile, offering the bridge-to-editor `agent-doc/*`
    /// messages.
    fn with_extensions(kind: BridgeEditorKind) -> Self {
        Self {
            agent_doc_extensions: true,
            ..Self::typical(kind)
        }
    }
}

struct Buffer {
    text: String,
    version: i64,
}

/// One `workspace/applyEdit` the bridge sent.
#[derive(Debug)]
struct Delivery {
    id: Value,
    uri: String,
    /// The `VersionedTextDocumentIdentifier` version, for `documentChanges`.
    version: Option<i64>,
    edits: Vec<Value>,
}

/// A text edit of a delivery, resolved against the buffer it names.
#[derive(Debug, Clone)]
struct ResolvedEdit {
    start: usize,
    end: usize,
    new_text: String,
}

/// A scripted editor: an LSP client that keeps a buffer per open document,
/// sends each local edit as one ranged `didChange`, and applies or refuses
/// deliveries as a real client does.
struct Editor {
    bridge: BridgeProcess,
    encoding: Encoding,
    buffers: BTreeMap<String, Buffer>,
    reload: ClientReload,
}

impl Editor {
    fn start(run: &Run, project: &Project) -> Result<Self> {
        Self::start_with(
            run,
            project,
            Path::new(env!("CARGO_BIN_EXE_agent-doc")),
            &[],
            ClientProfile::typical(run.kind),
        )
    }

    fn start_with(
        run: &Run,
        project: &Project,
        binary: &Path,
        env: &[(&str, &Path)],
        profile: ClientProfile,
    ) -> Result<Self> {
        let mut bridge = BridgeProcess::spawn(binary, run.kind, &project.root, env)?;
        let initialized = bridge.request(
            "initialize",
            json!({
                "processId": std::process::id(),
                "clientInfo": { "name": profile.name, "version": profile.version },
                "rootUri": format!("file://{}", project.root.display()),
                "capabilities": {
                    "general": { "positionEncodings": profile.position_encodings },
                    "workspace": {
                        "applyEdit": true,
                        "workspaceEdit": { "documentChanges": profile.document_changes }
                    },
                    "textDocument": {
                        "synchronization": { "didSave": true, "dynamicRegistration": false }
                    },
                    "experimental": {
                        "agentDoc": {
                            "persistCurrent": profile.agent_doc_extensions,
                            "documentState": profile.agent_doc_extensions
                        }
                    }
                }
            }),
        )?;
        let capabilities = &initialized["result"]["capabilities"];
        expect!(
            capabilities["textDocumentSync"]["change"] == 2,
            "the bridge must advertise incremental sync: {initialized}"
        );
        let encoding = capabilities["positionEncoding"]
            .as_str()
            .and_then(Encoding::parse)
            .ok_or_else(|| violation(format!("no positionEncoding in {initialized}")))?;
        let offered = profile
            .position_encodings
            .iter()
            .filter_map(|value| Encoding::parse(value))
            .collect::<Vec<_>>();
        expect!(
            offered.contains(&encoding) || encoding == Encoding::Utf16,
            "the bridge chose {encoding:?}, which the client did not offer"
        );
        bridge.notify("initialized", json!({}))?;
        Ok(Self {
            bridge,
            encoding,
            buffers: BTreeMap::new(),
            reload: profile.reload,
        })
    }

    fn open(&mut self, uri: &str, text: &str) -> Result<()> {
        self.buffers.insert(
            uri.to_string(),
            Buffer {
                text: text.to_string(),
                version: 1,
            },
        );
        self.bridge.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": { "uri": uri, "languageId": "markdown", "version": 1, "text": text }
            }),
        )
    }

    fn close(&mut self, uri: &str) -> Result<()> {
        self.buffers.remove(uri);
        self.bridge.notify(
            "textDocument/didClose",
            json!({ "textDocument": { "uri": uri } }),
        )
    }

    fn text(&self, uri: &str) -> &str {
        &self.buffers[uri].text
    }

    /// Type: replace code points `start..end` with `insert`, as one ranged
    /// content change.
    fn splice(&mut self, uri: &str, start: usize, end: usize, insert: &str) -> Result<()> {
        let encoding = self.encoding;
        let buffer = self.buffers.get_mut(uri).context("buffer is not open")?;
        let range = json!({
            "start": position_of(&buffer.text, start, encoding),
            "end": position_of(&buffer.text, end, encoding),
        });
        buffer.text = splice_chars(&buffer.text, start, end, insert);
        buffer.version += 1;
        let version = buffer.version;
        self.bridge.notify(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": uri, "version": version },
                "contentChanges": [{ "range": range, "text": insert }]
            }),
        )
    }

    /// Type `insert` right before the first `anchor`.
    fn type_before(&mut self, uri: &str, anchor: &str, insert: &str) -> Result<()> {
        let at = char_offset(self.text(uri), anchor);
        self.splice(uri, at, at, insert)
    }

    /// Type `insert` right after the first `anchor`.
    fn type_after(&mut self, uri: &str, anchor: &str, insert: &str) -> Result<()> {
        let at = char_offset(self.text(uri), anchor) + anchor.chars().count();
        self.splice(uri, at, at, insert)
    }

    /// Delete the first `needle`.
    fn delete(&mut self, uri: &str, needle: &str) -> Result<()> {
        let at = char_offset(self.text(uri), needle);
        self.splice(uri, at, at + needle.chars().count(), "")
    }

    /// Write the buffer to disk and send `didSave` with its text.
    fn save(&mut self, uri: &str, file: &Path) -> Result<()> {
        std::fs::write(file, self.text(uri))?;
        let text = self.text(uri).to_string();
        self.did_save(uri, &text)
    }

    fn did_save(&mut self, uri: &str, text: &str) -> Result<()> {
        self.bridge.notify(
            "textDocument/didSave",
            json!({ "textDocument": { "uri": uri }, "text": text }),
        )
    }

    /// Reload an unmodified buffer from the disk bytes `disk`, as the client
    /// does when another program writes the file. Zed sends the reload as one
    /// `didChange` of its diff hunks (here: delete the old middle, insert the
    /// new one); the other clients report a reopen.
    fn reload_from_disk(&mut self, uri: &str, disk: &str) -> Result<()> {
        match self.reload {
            ClientReload::Reopen => {
                self.close(uri)?;
                self.open(uri, disk)
            }
            ClientReload::Change => {
                let old = self.text(uri).chars().collect::<Vec<_>>();
                let new = disk.chars().collect::<Vec<_>>();
                let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
                let suffix = old[prefix..]
                    .iter()
                    .rev()
                    .zip(new[prefix..].iter().rev())
                    .take_while(|(a, b)| a == b)
                    .count();
                let inserted = new[prefix..new.len() - suffix].iter().collect::<String>();
                self.batch(
                    uri,
                    &[
                        (prefix, old.len() - suffix, ""),
                        (prefix, prefix, &inserted),
                    ],
                )?;
                expect!(
                    self.text(uri) == disk,
                    "the scripted reload must show the disk bytes: {:?}",
                    self.text(uri)
                );
                Ok(())
            }
        }
    }

    /// A request round trip: every message sent before it has been handled.
    fn barrier(&mut self, uri: &str) -> Result<()> {
        self.bridge
            .request(
                "textDocument/foldingRange",
                json!({ "textDocument": { "uri": uri } }),
            )
            .map(drop)
    }

    fn next_delivery(&mut self) -> Result<Delivery> {
        let frame = self
            .bridge
            .wait_for(WAIT, |frame| frame["method"] == "workspace/applyEdit")
            .ok_or_else(|| violation("the bridge sent no workspace/applyEdit".to_string()))?;
        parse_delivery(&frame)
    }

    /// Fail if the bridge sends any `workspace/applyEdit` for a while.
    fn no_delivery(&mut self, why: &str) -> Result<()> {
        if let Some(frame) = self
            .bridge
            .wait_for(QUIET, |frame| frame["method"] == "workspace/applyEdit")
        {
            return Err(violation(format!("{why}, but the bridge sent {frame}")));
        }
        Ok(())
    }

    /// Resolve a delivery's edits against the buffer it names.
    fn resolve(&self, delivery: &Delivery) -> Result<Vec<ResolvedEdit>> {
        let buffer = self
            .buffers
            .get(&delivery.uri)
            .ok_or_else(|| violation(format!("delivery to unopened {}", delivery.uri)))?;
        let mut edits = delivery
            .edits
            .iter()
            .map(|edit| {
                Ok(ResolvedEdit {
                    start: offset_of(&buffer.text, &edit["range"]["start"], self.encoding)?,
                    end: offset_of(&buffer.text, &edit["range"]["end"], self.encoding)?,
                    new_text: edit["newText"]
                        .as_str()
                        .context("edit newText")?
                        .to_string(),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        edits.sort_by_key(|edit| std::cmp::Reverse(edit.start));
        Ok(edits)
    }

    /// Answer a delivery as a real client does: refuse it when it names a
    /// version the buffer has moved past; otherwise apply it as one step,
    /// answer `applied: true`, and send the resulting `didChange` (the echo).
    /// Returns whether it was applied.
    fn answer(&mut self, delivery: &Delivery) -> Result<bool> {
        let current = self.buffers[&delivery.uri].version;
        if delivery.version.is_some_and(|version| version != current) {
            self.bridge
                .respond(&delivery.id, json!({ "applied": false }))?;
            return Ok(false);
        }
        let edits = self.resolve(delivery)?;
        let encoding = self.encoding;
        let buffer = self.buffers.get_mut(&delivery.uri).unwrap();
        let mut changes = Vec::new();
        // Descending starts: each later edit's positions are unaffected.
        for edit in &edits {
            changes.push(json!({
                "range": {
                    "start": position_of(&buffer.text, edit.start, encoding),
                    "end": position_of(&buffer.text, edit.end, encoding),
                },
                "text": edit.new_text,
            }));
            buffer.text = splice_chars(&buffer.text, edit.start, edit.end, &edit.new_text);
        }
        buffer.version += 1;
        let version = buffer.version;
        self.bridge
            .respond(&delivery.id, json!({ "applied": true }))?;
        self.bridge.notify(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": delivery.uri, "version": version },
                "contentChanges": changes
            }),
        )?;
        Ok(true)
    }

    /// Accept a one-edit delivery without applying it yet: answer `applied:
    /// true` and return its edit, so the caller can report the echo in its
    /// own content changes ([`Self::batch`]).
    fn accept(&mut self, delivery: &Delivery) -> Result<ResolvedEdit> {
        let current = self.buffers[&delivery.uri].version;
        expect!(
            delivery.version.is_none_or(|version| version == current),
            "the delivery names version {:?}, but the buffer is at {current}",
            delivery.version
        );
        let mut edits = self.resolve(delivery)?;
        expect!(
            edits.len() == 1,
            "a delivery is one minimal edit: {delivery:?}"
        );
        self.bridge
            .respond(&delivery.id, json!({ "applied": true }))?;
        Ok(edits.remove(0))
    }

    /// Send one `didChange` holding `changes`: code-point splices
    /// `(start, end, insert)`, each made against the buffer the one before it
    /// left, as a client that reports one edit in several content changes
    /// does.
    fn batch(&mut self, uri: &str, changes: &[(usize, usize, &str)]) -> Result<()> {
        let encoding = self.encoding;
        let buffer = self.buffers.get_mut(uri).context("buffer is not open")?;
        let mut content_changes = Vec::with_capacity(changes.len());
        for &(start, end, insert) in changes {
            content_changes.push(json!({
                "range": {
                    "start": position_of(&buffer.text, start, encoding),
                    "end": position_of(&buffer.text, end, encoding),
                },
                "text": insert,
            }));
            buffer.text = splice_chars(&buffer.text, start, end, insert);
        }
        buffer.version += 1;
        let version = buffer.version;
        self.bridge.notify(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": uri, "version": version },
                "contentChanges": content_changes
            }),
        )
    }

    /// Answer deliveries until the buffer shows the controller's text and the
    /// bridge has nothing more to send; returns that text.
    fn settle(&mut self, project: &Project, name: &str, uri: &str) -> Result<String> {
        let deadline = Instant::now() + WAIT;
        loop {
            match self
                .bridge
                .wait_for(QUIET, |frame| frame["method"] == "workspace/applyEdit")
            {
                Some(frame) => {
                    let delivery = parse_delivery(&frame)?;
                    self.answer(&delivery)?;
                }
                None if project.controller_text(name).ok().as_deref() == Some(self.text(uri)) => {
                    return Ok(self.text(uri).to_string());
                }
                None => {}
            }
            if Instant::now() >= deadline {
                return Err(violation(format!(
                    "the buffer never settled on the controller text; buffer {:?}, controller {:?}",
                    self.text(uri),
                    project
                        .controller_text(name)
                        .map_err(|error| format!("{error:#}"))
                )));
            }
        }
    }

    /// Answer deliveries until the buffer shows `expected`.
    fn receive_until(&mut self, uri: &str, expected: &str) -> Result<()> {
        let deadline = Instant::now() + WAIT;
        while self.text(uri) != expected {
            if Instant::now() >= deadline {
                return Err(violation(format!(
                    "the buffer never showed {expected:?}; it shows {:?}",
                    self.text(uri)
                )));
            }
            let delivery = self.next_delivery()?;
            self.answer(&delivery)?;
        }
        Ok(())
    }
}

fn parse_delivery(frame: &Value) -> Result<Delivery> {
    let edit = &frame["params"]["edit"];
    let id = frame["id"].clone();
    if let Some(changes) = edit["documentChanges"].as_array() {
        expect!(
            changes.len() == 1,
            "one delivery edits one document: {frame}"
        );
        let change = &changes[0];
        return Ok(Delivery {
            id,
            uri: change["textDocument"]["uri"]
                .as_str()
                .context("documentChanges uri")?
                .to_string(),
            version: change["textDocument"]["version"].as_i64(),
            edits: change["edits"].as_array().context("edits")?.clone(),
        });
    }
    let changes = edit["changes"].as_object().context("changes")?;
    expect!(
        changes.len() == 1,
        "one delivery edits one document: {frame}"
    );
    let (uri, edits) = changes.iter().next().unwrap();
    Ok(Delivery {
        id,
        uri: uri.clone(),
        version: None,
        edits: edits.as_array().context("edits")?.clone(),
    })
}

// ---------------------------------------------------------------------------
// An agent-side peer: a second CRDT replica of the same controller.
// ---------------------------------------------------------------------------

struct AgentPeer {
    root: PathBuf,
    file: PathBuf,
    identity: String,
    replica: agent_doc_merge::crdt_sync::ReplicaState,
    pushed: Vec<u8>,
}

impl AgentPeer {
    const SOURCE: &'static str = "jetbrains_plugin";

    fn request(&self, method: &str, mut fields: serde_json::Map<String, Value>) -> Result<Value> {
        fields.insert("method".into(), Value::String(method.into()));
        fields.insert("identity".into(), Value::String(self.identity.clone()));
        fields.insert("source".into(), Value::String(Self::SOURCE.into()));
        agent_doc_controller_io::project_controller::request_crdt_replica_for_test(
            &self.root,
            &self.file,
            Value::Object(fields),
        )
    }

    fn attach(project: &Project, name: &str) -> Result<Self> {
        let mut peer = Self {
            root: project.root.clone(),
            file: project.file(name),
            identity: "intellij:conformance-agent".to_string(),
            replica: agent_doc_merge::crdt_sync::ReplicaState::new(0),
            pushed: Vec::new(),
        };
        let data = peer.request("replica_register", serde_json::Map::new())?;
        let client_id = data["client_id"]
            .as_u64()
            .ok_or_else(|| anyhow!("register omitted client_id: {data}"))?;
        let decode = |field: &str| -> Result<Vec<u8>> {
            Ok(BASE64.decode(
                data[field]
                    .as_str()
                    .ok_or_else(|| anyhow!("register omitted {field}: {data}"))?,
            )?)
        };
        peer.replica = agent_doc_merge::crdt_sync::ReplicaState::from_encoded(
            client_id,
            &decode("bootstrap_b64")?,
        )?;
        peer.pushed = decode("canonical_state_vector_b64")?;
        Ok(peer)
    }

    fn text(&self) -> String {
        self.replica.text()
    }

    /// Replace code points `start..end` of this replica's text and publish,
    /// without pulling first: the agent writes from whatever it last saw.
    fn splice(&mut self, start: usize, end: usize, insert: &str) -> Result<()> {
        self.replica
            .apply_local_edit(u32::try_from(start)?, u32::try_from(end - start)?, insert);
        let update = self.replica.diff(&self.pushed)?;
        self.pushed = self.replica.state_vector();
        self.request(
            "replica_update",
            serde_json::Map::from_iter([(
                "update_b64".to_string(),
                Value::String(BASE64.encode(update)),
            )]),
        )?;
        Ok(())
    }

    fn insert_before(&mut self, anchor: &str, insert: &str) -> Result<()> {
        let at = char_offset(&self.text(), anchor);
        self.splice(at, at, insert)
    }

    fn insert_after(&mut self, anchor: &str, insert: &str) -> Result<()> {
        let at = char_offset(&self.text(), anchor) + anchor.chars().count();
        self.splice(at, at, insert)
    }

    fn pull(&mut self) -> Result<()> {
        let data = self.request("replica_pull", serde_json::Map::new())?;
        for update in data["updates"].as_array().into_iter().flatten() {
            let bytes = BASE64.decode(update["update_b64"].as_str().context("update_b64")?)?;
            self.replica.apply_update(&bytes)?;
        }
        self.pushed = self.replica.state_vector();
        Ok(())
    }

    fn detach(self) -> Result<()> {
        self.request("replica_deregister", serde_json::Map::new())
            .map(drop)
    }

    /// Every replica's presence (`replica_awareness`), by the `user` it
    /// names: what this peer sees of the editor's caret.
    fn presence(&self) -> Result<BTreeMap<String, Presence>> {
        let data = self.request(
            "replica_awareness",
            serde_json::Map::from_iter([(
                "awareness_b64".to_string(),
                Value::String(BASE64.encode(r#"{"user":"conformance-agent"}"#)),
            )]),
        )?;
        let mut presence = BTreeMap::new();
        for peer in data["presence"].as_array().into_iter().flatten() {
            let bytes = BASE64.decode(peer["awareness_b64"].as_str().context("awareness_b64")?)?;
            let state: agent_doc_document_realtime::crdt_relay::AwarenessState =
                serde_json::from_slice(&bytes)?;
            if let Some(user) = state.user.clone() {
                presence.insert(
                    user,
                    Presence {
                        cursor: state.cursor,
                        selection: state.selection,
                    },
                );
            }
        }
        Ok(presence)
    }

    /// Wait until the replica naming `user` shows `expected`.
    fn presence_becomes(&self, user: &str, expected: Presence) -> Result<()> {
        let deadline = Instant::now() + WAIT;
        let mut last = None;
        while Instant::now() < deadline {
            let presence = self.presence()?;
            if presence.get(user) == Some(&expected) {
                return Ok(());
            }
            last = Some(presence);
            std::thread::sleep(Duration::from_millis(100));
        }
        Err(violation(format!(
            "the presence of {user} never became {expected:?}; last {last:?}"
        )))
    }
}

/// One replica's caret, as `replica_awareness` reports it: code points.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Presence {
    cursor: Option<u32>,
    selection: Option<(u32, u32)>,
}

/// A running `agent-doc write --commit`: the agent's complete response to a
/// session document, through the real closeout (EDITOR-API.md section 3.4).
struct AgentWrite {
    child: Child,
    stderr: tempfile::NamedTempFile,
}

impl AgentWrite {
    fn start(project: &Project, name: &str, answer: &str) -> Result<Self> {
        let stderr = tempfile::NamedTempFile::new()?;
        let mut child = agent_doc_command()
            .args(["write", "--commit", "--no-followups", name])
            .current_dir(&project.root)
            // Never the operator's tmux server.
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::from(stderr.reopen()?))
            .spawn()
            .context("spawn agent-doc write")?;
        let response = format!(
            "<!-- patch:exchange -->\n{answer}\n<!-- /patch:exchange -->\n\
             <!-- patch:recap -->\nThe conformance agent answered.\n<!-- /patch:recap -->\n"
        );
        child
            .stdin
            .take()
            .context("write stdin")?
            .write_all(response.as_bytes())?;
        Ok(Self { child, stderr })
    }

    fn finished(&mut self) -> Result<Option<std::process::ExitStatus>> {
        Ok(self.child.try_wait()?)
    }

    fn stderr(&self) -> String {
        std::fs::read_to_string(self.stderr.path()).unwrap_or_default()
    }
}

impl Drop for AgentWrite {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// `agent-doc/persistCurrent` params, as the bridge sends them.
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistCurrentParams {
    text_document: PersistTextDocument,
    expected_content_hash: String,
    expected_content_length: usize,
}

#[derive(Debug, serde::Deserialize)]
struct PersistTextDocument {
    uri: String,
    version: Option<i64>,
}

fn session_doc(session: &str, body: &str) -> String {
    format!("---\nagent_doc_session: {session}\n---\n{body}")
}

// ---------------------------------------------------------------------------
// Scenario cases (EDITOR-API.md section 5.2).
// ---------------------------------------------------------------------------

/// Attach bootstraps from controller canonical state: a second buffer opened
/// from a disk revision the controller has moved past is brought up to
/// canonical downstream, and its stale text is never published upstream.
fn attach_bootstrap_from_canonical(run: &Run) -> Result<()> {
    let disk = session_doc("attach", "# Attach\nfrom disk\n");
    let project = Project::new(&[("doc.md", &disk)])?;
    let uri = project.uri("doc.md");
    // A first editor holds the document live, and an agent writes through
    // the controller; nothing saves, so the disk keeps the old revision.
    let mut first = Editor::start(run, &project)?;
    first.open(&uri, &disk)?;
    project.converges_to("doc.md", &disk)?;
    let mut agent = AgentPeer::attach(&project, "doc.md")?;
    agent.insert_after("from disk\n", "agent line\n")?;
    let canonical = session_doc("attach", "# Attach\nfrom disk\nagent line\n");
    first.receive_until(&uri, &canonical)?;
    project.converges_to("doc.md", &canonical)?;

    // A second editor opens the stale disk revision.
    let mut editor = Editor::start(run, &project)?;
    editor.open(&uri, &disk)?;
    editor.receive_until(&uri, &canonical)?;
    editor.no_delivery("the buffer already shows canonical")?;
    project.converges_to("doc.md", &canonical)?;
    first.no_delivery("the stale opening buffer must never reach a peer")?;
    agent.pull()?;
    expect!(
        agent.text() == canonical,
        "the agent replica must still hold canonical, not the opening buffer: {:?}",
        agent.text()
    );
    agent.detach()?;
    editor.bridge.shutdown()?;
    first.bridge.shutdown()
}

/// A Markdown buffer without a non-empty session marker gets no
/// registration, no edit, no diagnostic and no view answer.
fn non_session_markdown_noop(run: &Run) -> Result<()> {
    let plain = "# Plain\nnotes\n";
    let empty = "---\nagent_doc_session: \"\"\n---\n# Empty marker\n";
    let project = Project::new(&[("plain.md", plain), ("empty.md", empty)])?;
    let mut editor = Editor::start(run, &project)?;
    for (name, text) in [("plain.md", plain), ("empty.md", empty)] {
        let uri = project.uri(name);
        editor.open(&uri, text)?;
        editor.type_after(&uri, "\n", "typed\n")?;
        editor.save(&uri, &project.file(name))?;
        for method in ["textDocument/foldingRange", "textDocument/inlayHint"] {
            let answer = editor.bridge.request(
                method,
                json!({
                    "textDocument": { "uri": uri },
                    "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 9, "character": 0 } }
                }),
            )?;
            let result = &answer["result"];
            expect!(
                result.is_null() || result.as_array().is_some_and(Vec::is_empty),
                "{method} for {name} must be a no-op: {answer}"
            );
        }
        let actions = editor.bridge.request(
            "textDocument/codeAction",
            json!({
                "textDocument": { "uri": uri },
                "range": { "start": { "line": 1, "character": 0 }, "end": { "line": 1, "character": 0 } },
                "context": { "diagnostics": [] }
            }),
        )?;
        expect!(
            actions["result"].is_null(),
            "codeAction for {name} must be a no-op: {actions}"
        );
    }
    std::thread::sleep(QUIET);
    let unsolicited = editor.bridge.unsolicited();
    expect!(
        unsolicited.is_empty(),
        "the bridge sent unsolicited frames for non-session buffers: {unsolicited:?}"
    );
    let prefix = format!("{}:", run.kind.identity_prefix());
    expect!(
        !project.ops_log().contains(&prefix),
        "the controller saw a {prefix} request for a non-session buffer:\n{}",
        project.ops_log()
    );
    editor.bridge.shutdown()
}

/// Operator typing and an agent write interleave. The agent's delivery is
/// refused by a buffer that moved on, re-sent against the new version, and
/// every replica converges to one text holding both.
fn concurrent_edits_converge(run: &Run) -> Result<()> {
    let body = session_doc("converge", "# Converge\nalpha beta\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let uri = project.uri("doc.md");
    let mut editor = Editor::start(run, &project)?;
    editor.open(&uri, &body)?;
    editor.type_after(&uri, "alpha", "X")?;
    let typed = session_doc("converge", "# Converge\nalphaX beta\n");
    project.converges_to("doc.md", &typed)?;

    let mut agent = AgentPeer::attach(&project, "doc.md")?;
    expect!(
        agent.text() == typed,
        "the agent attaches at the typed text"
    );
    agent.insert_before("beta", "AGENT ")?;
    let first = editor.next_delivery()?;
    // The operator types before the editor applies the delivery.
    editor.type_after(&uri, "beta", "?")?;
    let applied = editor.answer(&first)?;
    expect!(
        !applied || first.version.is_none(),
        "a versioned delivery naming an old version must be refused"
    );
    let converged = session_doc("converge", "# Converge\nalphaX AGENT beta?\n");
    editor.receive_until(&uri, &converged)?;
    project.converges_to("doc.md", &converged)?;
    editor.no_delivery("every replica already converged")?;
    agent.pull()?;
    expect!(
        agent.text() == converged,
        "the agent replica must converge too: {:?}",
        agent.text()
    );
    agent.detach()?;
    editor.bridge.shutdown()
}

/// An operator deletion stays deleted when an agent that never saw it
/// writes again from its stale replica.
fn deleted_text_not_resurrected(run: &Run) -> Result<()> {
    let body = session_doc(
        "deleted",
        "<!-- agent:queue id=\"main\" -->\n- keep row\n- delete me row\n<!-- /agent:queue -->\n",
    );
    let project = Project::new(&[("doc.md", &body)])?;
    let uri = project.uri("doc.md");
    let mut editor = Editor::start(run, &project)?;
    editor.open(&uri, &body)?;
    // The controller projects queue state onto the rows; take it first.
    editor.settle(&project, "doc.md", &uri)?;
    let mut agent = AgentPeer::attach(&project, "doc.md")?;

    let row = line_containing(editor.text(&uri), "delete me row");
    editor.delete(&uri, &row)?;
    project.converges_to("doc.md", editor.text(&uri))?;
    // The agent retries from the replica it had before the deletion.
    agent.insert_after("keep row\n", "- agent row\n")?;
    let mut text = editor.settle(&project, "doc.md", &uri)?;
    expect!(
        text.contains("agent row"),
        "the agent's write must land: {text:?}"
    );
    agent.pull()?;
    agent.insert_before("<!-- /agent:queue -->", "- agent retry row\n")?;
    let deadline = Instant::now() + WAIT;
    while !text.contains("agent retry row") && Instant::now() < deadline {
        text = editor.settle(&project, "doc.md", &uri)?;
    }
    expect!(
        text.contains("agent retry row"),
        "the agent's retry must land: {text:?}"
    );
    agent.pull()?;
    for (holder, text) in [
        ("buffer", text.clone()),
        ("controller", project.controller_text("doc.md")?),
        ("agent replica", agent.text()),
    ] {
        expect!(
            !text.contains("delete me"),
            "the deleted row came back in the {holder}: {text:?}"
        );
    }
    agent.detach()?;
    editor.bridge.shutdown()
}

/// Edits made before, during and after the agent-doc binary is replaced
/// survive the in-place bridge handoff byte for byte.
fn operator_edit_survives_binary_replacement(run: &Run) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let body = session_doc("handoff", "# Handoff\none\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let uri = project.uri("doc.md");
    // Same filesystem as the built binary, so the replacement lands by an
    // atomic rename, as an install does.
    let launch_dir = tempfile::Builder::new()
        .prefix(&format!("conf-handoff-{}-", run.kind))
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))?;
    let built = Path::new(env!("CARGO_BIN_EXE_agent-doc"));
    let launch = launch_dir.path().join("agent-doc");
    if std::fs::hard_link(built, &launch).is_err() {
        std::fs::copy(built, &launch)?;
    }
    let mut editor = Editor::start_with(
        run,
        &project,
        &launch,
        &[("TMPDIR", launch_dir.path())],
        ClientProfile::typical(run.kind),
    )?;
    let pid = editor.bridge.pid();
    editor.open(&uri, &body)?;
    editor.type_after(&uri, "one\n", "before\n")?;
    project.converges_to("doc.md", editor.text(&uri))?;
    // The binary watch needs to see the launch binary settle first.
    std::thread::sleep(Duration::from_millis(600));

    let staged = launch_dir.path().join("agent-doc.next");
    std::fs::copy(built, &staged)?;
    std::fs::rename(&staged, &launch)?;
    let replacement = std::fs::metadata(&launch)?.ino();
    editor.type_after(&uri, "before\n", "during\n")?;
    editor
        .bridge
        .stderr_line("zed_lsp_binary_handoff status=resumed", WAIT)
        .ok_or_else(|| violation("the bridge never resumed in the replacement".to_string()))?;
    expect!(
        std::fs::metadata(format!("/proc/{pid}/exe"))?.ino() == replacement,
        "the same bridge process must now run the replacement image"
    );
    editor.type_after(&uri, "during\n", "after\n")?;
    let expected = session_doc("handoff", "# Handoff\none\nbefore\nduring\nafter\n");
    expect!(editor.text(&uri) == expected, "scripted buffer drifted");
    project.converges_to("doc.md", &expected)?;
    editor.no_delivery("the controller already holds the buffer")?;
    editor.bridge.shutdown()
}

/// Edits made before and while the bridge restarts (a client reload) are
/// kept, and the new registration bootstraps from the visible buffer.
fn operator_edit_survives_client_reload(run: &Run) -> Result<()> {
    let body = session_doc("reload", "# Reload\none\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let uri = project.uri("doc.md");
    let mut editor = Editor::start(run, &project)?;
    editor.open(&uri, &body)?;
    editor.type_after(&uri, "one\n", "before reload\n")?;
    let before = editor.text(&uri).to_string();
    project.converges_to("doc.md", &before)?;
    editor.bridge.shutdown()?;

    // The client package reloads; the operator keeps typing meanwhile.
    let during = session_doc("reload", "# Reload\none\nbefore reload\nduring reload\n");
    let mut editor = Editor::start(run, &project)?;
    editor.open(&uri, &during)?;
    editor.barrier(&uri)?;
    editor.no_delivery("the reopened buffer must not be rolled back")?;
    project.converges_to("doc.md", &during)?;
    editor.type_after(&uri, "during reload\n", "after reload\n")?;
    project.converges_to("doc.md", editor.text(&uri))?;
    editor.bridge.shutdown()
}

/// After the controller is killed and its socket left stale, the next
/// operator edit converges with no manual step.
fn controller_restart_self_heal(run: &Run) -> Result<()> {
    let body = session_doc("reboot", "# Reboot\none\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let uri = project.uri("doc.md");
    let mut editor = Editor::start(run, &project)?;
    editor.open(&uri, &body)?;
    editor.type_after(&uri, "one\n", "before kill\n")?;
    project.converges_to("doc.md", editor.text(&uri))?;

    let pid = project.controller_pid()?;
    // SIGKILL: no shutdown path runs, so the socket file stays behind.
    let killed = Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()?;
    anyhow::ensure!(killed.success(), "could not kill controller {pid}");
    let deadline = Instant::now() + WAIT;
    while Path::new(&format!("/proc/{pid}")).exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    anyhow::ensure!(
        project.root.join(".agent-doc/controller.sock").exists(),
        "the killed controller's socket must be left stale"
    );

    editor.type_after(&uri, "before kill\n", "after kill\n")?;
    let expected = editor.text(&uri).to_string();
    // The bridge's next request relaunches the controller; it must converge
    // to the visible buffer.
    let deadline = Instant::now() + WAIT;
    loop {
        if project.controller_text("doc.md").ok().as_deref() == Some(expected.as_str()) {
            break;
        }
        if Instant::now() >= deadline {
            return Err(violation(format!(
                "after a controller kill the controller never showed the buffer; last {:?}",
                project
                    .controller_text("doc.md")
                    .map_err(|error| format!("{error:#}"))
            )));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    editor.no_delivery("the buffer must not be rolled back after the restart")?;
    editor.bridge.shutdown()
}

/// A claim marker the controller delivers survives operator edits around
/// it, a save and the next pull: never lost, never duplicated.
fn queue_claim_markers_roundtrip(run: &Run) -> Result<()> {
    let body = session_doc(
        "claim",
        "<!-- agent:queue id=\"main\" -->\n- do the thing [#alpha]\n<!-- /agent:queue -->\n",
    );
    let project = Project::new(&[("doc.md", &body)])?;
    let uri = project.uri("doc.md");
    let mut editor = Editor::start(run, &project)?;
    editor.open(&uri, &body)?;
    editor.settle(&project, "doc.md", &uri)?;
    let mut agent = AgentPeer::attach(&project, "doc.md")?;
    let marker = "[#subagent:alpha#1]";
    agent.insert_before("do the thing", &format!("🚧 {marker} "))?;
    let deadline = Instant::now() + WAIT;
    while !editor.text(&uri).contains(marker) && Instant::now() < deadline {
        editor.settle(&project, "doc.md", &uri)?;
    }
    expect!(
        editor.text(&uri).contains(marker),
        "the claim marker never reached the buffer: {:?}",
        editor.text(&uri)
    );

    editor.type_after(&uri, "do the thing", " now")?;
    editor.type_before(&uri, "<!-- agent:queue", "Notes above the queue.\n")?;
    let text = editor.settle(&project, "doc.md", &uri)?;
    editor.save(&uri, &project.file("doc.md"))?;
    editor.barrier(&uri)?;
    let text = if editor.text(&uri) == text {
        text
    } else {
        editor.settle(&project, "doc.md", &uri)?
    };
    agent.pull()?;
    let disk = std::fs::read_to_string(project.file("doc.md"))?;
    expect!(
        text.contains("do the thing now") && text.contains("Notes above the queue."),
        "the operator's edits around the marker were lost: {text:?}"
    );
    for (holder, text) in [
        ("buffer", text.clone()),
        ("controller", project.controller_text("doc.md")?),
        ("agent replica", agent.text()),
        ("disk", disk),
    ] {
        expect!(
            text.matches(marker).count() == 1,
            "the {holder} must hold the claim marker exactly once: {text:?}"
        );
    }
    agent.detach()?;
    editor.bridge.shutdown()
}

/// Stops the controller process and continues it when dropped.
#[cfg(unix)]
struct StalledController(u32);

#[cfg(unix)]
impl StalledController {
    fn stop(project: &Project) -> Result<Self> {
        let pid = project.controller_pid()?;
        Self::signal(pid, libc::SIGSTOP)?;
        Ok(Self(pid))
    }

    fn signal(pid: u32, signal: i32) -> Result<()> {
        // SAFETY: `kill` takes no pointers; the pid is this project's own
        // controller, which outlives the guard.
        let sent = unsafe { libc::kill(libc::pid_t::try_from(pid)?, signal) };
        anyhow::ensure!(sent == 0, "kill {pid}: {}", std::io::Error::last_os_error());
        Ok(())
    }
}

#[cfg(unix)]
impl Drop for StalledController {
    fn drop(&mut self) {
        let _ = Self::signal(self.0, libc::SIGCONT);
    }
}

/// Runs `check` for a bridge of each delivery style at the same time.
fn for_zed_and_vim(check: fn(&Run) -> Result<()>) {
    let checks = [BridgeEditorKind::Zed, BridgeEditorKind::Vim].map(|kind| {
        let run = Run {
            scenario: Scenario::queue_claim_markers_roundtrip,
            kind,
        };
        (kind, std::thread::spawn(move || check(&run)))
    });
    let failures = checks
        .into_iter()
        .filter_map(|(kind, check)| {
            let error = check.join().expect("check thread").err()?;
            Some(format!("{kind}: {error:#}"))
        })
        .collect::<Vec<_>>();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The open buffer shows an agent's edit, and the controller the operator's,
/// with no keystroke in between to register the buffer.
fn delivers_both_ways(project: &Project, editor: &mut Editor, uri: &str) -> Result<()> {
    let mut agent = AgentPeer::attach(project, "doc.md")?;
    agent.insert_after("one\n", "agent\n")?;
    let expected = agent.text();
    editor
        .receive_until(uri, &expected)
        .map_err(|error| anyhow!("{error:#}; ops log:\n{}", project.ops_log()))?;
    editor.type_after(uri, "agent\n", "operator\n")?;
    project.converges_to("doc.md", editor.text(uri))?;
    agent.detach()
}

/// A buffer opened while the controller does not answer
/// registers once it does, with no further keystroke. Without the retry the
/// buffer never showed a canonical update again, which on a loaded CI runner
/// failed `queue_claim_markers_roundtrip`, `persist_receipt_recorded` and
/// `caret_presence_published` after 30 s.
#[cfg(unix)]
#[test]
fn a_buffer_opened_on_a_stalled_controller_registers_when_it_answers() {
    for_zed_and_vim(|run| {
        let body = session_doc("stalled", "# Stalled\none\n");
        let project = Project::new(&[("doc.md", &body)])?;
        let uri = project.uri("doc.md");
        let mut editor = Editor::start(run, &project)?;
        let stalled = StalledController::stop(&project)?;
        // A controller can stall inside a write, as this one did on a loaded
        // machine. The bridge serves the editor on the thread that asks for the
        // registration, so it must not wait for the database.
        let database = agent_doc_sqlite::write_lock::open_state_db_file(
            &project.root.join(".agent-doc/state.db"),
        )?;
        database.busy_timeout(Duration::ZERO)?;
        if let Err(error) = database.execute_batch("BEGIN IMMEDIATE") {
            // The stopped controller holds the lock itself.
            anyhow::ensure!(error.to_string().contains("locked"), "{error}");
        }
        editor.open(&uri, &body)?;
        // Answered only after the bridge gave up on the first registration.
        editor.barrier(&uri)?;
        drop(database);
        drop(stalled);

        project.converges_to("doc.md", &body)?;
        delivers_both_ways(&project, &mut editor, &uri)?;
        editor.bridge.shutdown()
    });
}

/// The registration the bridge gave up on runs after the one that replaced it,
/// and evicts it. The bridge learns that from its next pull and registers
/// again. The controller used to answer that pull with an error instead of
/// `missing_replica`, and the editor then showed no update until the next
/// keystroke.
#[test]
fn a_registration_evicted_by_an_abandoned_one_is_made_again() {
    for_zed_and_vim(|run| {
        let body = session_doc("evicted", "# Evicted\none\n");
        let last = (
            agent_doc_controller_io::project_controller::TEST_ABANDONED_REPLICA_REGISTER_LAST_ENV,
            "1",
        );
        let project = Project::with_controller_env(&[("doc.md", &body)], &[last])?;
        let uri = project.uri("doc.md");
        let mut editor = Editor::start(run, &project)?;
        editor.open(&uri, &body)?;
        // The abandoned registration has run: it retired the one after it.
        let deadline = Instant::now() + WAIT;
        while !project
            .ops_log()
            .lines()
            .skip_while(|line| {
                !line.contains("test_abandoned_replica_register_released answered=1")
            })
            .any(|line| {
                line.contains("crdt_replica_register ")
                    && line.contains("superseded_generations_pruned=1")
            })
        {
            anyhow::ensure!(
                Instant::now() < deadline,
                "the abandoned registration evicted nothing:\n{}",
                project.ops_log()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        delivers_both_ways(&project, &mut editor, &uri)?;
        editor.bridge.shutdown()
    });
}

/// A remote apply before the caret, after it, and in another component
/// leaves the caret on the same character: no delivered edit spans it.
fn caret_outside_edit_stable(run: &Run) -> Result<()> {
    let body = session_doc(
        "caret",
        "# Caret\nfirst line\nsecond line here\nthird line\n<!-- agent:queue id=\"main\" -->\n- row\n<!-- /agent:queue -->\n",
    );
    let project = Project::new(&[("doc.md", &body)])?;
    let uri = project.uri("doc.md");
    let mut editor = Editor::start(run, &project)?;
    editor.open(&uri, &body)?;
    editor.settle(&project, "doc.md", &uri)?;
    let mut agent = AgentPeer::attach(&project, "doc.md")?;
    let mut caret = char_offset(editor.text(&uri), "here");

    let remote: [(&str, bool, &str); 4] = [
        ("first line", false, "BEFORE "),
        ("second line", false, "same line "),
        ("third line", true, " AFTER"),
        ("row\n", true, "- agent row\n"),
    ];
    for (anchor, after, insert) in remote {
        agent.pull()?;
        if after {
            agent.insert_after(anchor, insert)?;
        } else {
            agent.insert_before(anchor, insert)?;
        }
        // Every delivery until the buffer shows the controller again.
        let deadline = Instant::now() + WAIT;
        loop {
            let settled = editor.text(&uri) == project.controller_text("doc.md")?
                && editor.text(&uri).contains(insert.trim_start_matches("- "));
            if settled {
                break;
            }
            if Instant::now() >= deadline {
                return Err(violation(format!(
                    "the buffer never received {insert:?}: {:?}",
                    editor.text(&uri)
                )));
            }
            let Some(frame) = editor.bridge.wait_for(Duration::from_millis(500), |frame| {
                frame["method"] == "workspace/applyEdit"
            }) else {
                continue;
            };
            let delivery = parse_delivery(&frame)?;
            for edit in editor.resolve(&delivery)? {
                expect!(
                    !(edit.start < caret && caret < edit.end),
                    "the delivery for {insert:?} spans the caret at {caret}: {edit:?}"
                );
                if edit.end <= caret {
                    caret = caret + edit.new_text.chars().count() - (edit.end - edit.start);
                }
            }
            expect!(editor.answer(&delivery)?, "delivery refused");
        }
        let under = editor
            .text(&uri)
            .chars()
            .skip(caret)
            .take(4)
            .collect::<String>();
        expect!(
            under == "here",
            "after {insert:?} the caret moved off its character: {under:?}"
        );
    }
    agent.detach()?;
    editor.bridge.shutdown()
}

/// Delivery to a buffer that is open but not current edits only that buffer
/// and never asks the editor to show, focus or open anything.
fn background_delivery_focus_neutral(run: &Run) -> Result<()> {
    let current = session_doc("current", "# Current\nfocused\n");
    let hidden = session_doc("hidden", "# Hidden\nbackground\n");
    let project = Project::new(&[("current.md", &current), ("hidden.md", &hidden)])?;
    let current_uri = project.uri("current.md");
    let hidden_uri = project.uri("hidden.md");
    let mut editor = Editor::start(run, &project)?;
    editor.open(&hidden_uri, &hidden)?;
    editor.open(&current_uri, &current)?;
    project.converges_to("hidden.md", &hidden)?;
    project.converges_to("current.md", &current)?;
    let mut agent = AgentPeer::attach(&project, "hidden.md")?;
    agent.insert_after("background\n", "delivered\n")?;
    let expected = session_doc("hidden", "# Hidden\nbackground\ndelivered\n");
    editor.receive_until(&hidden_uri, &expected)?;
    editor.no_delivery("only the hidden buffer changed")?;
    let unsolicited = editor.bridge.unsolicited();
    expect!(
        unsolicited.is_empty(),
        "a background delivery must not send {unsolicited:?}"
    );
    expect!(
        editor.text(&current_uri) == current,
        "the current buffer changed"
    );
    agent.detach()?;
    editor.bridge.shutdown()
}

/// `disk_persisted` is projected only when the live shadow, the replica and
/// the disk bytes are exact.
fn save_projects_exact_revision(run: &Run) -> Result<()> {
    let body = session_doc("save", "# Save\none\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let uri = project.uri("doc.md");
    let file = project.file("doc.md");
    let identity = format!("identity={}-lsp:", run.kind);
    let persisted = |project: &Project| {
        project
            .ops_log()
            .lines()
            .filter(|line| {
                line.contains("controller_crdt_replica_disk_persisted") && line.contains(&identity)
            })
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    let mut editor = Editor::start(run, &project)?;
    editor.open(&uri, &body)?;
    editor.type_after(&uri, "one\n", "two\n")?;
    let typed = editor.text(&uri).to_string();
    project.converges_to("doc.md", &typed)?;

    // The save names the buffer, but the disk still holds the old bytes.
    editor.did_save(&uri, &typed)?;
    editor.barrier(&uri)?;
    expect!(
        persisted(&project).is_empty(),
        "disk_persisted projected while the disk differs: {:?}",
        persisted(&project)
    );
    // The disk matches the buffer, but the save names other text.
    std::fs::write(&file, &typed)?;
    editor.did_save(&uri, &body)?;
    editor.barrier(&uri)?;
    expect!(
        persisted(&project).is_empty(),
        "disk_persisted projected for a save of other text: {:?}",
        persisted(&project)
    );
    // Exact: the shadow, the replica and the disk agree.
    editor.save(&uri, &file)?;
    editor.barrier(&uri)?;
    let lines = persisted(&project);
    let hash = format!("content_hash={}", agent_doc_hash::content_hash(&typed));
    expect!(
        lines.len() == 1 && lines[0].contains(&hash),
        "an exact save must project disk_persisted once with {hash}: {lines:?}"
    );
    editor.bridge.shutdown()
}

/// A third-party write to the file on disk stays in the editor's own
/// conflict flow: the controller and the buffer keep editor authority.
fn third_party_disk_change_not_adopted(run: &Run) -> Result<()> {
    let body = session_doc("thirdparty", "# Third party\none\n");
    let closed_body = session_doc("closed", "# Closed\none\n");
    let project = Project::new(&[("doc.md", &body), ("closed.md", &closed_body)])?;
    let uri = project.uri("doc.md");
    let mut editor = Editor::start(run, &project)?;
    editor.open(&uri, &body)?;
    // A document opened and never edited is reloaded the moment another
    // program writes it (Zed 1.31, probed under Xvfb, reports a `didChange`;
    // the other clients a reopen). The controller has nothing uncommitted to
    // keep, so a bridge that left the relay for the reload (a `didClose`
    // that deregisters at once) would let it drop the hub, and the reopen
    // would re-register from the disk and adopt the write.
    project.converges_to("doc.md", &body)?;
    let early = session_doc("thirdparty", "# Third party\nwritten before any edit\n");
    std::fs::write(project.file("doc.md"), &early)?;
    editor.reload_from_disk(&uri, &early)?;
    editor.receive_until(&uri, &body)?;
    let text = project.controller_text("doc.md")?;
    expect!(
        text == body,
        "the controller adopted a reload of a never-edited buffer: {text:?}"
    );
    editor.type_after(&uri, "one\n", "operator\n")?;
    let typed = editor.text(&uri).to_string();
    project.converges_to("doc.md", &typed)?;

    let foreign = session_doc("thirdparty", "# Third party\nrewritten by another tool\n");
    std::fs::write(project.file("doc.md"), &foreign)?;
    editor.no_delivery("a third-party disk write must not reach the buffer")?;
    std::thread::sleep(QUIET);
    let text = project.controller_text("doc.md")?;
    expect!(
        text == typed,
        "the controller adopted the third-party disk write: {text:?}"
    );
    editor.type_after(&uri, "operator\n", "still typing\n")?;
    project.converges_to("doc.md", editor.text(&uri))?;

    // An unmodified buffer is reloaded without a question. Zed reports that
    // reload as a `didChange`, which must not reach the controller as
    // operator text; the bridge projects canonical back over the reloaded
    // bytes, as for the other clients' reopen.
    let file = project.file("doc.md");
    editor.save(&uri, &file)?;
    let saved = editor.text(&uri).to_string();
    project.converges_to("doc.md", &saved)?;
    let reloaded = session_doc("thirdparty", "# Third party\nwritten while unmodified\n");
    std::fs::write(&file, &reloaded)?;
    editor.reload_from_disk(&uri, &reloaded)?;
    editor.receive_until(&uri, &saved)?;
    let text = project.controller_text("doc.md")?;
    expect!(
        text == saved,
        "the controller adopted a reload of an unmodified buffer: {text:?}"
    );
    expect!(
        std::fs::read_to_string(&file)? == reloaded,
        "the bridge must leave the third-party disk bytes to the editor"
    );
    editor.type_after(&uri, "still typing\n", "after the reload\n")?;
    project.converges_to("doc.md", editor.text(&uri))?;

    // A close is not a reload. Once the bridge has left the relay, no editor
    // holds a document with nothing uncommitted, and a write made then is the
    // disk's own revision: the next open loads it.
    let closed_uri = project.uri("closed.md");
    let closed_file = project.file("closed.md");
    editor.open(&closed_uri, &closed_body)?;
    project.converges_to("closed.md", &closed_body)?;
    let evictions = |project: &Project| {
        project
            .ops_log()
            .lines()
            .filter(|line| {
                line.contains("crdt_replica_deregister")
                    && line.contains("closed.md")
                    && line.contains("hub_evicted=true")
            })
            .count()
    };
    let before = evictions(&project);
    editor.close(&closed_uri)?;
    let deadline = Instant::now() + WAIT;
    while evictions(&project) == before {
        if Instant::now() >= deadline {
            return Err(violation(
                "didClose of a never-edited document never left the relay".to_string(),
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let rewritten = session_doc("closed", "# Closed\nwritten while closed\n");
    std::fs::write(&closed_file, &rewritten)?;
    editor.open(&closed_uri, &rewritten)?;
    project.converges_to("closed.md", &rewritten)?;
    editor.no_delivery("a fresh open of the disk revision needs no projection")?;
    editor.bridge.shutdown()
}

/// When the controller retires the CRDT history a registration was
/// bootstrapped from (here: a controller relaunch), the bridge re-registers
/// from the visible buffer, and does so once rather than in a loop.
fn divergent_history_reregister(run: &Run) -> Result<()> {
    let body = session_doc("lineage", "# Lineage\none\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let uri = project.uri("doc.md");
    let mut editor = Editor::start(run, &project)?;
    editor.open(&uri, &body)?;
    editor.type_after(&uri, "one\n", "typed\n")?;
    let typed = editor.text(&uri).to_string();
    project.converges_to("doc.md", &typed)?;
    let registrations = |project: &Project| {
        project
            .ops_log()
            .lines()
            .filter(|line| {
                line.contains("controller_crdt_replica_editor_generation")
                    && line.contains(&format!("identity={}-lsp:", run.kind))
            })
            .count()
    };
    let before = registrations(&project);
    let shutdown = agent_doc_command()
        .args(["controller", "shutdown", "--project-root"])
        .arg(&project.root)
        .output()?;
    anyhow::ensure!(shutdown.status.success(), "controller shutdown failed");
    project.ensure_controller()?;
    let deadline = Instant::now() + WAIT;
    while registrations(&project) == before {
        if Instant::now() >= deadline {
            return Err(violation(
                "the bridge never re-registered with the relaunched controller".to_string(),
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    project.converges_to("doc.md", &typed)?;
    editor.no_delivery("the re-registration bootstraps from the visible buffer")?;
    std::thread::sleep(Duration::from_secs(2));
    expect!(
        registrations(&project) == before + 1,
        "the bridge re-registered more than once: {} registrations after {before}",
        registrations(&project)
    );
    editor.bridge.shutdown()
}

/// The registration advertises exactly the kind's `supported` and
/// `conditional` cells of `plugin-parity.tsv`, with its kind, request source
/// and document-only layout authority.
fn capabilities_match_parity(run: &Run) -> Result<()> {
    let body = session_doc("parity", "# Parity\none\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let uri = project.uri("doc.md");
    let mut editor = Editor::start(run, &project)?;
    editor.open(&uri, &body)?;
    editor.barrier(&uri)?;
    let ops = project.ops_log();
    let generation = ops
        .lines()
        .find(|line| line.contains("controller_crdt_replica_editor_generation"))
        .ok_or_else(|| violation(format!("no registration report in ops.log:\n{ops}")))?;
    let field = |name: &str| {
        generation
            .split_whitespace()
            .find_map(|token| token.strip_prefix(&format!("{name}=")))
            .unwrap_or_default()
            .to_string()
    };
    let advertised = match field("capabilities").as_str() {
        "none" | "" => Vec::new(),
        list => list.split(',').map(str::to_string).collect::<Vec<_>>(),
    };
    let selected = selected_capabilities(run.kind);
    expect!(
        advertised == selected,
        "{} advertises {advertised:?}; its plugin-parity.tsv column selects {selected:?}",
        run.kind
    );
    expect!(
        field("editor_kind") == run.kind.as_str(),
        "registration names editor_kind={}",
        field("editor_kind")
    );
    expect!(
        field("identity").starts_with(&format!("{}-lsp:{}:", run.kind, editor.bridge.pid())),
        "registration identity {}",
        field("identity")
    );
    expect!(
        field("layout_authority") == "document_only",
        "a bridge client declares document-only routing, not {}",
        field("layout_authority")
    );
    expect!(
        ops.contains(&format!("source={}", run.kind.request_source())),
        "no controller request from source {}",
        run.kind.request_source()
    );
    editor.bridge.shutdown()
}

/// Each ranged `didChange` content change reaches the controller as one
/// bounded splice of the buffer it was made against, in order, and nothing is
/// projected back to a buffer that already shows the result.
fn local_edit_bounded_splice(run: &Run) -> Result<()> {
    let body = session_doc("splice", "# Splice\nalpha\nabab\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let uri = project.uri("doc.md");
    let mut editor = Editor::start(run, &project)?;
    editor.open(&uri, &body)?;
    // Two changes in one batch, applied in order: append a line, then
    // replace a word on an earlier line.
    let encoding = editor.encoding;
    let end = body.chars().count();
    let appended = format!("{body}beta\n");
    let word = char_offset(&appended, "alpha");
    editor.bridge.notify(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": uri, "version": 2 },
            "contentChanges": [
                {
                    "range": {
                        "start": position_of(&body, end, encoding),
                        "end": position_of(&body, end, encoding)
                    },
                    "text": "beta\n"
                },
                {
                    "range": {
                        "start": position_of(&appended, word, encoding),
                        "end": position_of(&appended, word + 5, encoding)
                    },
                    "text": "ALPHA"
                }
            ]
        }),
    )?;
    let batched = session_doc("splice", "# Splice\nALPHA\nabab\nbeta\n");
    let buffer = editor.buffers.get_mut(&uri).unwrap();
    buffer.text = batched.clone();
    buffer.version = 2;
    project.converges_to("doc.md", &batched)?;
    editor.no_delivery("the controller already shows the buffer")?;

    // A splice a buffer diff would misplace. The operator deletes the FIRST
    // `ab` of `abab`; a diff of the two buffers reads it as deleting the
    // second one. An agent that has not seen the deletion inserts `X` inside
    // the second `ab`, so only the bounded splice keeps it between the
    // surviving `a` and `b`.
    let mut agent = AgentPeer::attach(&project, "doc.md")?;
    let abab = char_offset(editor.text(&uri), "abab");
    editor.splice(&uri, abab, abab + 2, "")?;
    project.converges_to(
        "doc.md",
        &session_doc("splice", "# Splice\nALPHA\nab\nbeta\n"),
    )?;
    let stale = char_offset(&agent.text(), "abab") + 3;
    agent.splice(stale, stale, "X")?;
    let expected = session_doc("splice", "# Splice\nALPHA\naXb\nbeta\n");
    project.converges_to("doc.md", &expected)?;
    editor.receive_until(&uri, &expected)?;
    agent.detach()?;
    editor.bridge.shutdown()
}

/// Whole-row rewrites of the `rapid_row_rewrites_keep_one_row` burst.
const ROW_REWRITES: usize = 18;
/// Characters of one rewritten row.
const REWRITTEN_ROW_CHARS: usize = 512;
/// The history budget of the burst's controller. A few rewrites exceed it, so
/// the controller compacts its history mid-burst. The production budget is at
/// least 1 MiB; crossing that takes rows of 12 KB, each of which costs a debug
/// controller seconds of work on a shared CI runner.
const REWRITES_HISTORY_BYTES: &str = "16384";
/// The gap between two rewrites in the reported burst.
const REWRITE_GAP: Duration = Duration::from_millis(38);

/// The gap between two rewrites when some updates are late. The bridge joins
/// the edits it still owes into one update, so the rewrites have to outlast
/// several late updates to cross several compactions.
const LATE_REWRITE_GAP: Duration = Duration::from_millis(400);

/// The history compactions a burst has to cross.
const REWRITES_COMPACTIONS: usize = 2;

/// Whether the burst goes on after rewrite `last`: for [`ROW_REWRITES`], and
/// then until it has crossed [`REWRITES_COMPACTIONS`]. The bridge joins the
/// rewrites typed while a request of its times out, and a joined update keeps
/// little history.
fn burst_goes_on(project: &Project, last: usize, deadline: Instant) -> bool {
    last < ROW_REWRITES
        || (project.history_compactions() < REWRITES_COMPACTIONS && Instant::now() < deadline)
}

fn row_rewrite_project(env: &[(&str, &str)]) -> Result<Project> {
    let history = (
        agent_doc_document_realtime::crdt_relay::TEST_HISTORY_COMPACTION_BYTES_ENV,
        REWRITES_HISTORY_BYTES,
    );
    Project::with_controller_env(
        &[("doc.md", &row_rewrite_doc())],
        &[&[history], env].concat(),
    )
}

/// The text of rewrite `index`: a distinct marker and distinct letters, so no
/// two rewrites share more than their prefix.
fn rewritten_row(index: usize) -> String {
    let mut state = index as u64 + 1;
    let letters = (0..REWRITTEN_ROW_CHARS)
        .map(|_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            char::from(b'a' + ((state >> 33) % 26) as u8)
        })
        .collect::<String>();
    format!("rewrite-{index:02} {letters}")
}

/// The queue of the burst: the free-text row (no id) the operator rewrites,
/// and a separate row that reads exactly like one of the rewrites.
fn row_rewrite_doc() -> String {
    session_doc(
        "rewrites",
        &format!(
            "## Run <!-- agent:run id=\"main\" -->\n- before the burst\n- {}\n<!-- /agent:run -->\n",
            rewritten_row(4)
        ),
    )
}

/// After the burst the buffer and the controller both hold exactly the text
/// before it with the row's last rewrite in place: no copy of an earlier
/// rewrite, and the separate row that reads like rewrite 4 untouched.
fn one_rewritten_row_remains(
    project: &Project,
    before: &str,
    buffer: &str,
    last: usize,
) -> Result<()> {
    let compactions = project.history_compactions();
    expect!(
        compactions >= REWRITES_COMPACTIONS,
        "the burst must cross several history compactions, or it proves nothing; it crossed \
         {compactions}"
    );
    let expected = before.replacen("before the burst", &rewritten_row(last), 1);
    for (holder, text) in [
        ("buffer", buffer.to_string()),
        ("controller", project.controller_text("doc.md")?),
    ] {
        let rows = text
            .split_whitespace()
            .filter(|word| word.starts_with("rewrite-"))
            .collect::<Vec<_>>();
        expect!(
            text == expected,
            "the {holder} must hold the last rewrite once, beside the separate rewrite-04 row; \
             it holds {rows:?} in {} lines",
            text.lines().count()
        );
    }
    Ok(())
}

/// An operator rewrites one free-text queue row many times in quick
/// succession, while the controller compacts its CRDT history under the
/// burst. No rewrite leaves a copy of an earlier one behind, and a separate
/// row that reads the same as one of them stays.
fn rapid_row_rewrites_keep_one_row(run: &Run) -> Result<()> {
    row_rewrite_burst(run, REWRITE_GAP, &[]).map(drop)
}

/// Type the rewrites `gap` apart at a controller started with `env`, and check
/// that one row remains. Returns what the bridge logged.
fn row_rewrite_burst(run: &Run, gap: Duration, env: &[(&str, &str)]) -> Result<String> {
    let body = row_rewrite_doc();
    let project = row_rewrite_project(env)?;
    let uri = project.uri("doc.md");
    let mut editor = Editor::start(run, &project)?;
    editor.open(&uri, &body)?;
    let settled = editor.settle(&project, "doc.md", &uri)?;
    let row = line_containing(&settled, "before the burst");
    let start = char_offset(&settled, &row);
    let prefix = row
        .strip_suffix("before the burst\n")
        .context("row prefix")?;
    let mut end = start + row.chars().count();
    let mut last = 0;
    let deadline = Instant::now() + WAIT;
    while burst_goes_on(&project, last, deadline) {
        last += 1;
        let replacement = format!("{prefix}{}\n", rewritten_row(last));
        editor.splice(&uri, start, end, &replacement)?;
        end = start + replacement.chars().count();
        std::thread::sleep(gap);
    }
    let buffer = editor.settle(&project, "doc.md", &uri)?;
    one_rewritten_row_remains(&project, &settled, &buffer, last)?;
    let stderr = editor.bridge.stderr.lock().unwrap().join("\n");
    editor.bridge.shutdown()?;
    Ok(stderr)
}

/// `#q-a1916b38ef89`: the burst again, on a controller that answers some
/// updates later than the bridge waits for them, and only after the requests
/// sent behind them, as on a machine with no CPU to spare. No rewrite is lost,
/// and none lands twice.
#[test]
fn row_rewrites_with_late_updates_keep_one_row() {
    let bursts = BridgeEditorKind::ALL.map(|kind| {
        let run = Run {
            scenario: Scenario::rapid_row_rewrites_keep_one_row,
            kind,
        };
        let late = (
            agent_doc_controller_io::project_controller::TEST_LATE_REPLICA_UPDATE_EVERY_ENV,
            "3",
        );
        (
            kind,
            std::thread::spawn(move || row_rewrite_burst(&run, LATE_REWRITE_GAP, &[late])),
        )
    });
    let mut failures = Vec::new();
    for (kind, burst) in bursts {
        match burst.join().expect("burst thread") {
            Err(error) => failures.push(format!("{kind}: {error:#}")),
            Ok(stderr) if !stderr.contains("edits acknowledged after a retry") => {
                failures.push(format!(
                    "{kind}: no update was late, which proves nothing: {stderr}"
                ));
            }
            Ok(_) => {}
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Wait out [`QUIET`], then check that the controller, the agent replica and
/// the buffer all hold `expected` and that the bridge sends nothing more.
fn echo_settled(
    project: &Project,
    editor: &mut Editor,
    agent: &mut AgentPeer,
    uri: &str,
    expected: &str,
) -> Result<()> {
    project.converges_to("doc.md", expected)?;
    editor.no_delivery("the buffer already shows the controller text")?;
    project.converges_to("doc.md", expected)?;
    agent.pull()?;
    expect!(
        agent.text() == expected,
        "the agent replica must hold {expected:?}, not {:?}",
        agent.text()
    );
    expect!(
        editor.text(uri) == expected,
        "the buffer must show {expected:?}, not {:?}",
        editor.text(uri)
    );
    Ok(())
}

/// A client reports one applied delivery in several content changes of one
/// `didChange`. The bridge judges the echo by the `didChange` result, so the
/// intermediate buffers are never published as operator input.
fn split_echo_publishes_nothing(run: &Run) -> Result<()> {
    let body = session_doc("split", "# Split\nfrom disk\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let uri = project.uri("doc.md");
    let mut editor = Editor::start(run, &project)?;
    editor.open(&uri, &body)?;
    project.converges_to("doc.md", &body)?;
    let mut agent = AgentPeer::attach(&project, "doc.md")?;

    // An end-of-buffer insert split in two.
    agent.insert_after("from disk\n", "agent line\n")?;
    let delivery = editor.next_delivery()?;
    let edit = editor.accept(&delivery)?;
    expect!(
        edit.start == edit.end && edit.new_text == "agent line\n",
        "the delivery is the end-of-buffer insert: {edit:?}"
    );
    let at = edit.start;
    editor.batch(&uri, &[(at, at, "agent "), (at + 6, at + 6, "line\n")])?;
    let first = session_doc("split", "# Split\nfrom disk\nagent line\n");
    echo_settled(&project, &mut editor, &mut agent, &uri, &first)?;

    // Neovim 0.12's shape: whole appended lines leave one newline too many,
    // and a second change trims it.
    agent.insert_after("agent line\n", "second line\n")?;
    let delivery = editor.next_delivery()?;
    let edit = editor.accept(&delivery)?;
    expect!(
        edit.start == edit.end && edit.new_text == "second line\n",
        "the delivery is the end-of-buffer insert: {edit:?}"
    );
    let at = edit.start;
    editor.batch(&uri, &[(at, at, "second line\n\n"), (at + 12, at + 13, "")])?;
    let second = session_doc("split", "# Split\nfrom disk\nagent line\nsecond line\n");
    echo_settled(&project, &mut editor, &mut agent, &uri, &second)?;
    agent.detach()?;
    editor.bridge.shutdown()
}

/// An operator edit arrives in the same `didChange` as a split echo, before
/// and after it. The echo publishes nothing, and the operator edit reaches
/// the controller once, as a bounded splice.
fn operator_edit_with_echo_survives(run: &Run) -> Result<()> {
    let body = session_doc("mixed", "# Mixed\nalpha\nfrom disk\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let uri = project.uri("doc.md");
    let mut editor = Editor::start(run, &project)?;
    editor.open(&uri, &body)?;
    project.converges_to("doc.md", &body)?;
    let mut agent = AgentPeer::attach(&project, "doc.md")?;

    // The operator types before the split echo.
    agent.insert_after("from disk\n", "agent line\n")?;
    let delivery = editor.next_delivery()?;
    let edit = editor.accept(&delivery)?;
    expect!(
        edit.start == edit.end && edit.new_text == "agent line\n",
        "the delivery is the end-of-buffer insert: {edit:?}"
    );
    let typed = char_offset(editor.text(&uri), "alpha") + 5;
    let at = edit.start + 1;
    editor.batch(
        &uri,
        &[
            (typed, typed, "X"),
            (at, at, "agent "),
            (at + 6, at + 6, "line\n"),
        ],
    )?;
    let first = session_doc("mixed", "# Mixed\nalphaX\nfrom disk\nagent line\n");
    echo_settled(&project, &mut editor, &mut agent, &uri, &first)?;

    // The operator types after the split echo.
    agent.insert_after("agent line\n", "agent two\n")?;
    let delivery = editor.next_delivery()?;
    let edit = editor.accept(&delivery)?;
    expect!(
        edit.start == edit.end && edit.new_text == "agent two\n",
        "the delivery is the end-of-buffer insert: {edit:?}"
    );
    let at = edit.start;
    let typed = char_offset(editor.text(&uri), "alphaX") + 6;
    editor.batch(
        &uri,
        &[
            (at, at, "agent "),
            (at + 6, at + 6, "two\n"),
            (typed, typed, "Y"),
        ],
    )?;
    let second = session_doc(
        "mixed",
        "# Mixed\nalphaXY\nfrom disk\nagent line\nagent two\n",
    );
    echo_settled(&project, &mut editor, &mut agent, &uri, &second)?;
    agent.detach()?;
    editor.bridge.shutdown()
}

/// A client offering `utf-8` gets byte columns both ways on multi-byte text.
fn utf8_position_encoding(run: &Run) -> Result<()> {
    let body = session_doc("utf8", "日本語 ok\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let uri = project.uri("doc.md");
    let profile = ClientProfile {
        position_encodings: vec!["utf-16", "utf-8"],
        ..ClientProfile::typical(run.kind)
    };
    let mut editor = Editor::start_with(
        run,
        &project,
        Path::new(env!("CARGO_BIN_EXE_agent-doc")),
        &[],
        profile,
    )?;
    expect!(
        editor.encoding == Encoding::Utf8,
        "a client offering utf-8 must get it, not {:?}",
        editor.encoding
    );
    editor.open(&uri, &body)?;
    // Byte column 9 is right after `日本語`.
    editor.bridge.notify(
        "textDocument/didChange",
        json!({
            "textDocument": { "uri": uri, "version": 2 },
            "contentChanges": [{
                "range": { "start": { "line": 3, "character": 9 }, "end": { "line": 3, "character": 9 } },
                "text": "!"
            }]
        }),
    )?;
    let typed = session_doc("utf8", "日本語! ok\n");
    let buffer = editor.buffers.get_mut(&uri).unwrap();
    buffer.text = typed.clone();
    buffer.version = 2;
    project.converges_to("doc.md", &typed)?;

    let mut agent = AgentPeer::attach(&project, "doc.md")?;
    agent.insert_before("ok", "AGENT ")?;
    let delivery = editor.next_delivery()?;
    // `ok` starts at byte 11 of the line (`日本語` is 9 bytes, then `! `).
    expect!(
        delivery.edits.len() == 1
            && delivery.edits[0]["range"]["start"] == json!({ "line": 3, "character": 11 })
            && delivery.edits[0]["newText"] == "AGENT ",
        "the delivery must count utf-8 bytes: {delivery:?}"
    );
    let versioned = ClientProfile::typical(run.kind).document_changes;
    expect!(
        delivery.version == versioned.then_some(2),
        "a versioned delivery names the version the bridge last saw: {delivery:?}"
    );
    editor.answer(&delivery)?;
    let converged = session_doc("utf8", "日本語! AGENT ok\n");
    expect!(editor.text(&uri) == converged, "applied wrong text");
    project.converges_to("doc.md", &converged)?;
    agent.detach()?;
    editor.bridge.shutdown()
}

/// The Tree Status code action at a queue row shows the native text through
/// `workspace/executeCommand`.
fn tree_status_action(run: &Run) -> Result<()> {
    let body = session_doc(
        "tree",
        "<!-- agent:queue id=\"main\" -->\n- ~~do [#alpha]~~\n  - ~~step one~~\n- 🚧 [#subagent:beta#1] do [#beta]\n<!-- /agent:queue -->\n",
    );
    let project = Project::new(&[("doc.md", &body)])?;
    let uri = project.uri("doc.md");
    let mut editor = Editor::start(run, &project)?;
    editor.open(&uri, &body)?;
    let answer = editor.bridge.request(
        "textDocument/codeAction",
        json!({
            "textDocument": { "uri": uri },
            "range": { "start": { "line": 3, "character": 0 }, "end": { "line": 3, "character": 0 } },
            "context": { "diagnostics": [], "triggerKind": 1 }
        }),
    )?;
    let actions = answer["result"]
        .as_array()
        .ok_or_else(|| violation(format!("no code actions for a queue row: {answer}")))?;
    let show = actions
        .iter()
        .find(|action| {
            action["title"]
                .as_str()
                .is_some_and(|title| title.starts_with("Agent Doc: Tree Status"))
        })
        .ok_or_else(|| violation(format!("no Tree Status action: {answer}")))?;
    let deletes = actions
        .iter()
        .filter(|action| action["kind"] == "quickfix" && action["edit"].is_object())
        .count();
    expect!(
        deletes == 1,
        "one deletion per deletable subtree (the struck one): {answer}"
    );
    let command = show["command"].clone();
    let text = command["arguments"][0]
        .as_str()
        .unwrap_or_default()
        .to_string();
    expect!(
        text.contains("alpha") && text.contains("beta"),
        "the Tree Status text names every row: {text:?}"
    );
    let executed = editor.bridge.request(
        "workspace/executeCommand",
        json!({ "command": command["command"], "arguments": command["arguments"] }),
    )?;
    expect!(
        executed.get("error").is_none(),
        "executeCommand failed: {executed}"
    );
    let shown = editor
        .bridge
        .wait_for(WAIT, |frame| frame["method"] == "window/showMessage")
        .ok_or_else(|| violation("Tree Status showed nothing".to_string()))?;
    expect!(
        shown["params"]["message"] == text,
        "the shown text must be the native text: {shown}"
    );
    editor.bridge.shutdown()
}

/// `agent-doc/visualTokens` answers the native tokens of the live session
/// buffer as LSP ranges in the negotiated encoding, with `opening_context`
/// on each component close. Other Markdown is `null`.
fn visual_tokens_match_native(run: &Run) -> Result<()> {
    let body = session_doc(
        "visual",
        "# Title\n\n**bold** and *italic*\n\n<!-- agent:queue id=\"main\" -->\n- row [#alpha]\n<!-- /agent:queue -->\n",
    );
    let plain = "# Plain\n**not** a session\n";
    let project = Project::new(&[("doc.md", &body), ("plain.md", plain)])?;
    let uri = project.uri("doc.md");
    let mut editor = Editor::start(run, &project)?;
    editor.open(&uri, &body)?;
    let answer = editor.bridge.request(
        "agent-doc/visualTokens",
        json!({ "textDocument": { "uri": uri } }),
    )?;
    let tokens = answer["result"]
        .as_array()
        .ok_or_else(|| violation(format!("visual tokens were not a list: {answer}")))?;
    let native = agent_doc_syntax::collect_visual_tokens(&body);
    expect!(
        tokens.len() == native.len(),
        "visual token count {} != native {}: {tokens:?}",
        tokens.len(),
        native.len()
    );
    let mut saw_close = false;
    for (token, native) in tokens.iter().zip(native.iter()) {
        let kind = serde_json::to_value(native.kind)?;
        expect!(token["kind"] == kind, "kind {token} != {kind}");
        let (start_line, start_character) = ascii_position(&body, native.start);
        let (end_line, end_character) = ascii_position(&body, native.end);
        expect!(
            token["range"]["start"] == json!({ "line": start_line, "character": start_character })
                && token["range"]["end"] == json!({ "line": end_line, "character": end_character }),
            "range of {kind} must be the negotiated position of the native span: {token}"
        );
        if native.kind == agent_doc_syntax::VisualTokenKind::ComponentClose {
            saw_close = true;
            let context = token["opening_context"].as_str().unwrap_or_default();
            expect!(
                context.contains("queue") && context.contains("main"),
                "a component close must name its opening tag: {token}"
            );
        }
    }
    expect!(saw_close, "the session document has no component close");
    let plain_uri = project.uri("plain.md");
    editor.open(&plain_uri, plain)?;
    let none = editor.bridge.request(
        "agent-doc/visualTokens",
        json!({ "textDocument": { "uri": plain_uri } }),
    )?;
    expect!(
        none.get("error").is_none() && none["result"].is_null(),
        "a buffer outside agent-doc mode has no visual tokens: {none}"
    );
    editor.bridge.shutdown()
}

/// Positions of an ASCII document, which every negotiated encoding counts
/// the same way.
fn ascii_position(text: &str, byte: usize) -> (u64, u64) {
    let mut line = 0u64;
    let mut character = 0u64;
    for (index, ch) in text.char_indices() {
        if index >= byte {
            break;
        }
        if ch == '\n' {
            line += 1;
            character = 0;
        } else {
            character += 1;
        }
    }
    (line, character)
}

/// `workspace/didRenameFiles` moves the buffer and the membership onto the
/// new path before the next splice, which then converges there.
fn document_rename_moves_membership(run: &Run) -> Result<()> {
    // `:file` names a path that is not on disk yet. The controller cannot
    // read it, so it refuses the new registration. The old replica must stay,
    // and a splice on the old URI must still converge.
    {
        let body = session_doc("rename-missing", "keep\n");
        let project = Project::new(&[("doc.md", &body)])?;
        let old = project.uri("doc.md");
        let missing = project.uri("missing.md");
        let mut editor = Editor::start(run, &project)?;
        editor.open(&old, &body)?;
        project.converges_to("doc.md", &body)?;
        editor.bridge.notify(
            "workspace/didRenameFiles",
            json!({ "files": [{ "oldUri": old, "newUri": missing }] }),
        )?;
        editor.barrier(&old)?;
        editor.type_after(&old, "keep", "!")?;
        project.converges_to("doc.md", &session_doc("rename-missing", "keep!\n"))?;
        editor.bridge.shutdown()?;
    }

    // Neovim flushes the next splice under the new URI. `:file` does not
    // create the file, and didChange already names the renamed buffer. The
    // splice has to converge on the registration that stayed open.
    {
        let body = session_doc("rename-new-uri", "keep\n");
        let project = Project::new(&[("doc.md", &body)])?;
        let old = project.uri("doc.md");
        let missing = project.uri("missing.md");
        let mut editor = Editor::start(run, &project)?;
        editor.open(&old, &body)?;
        project.converges_to("doc.md", &body)?;
        editor.bridge.notify(
            "workspace/didRenameFiles",
            json!({ "files": [{ "oldUri": old, "newUri": missing }] }),
        )?;
        editor.barrier(&old)?;
        let version = editor.buffers.get(&old).context("old buffer")?.version;
        editor.buffers.insert(
            missing.clone(),
            Buffer {
                text: body.clone(),
                version,
            },
        );
        editor.type_after(&missing, "keep", "!")?;
        project.converges_to("doc.md", &session_doc("rename-new-uri", "keep!\n"))?;

        // A relaunch must reseed the editor buffer, not the rename-time
        // snapshot, and the new URI has to keep publishing on the old
        // registration. The idle pull does this without another keystroke.
        let pid = project.controller_pid()?;
        let killed = Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status()?;
        anyhow::ensure!(killed.success(), "could not kill controller {pid}");
        let deadline = Instant::now() + WAIT;
        while Path::new(&format!("/proc/{pid}")).exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        let kept = session_doc("rename-new-uri", "keep!\n");
        project.converges_to("doc.md", &kept)?;
        editor.type_after(&missing, "keep!", "x")?;
        project.converges_to("doc.md", &session_doc("rename-new-uri", "keep!x\n"))?;
        editor.bridge.shutdown()?;
    }

    // Closing the renamed buffer is a didClose of the new URI. The
    // registration stayed on the old path, so that close has to park it.
    // Reopening the file then reconciles to the canonical text. Leaving the
    // registration in place shows the stale disk bytes and never projects.
    {
        let body = session_doc("rename-close", "keep\n");
        let project = Project::new(&[("doc.md", &body)])?;
        let old = project.uri("doc.md");
        let missing = project.uri("missing.md");
        let mut editor = Editor::start(run, &project)?;
        editor.open(&old, &body)?;
        project.converges_to("doc.md", &body)?;
        editor.bridge.notify(
            "workspace/didRenameFiles",
            json!({ "files": [{ "oldUri": old, "newUri": missing }] }),
        )?;
        editor.barrier(&old)?;
        let version = editor.buffers.get(&old).context("old buffer")?.version;
        editor.buffers.insert(
            missing.clone(),
            Buffer {
                text: body.clone(),
                version,
            },
        );
        editor.type_after(&missing, "keep", "!")?;
        let kept = session_doc("rename-close", "keep!\n");
        project.converges_to("doc.md", &kept)?;
        editor.close(&missing)?;
        let disk = std::fs::read_to_string(project.file("doc.md"))?;
        editor.open(&old, &disk)?;
        editor.receive_until(&old, &kept)?;
        editor.bridge.shutdown()?;
    }

    // Neovim's :w after :file onto a missing path sends didClose of the
    // original name, then didOpen of the new name. The file exists by then.
    // That close must register the new path and retire the old one in the
    // same turn. Parking the old URI leaves it on the liveness plane, and
    // the didOpen forks a second replica.
    {
        let body = session_doc("rename-save", "keep\n");
        let project = Project::new(&[("doc.md", &body)])?;
        let old = project.uri("doc.md");
        let missing = project.uri("missing.md");
        let mut editor = Editor::start(run, &project)?;
        editor.open(&old, &body)?;
        project.converges_to("doc.md", &body)?;
        editor.bridge.notify(
            "workspace/didRenameFiles",
            json!({ "files": [{ "oldUri": old, "newUri": missing }] }),
        )?;
        editor.barrier(&old)?;
        let version = editor.buffers.get(&old).context("old buffer")?.version;
        editor.buffers.insert(
            missing.clone(),
            Buffer {
                text: body.clone(),
                version,
            },
        );
        editor.type_after(&missing, "keep", "!")?;
        let kept = session_doc("rename-save", "keep!\n");
        project.converges_to("doc.md", &kept)?;
        std::fs::write(project.file("missing.md"), &kept)?;
        editor.bridge.notify(
            "textDocument/didClose",
            json!({ "textDocument": { "uri": old } }),
        )?;
        editor.bridge.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": missing,
                    "languageId": "markdown",
                    "version": 0,
                    "text": kept,
                }
            }),
        )?;
        editor.buffers.insert(
            missing.clone(),
            Buffer {
                text: kept.clone(),
                version: 0,
            },
        );
        editor.did_save(&missing, &kept)?;
        editor.barrier(&missing)?;
        let deadline = Instant::now() + Duration::from_millis(400);
        let mut old_live = project.plane_registrations("doc.md")?;
        while !old_live.is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
            old_live = project.plane_registrations("doc.md")?;
        }
        if run
            .kind
            .capabilities()
            .contains(&OPERATOR_TEXT_AUTHORITY_CAPABILITY)
        {
            expect!(
                old_live.is_empty(),
                "a save after a missing-path :file must retire the old path once the new file exists, not leave it parked: {old_live:?}"
            );
        }
        // Neovim's save didOpen resets the buffer version to 0. A peer write
        // must still project. This repro expects that and is not the fix.
        // The didOpen above reset the buffer version to 0. A peer write has
        // to project at that version: the registration must have adopted it.
        // A local keystroke would publish a didChange and hide a stale one.
        let mut peer = AgentPeer::attach(&project, "missing.md")?;
        peer.insert_after("keep!", "Z")?;
        editor.receive_until(&missing, &session_doc("rename-save", "keep!Z\n"))?;
        peer.detach()?;
        editor.type_after(&missing, "keep!", "x")?;
        project.converges_to("missing.md", &session_doc("rename-save", "keep!xZ\n"))?;
        editor.bridge.shutdown()?;
    }

    // A peer edit the replica already holds, and the editor has not applied,
    // must survive :file. The new path's registration has to project it.
    // Bootstrapping that path from its stale bytes and retiring the old
    // replica drops the edit.
    {
        let body = session_doc("rename-peer", "keep\n");
        let canonical = session_doc("rename-peer", "keepZ\n");
        let project = Project::new(&[("doc.md", &body)])?;
        std::fs::write(project.file("moved.md"), &body)?;
        let old = project.uri("doc.md");
        let new = project.uri("moved.md");
        let mut editor = Editor::start(run, &project)?;
        editor.open(&old, &body)?;
        project.converges_to("doc.md", &body)?;
        let mut peer = AgentPeer::attach(&project, "doc.md")?;
        peer.insert_after("keep", "Z")?;
        let inflight = editor.next_delivery()?;
        expect!(
            inflight.edits.iter().any(|edit| edit["newText"] == "Z"),
            "the replica must project the peer insert before the rename: {inflight:?}"
        );
        editor.bridge.notify(
            "workspace/didRenameFiles",
            json!({ "files": [{ "oldUri": old, "newUri": new }] }),
        )?;
        let buffer = editor
            .buffers
            .remove(&old)
            .context("the renamed buffer left the editor map")?;
        editor.buffers.insert(new.clone(), buffer);
        editor
            .bridge
            .respond(&inflight.id, json!({ "applied": false }))?;
        editor.barrier(&new)?;
        editor.receive_until(&new, &canonical)?;
        project.converges_to("moved.md", &canonical)?;
        peer.detach()?;
        editor.bridge.shutdown()?;
    }

    let body = session_doc("rename", "keep\n");
    let project = Project::new(&[("doc.md", &body)])?;
    std::fs::write(project.file("moved.md"), &body)?;
    let old = project.uri("doc.md");
    let new = project.uri("moved.md");
    let mut editor = Editor::start(run, &project)?;
    editor.open(&old, &body)?;
    editor.bridge.notify(
        "workspace/didRenameFiles",
        json!({ "files": [{ "oldUri": old, "newUri": new }] }),
    )?;
    let buffer = editor
        .buffers
        .remove(&old)
        .context("the renamed buffer left the editor map")?;
    editor.buffers.insert(new.clone(), buffer);
    editor.type_after(&new, "keep", "!")?;
    let typed = session_doc("rename", "keep!\n");
    expect!(
        editor.text(&new) == typed,
        "the editor buffer did not take the splice"
    );
    project.converges_to("moved.md", &typed)?;
    editor.bridge.shutdown()
}

/// A kind that advertises `peer_replica_pull_v1` asks the controller which
/// of its registrations lack a replica. A kind that does not advertise it
/// never asks. The ask is the proof: after a controller kill the membership
/// loss path usually heals before a missing hub can be observed.
fn peer_replica_pull_rebuilds(run: &Run) -> Result<()> {
    let body = session_doc("pull", "keep\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let uri = project.uri("doc.md");
    let mut editor = Editor::start(run, &project)?;
    editor.open(&uri, &body)?;
    let advertises = run
        .kind
        .capabilities()
        .contains(&PEER_REPLICA_PULL_CAPABILITY);
    if advertises {
        let line = editor
            .bridge
            .stderr_line("peer replica pull asked", WAIT)
            .ok_or_else(|| {
                violation(format!(
                    "{kind} never asked for a peer replica pull",
                    kind = run.kind
                ))
            })?;
        expect!(
            line.contains("missing="),
            "the ask must name how many replicas were missing: {line}"
        );
    } else {
        let line = editor
            .bridge
            .stderr_line("peer replica pull asked", Duration::from_millis(800));
        expect!(
            line.is_none(),
            "{kind} must not ask for a peer replica pull: {line:?}",
            kind = run.kind
        );
    }
    editor.type_after(&uri, "keep", "!")?;
    project.converges_to("doc.md", &session_doc("pull", "keep!\n"))?;
    editor.bridge.shutdown()
}

/// `agent-doc/queueView` answers the JSON `agent_doc_queue_view_json` answers
/// for the live buffer, unsaved rows included, for the default lens and a
/// named one; a bad lens is `InvalidParams`, and a Markdown buffer outside
/// agent-doc mode gets `null`.
fn queue_view_matches_native(run: &Run) -> Result<()> {
    let body = session_doc(
        "view",
        "<!-- agent:queue id=\"main\" -->\n- do the first thing [#alpha]\n<!-- /agent:queue -->\n",
    );
    let plain = "# Plain\n<!-- agent:queue id=\"main\" -->\n- not a session [#gamma]\n<!-- /agent:queue -->\n";
    let project = Project::new(&[("doc.md", &body), ("plain.md", plain)])?;
    let uri = project.uri("doc.md");
    let mut editor = Editor::start(run, &project)?;
    editor.open(&uri, &body)?;
    editor.type_before(&uri, "<!-- /agent:queue -->", "- an unsaved row [#beta]\n")?;
    let live = editor.text(&uri).to_string();
    for options in [
        None,
        Some(json!({ "states": ["all"], "group_by": "queue", "width": 40 })),
    ] {
        let mut params = json!({ "textDocument": { "uri": uri } });
        if let Some(options) = &options {
            params["options"] = options.clone();
        }
        let answer = editor.bridge.request("agent-doc/queueView", params)?;
        let native: Value = serde_json::from_str(&agent_doc_queue::queue_view::queue_view_json(
            &live,
            &options.as_ref().map(Value::to_string).unwrap_or_default(),
        )?)?;
        expect!(
            answer["result"] == native,
            "the queue view for {options:?} must be the native view of the live buffer:\n{}\nnative:\n{}",
            answer["result"],
            native
        );
        expect!(
            native["text"]
                .as_str()
                .is_some_and(|text| text.contains("unsaved row")),
            "the live buffer's unsaved row is in the view: {native}"
        );
    }
    expect!(
        !std::fs::read_to_string(project.file("doc.md"))?.contains("unsaved row"),
        "the row must stay unsaved: the view reads the buffer, not the file"
    );
    let invalid = editor.bridge.request(
        "agent-doc/queueView",
        json!({ "textDocument": { "uri": uri }, "options": { "states": ["sideways"] } }),
    )?;
    expect!(
        invalid["error"]["code"] == -32602,
        "an unknown lens is InvalidParams: {invalid}"
    );
    let plain_uri = project.uri("plain.md");
    editor.open(&plain_uri, plain)?;
    let none = editor.bridge.request(
        "agent-doc/queueView",
        json!({ "textDocument": { "uri": plain_uri } }),
    )?;
    expect!(
        none.get("error").is_none() && none["result"].is_null(),
        "a buffer outside agent-doc mode has no queue view: {none}"
    );
    editor.bridge.shutdown()
}

/// The bridge answers `textDocument/inlayHint` with the native glyph and
/// tooltip of every queue row of the live buffer, unsaved rows included, and
/// `textDocument/foldingRange` with each closed subtree below its row
/// (`editors/SPEC.md` section 11, `#queuetreegutter`).
fn queue_tree_glyphs_and_folds(run: &Run) -> Result<()> {
    let body = session_doc("glyphs", QUEUE_TREE_BODY);
    let project = Project::new(&[("doc.md", &body)])?;
    let uri = project.uri("doc.md");
    let mut editor = Editor::start(run, &project)?;
    editor.open(&uri, &body)?;
    editor.type_before(
        &uri,
        "<!-- /agent:queue -->",
        "- an unsaved row [#q-beta]\n",
    )?;
    let live = editor.text(&uri).to_string();
    let tree = agent_doc_queue::queue_tree::queue_tree(
        &live,
        &agent_doc_queue::queue_tree::QueueTreeOptions::default(),
    )?;
    let lines = live.lines().count();
    let hints = editor.bridge.request(
        "textDocument/inlayHint",
        json!({
            "textDocument": { "uri": uri },
            "range": { "start": { "line": 0, "character": 0 }, "end": { "line": lines, "character": 0 } }
        }),
    )?;
    let shown = hints["result"]
        .as_array()
        .context("inlayHint answered no list")?
        .iter()
        .map(|hint| {
            (
                hint["position"]["line"].as_u64().unwrap_or(u64::MAX) as usize,
                hint["label"].as_str().unwrap_or_default().to_string(),
                hint["tooltip"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect::<Vec<_>>();
    let native = tree
        .nodes
        .iter()
        .map(|node| {
            (
                node.line - 1,
                node.glyph.clone(),
                format!("agent-doc queue: {}", node.tooltip),
            )
        })
        .collect::<Vec<_>>();
    expect!(
        shown == native && shown.len() == 4,
        "the inlay hints must be the native glyph of every row of the live buffer: {shown:?}, native {native:?}"
    );
    let folds = editor.bridge.request(
        "textDocument/foldingRange",
        json!({ "textDocument": { "uri": uri } }),
    )?;
    let shown = folds["result"]
        .as_array()
        .context("foldingRange answered no list")?
        .iter()
        .map(|fold| {
            (
                fold["startLine"].as_u64().unwrap_or(u64::MAX) as usize,
                fold["endLine"].as_u64().unwrap_or(u64::MAX) as usize,
            )
        })
        .collect::<Vec<_>>();
    let native = tree
        .nodes
        .iter()
        .filter(|node| node.closed && node.end_line > node.line)
        .map(|node| (node.line - 1, node.end_line - 1))
        .collect::<Vec<_>>();
    expect!(
        shown == native && shown.len() == 1,
        "the folding ranges must be the closed subtrees of the live buffer: {shown:?}, native {native:?}"
    );
    editor.bridge.shutdown()
}

/// A queue with one closed row that has a subtree and one open row.
const QUEUE_TREE_BODY: &str = concat!(
    "# Glyphs\n",
    "<!-- agent:queue id=\"main\" -->\n",
    "- ### ~~Ship alpha [#q-alpha]~~\n",
    "  - ~~step one~~\n",
    "- ### Fix gamma [#q-gamma]\n",
    "<!-- /agent:queue -->\n",
);

/// An agent's complete response is saved through `agent-doc/persistCurrent`:
/// the controller stages the native save of the exact revision, the bridge
/// asks only while the buffer shows it (same version, hash and length), and
/// the client's save is the exact-disk proof the write waits for.
fn persist_current_exact(run: &Run) -> Result<()> {
    let body = session_doc(
        "persist",
        "# Persist\n\n<!-- agent:exchange -->\nWhat is the answer?\n<!-- /agent:exchange -->\n",
    );
    let project = Project::new(&[("doc.md", &body)])?;
    let uri = project.uri("doc.md");
    let file = project.file("doc.md");
    let mut editor = Editor::start_with(
        run,
        &project,
        Path::new(env!("CARGO_BIN_EXE_agent-doc")),
        &[],
        ClientProfile::with_extensions(run.kind),
    )?;
    editor.open(&uri, &body)?;
    project.converges_to("doc.md", &body)?;
    let mut write = AgentWrite::start(&project, "doc.md", "Forty-two.")?;
    let mut asked = 0;
    let deadline = Instant::now() + WAIT * 2;
    let status = loop {
        if let Some(status) = write.finished()? {
            break status;
        }
        if Instant::now() >= deadline {
            return Err(violation(format!(
                "the agent write never finished; asked to persist {asked} times; stderr:\n{}",
                write.stderr()
            )));
        }
        let Some(frame) = editor.bridge.wait_for(Duration::from_millis(200), |frame| {
            frame["method"] == "workspace/applyEdit"
                || frame["method"] == "agent-doc/persistCurrent"
        }) else {
            continue;
        };
        if frame["method"] == "workspace/applyEdit" {
            let delivery = parse_delivery(&frame)?;
            editor.answer(&delivery)?;
            continue;
        }
        let params: PersistCurrentParams = serde_json::from_value(frame["params"].clone())
            .map_err(|error| violation(format!("malformed persistCurrent {frame}: {error}")))?;
        let buffer = &editor.buffers[&uri];
        expect!(
            params.text_document.uri == uri
                && params.text_document.version == Some(buffer.version)
                && params.expected_content_length == buffer.text.len()
                && params.expected_content_hash == agent_doc_hash::content_hash(&buffer.text),
            "persistCurrent must name the exact buffer it asks to save: {params:?} for version {} {:?}",
            buffer.version,
            buffer.text
        );
        editor.save(&uri, &file)?;
        editor
            .bridge
            .respond(&frame["id"], json!({ "outcome": "saved" }))?;
        asked += 1;
    };
    expect!(
        status.success(),
        "the agent write must finish once the bridge client saved: {status:?}\n{}",
        write.stderr()
    );
    expect!(asked >= 1, "the bridge never asked its client to persist");
    let text = editor.text(&uri).to_string();
    expect!(
        text.contains("Forty-two.") && std::fs::read_to_string(&file)? == text,
        "the disk must hold the saved buffer with the response: {text:?}"
    );
    let ops = project.ops_log();
    expect!(
        ops.contains("retained_persistence_bridge_save_requested"),
        "the controller never staged a bridge save:\n{ops}"
    );
    editor.bridge.shutdown()
}

/// The capabilities a bridge of `kind` names on the liveness plane: its
/// column, with `lazily_transport_receipts_v1` only while the client answers
/// `agent-doc/persistCurrent`.
fn plane_capabilities(kind: BridgeEditorKind, persist_current: bool) -> Vec<String> {
    kind.capabilities()
        .iter()
        .filter(|capability| {
            persist_current || **capability != LAZILY_TRANSPORT_RECEIPTS_CAPABILITY
        })
        .map(|capability| capability.to_string())
        .collect()
}

/// `EDITOR-API.md` section 3.8: a kind whose column advertises
/// `operator_text_authority_v1` holds the document on the reliable-sync
/// liveness plane while it is attached, as a native plugin does: one live
/// registration naming the bridge's pid, kind, replica identity and column.
/// `didClose` retires it, a reopen registers again, and a bridge that dies
/// without a word is retired by the controller's process-exit watcher. A kind
/// whose column is staged never registers, so the authority fence never reads
/// a registration without the capability.
fn liveness_membership_published(run: &Run) -> Result<()> {
    let body = session_doc("liveness", "# Liveness\none\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let uri = project.uri("doc.md");
    let mut editor = Editor::start(run, &project)?;
    editor.open(&uri, &body)?;
    project.converges_to("doc.md", &body)?;
    if !run
        .kind
        .capabilities()
        .contains(&OPERATOR_TEXT_AUTHORITY_CAPABILITY)
    {
        editor.barrier(&uri)?;
        std::thread::sleep(QUIET);
        let live = project.plane_registrations("doc.md")?;
        expect!(
            live.is_empty(),
            "{} does not advertise {OPERATOR_TEXT_AUTHORITY_CAPABILITY}, so it must not register: {live:?}",
            run.kind
        );
        return editor.bridge.shutdown();
    }
    let pid = u64::from(editor.bridge.pid());
    let prefix = format!("{}:{pid}:", run.kind.identity_prefix());
    let expected = plane_capabilities(run.kind, false);
    let live = project.wait_plane("doc.md", "the attached bridge never registered", |live| {
        !live.is_empty()
    })?;
    expect!(
        live.len() == 1
            && live[0].pid == pid
            && live[0].editor_kind == run.kind.as_str()
            && live[0].editor_id.starts_with(&prefix)
            && live[0].capabilities == expected,
        "the plane must hold one registration of pid {pid}, {}, {prefix}* and {expected:?}: {live:?}",
        run.kind
    );
    editor.close(&uri)?;
    project.wait_plane(
        "doc.md",
        "didClose never retired the registration",
        |live| live.is_empty(),
    )?;
    editor.open(&uri, &body)?;
    project.wait_plane("doc.md", "a reopen never registered again", |live| {
        live.len() == 1 && live[0].pid == pid
    })?;
    editor.bridge.kill()?;
    project.wait_plane(
        "doc.md",
        "a killed bridge's registration was never retired",
        |live| live.is_empty(),
    )?;
    Ok(())
}

/// `EDITOR-API.md` section 3.8: a kind whose column advertises
/// `lazily_transport_receipts_v1` answers each `agent-doc/persistCurrent`
/// with a typed receipt the controller records for that exact revision: a
/// `deferred` answer, then a `saved` one once the client saved. While the
/// receipt is owed the save is `awaiting_receipt`, never a delivery failure
/// that asks the operator to inspect an endpoint. A kind without the
/// capability sends no receipt.
fn persist_receipt_recorded(run: &Run) -> Result<()> {
    let body = session_doc(
        "receipt",
        "# Receipt\n\n<!-- agent:exchange -->\nWhat is the answer?\n<!-- /agent:exchange -->\n",
    );
    let project = Project::new(&[("doc.md", &body)])?;
    let uri = project.uri("doc.md");
    let file = project.file("doc.md");
    let mut editor = Editor::start_with(
        run,
        &project,
        Path::new(env!("CARGO_BIN_EXE_agent-doc")),
        &[],
        ClientProfile::with_extensions(run.kind),
    )?;
    editor.open(&uri, &body)?;
    project.converges_to("doc.md", &body)?;
    let receipts_advertised = run
        .kind
        .capabilities()
        .contains(&LAZILY_TRANSPORT_RECEIPTS_CAPABILITY);
    if receipts_advertised {
        let expected = plane_capabilities(run.kind, true);
        project.wait_plane(
            "doc.md",
            "a bridge whose client saves on request must name receipts on the plane",
            |live| live.len() == 1 && live[0].capabilities == expected,
        )?;
    }
    let mut write = AgentWrite::start(&project, "doc.md", "Forty-two.")?;
    let mut answers = Vec::new();
    let deadline = Instant::now() + WAIT * 2;
    let status = loop {
        if let Some(status) = write.finished()? {
            break status;
        }
        if Instant::now() >= deadline {
            return Err(violation(format!(
                "the agent write never finished; answered {answers:?}; stderr:\n{}",
                write.stderr()
            )));
        }
        let Some(frame) = editor.bridge.wait_for(Duration::from_millis(200), |frame| {
            frame["method"] == "workspace/applyEdit"
                || frame["method"] == "agent-doc/persistCurrent"
        }) else {
            continue;
        };
        if frame["method"] == "workspace/applyEdit" {
            let delivery = parse_delivery(&frame)?;
            editor.answer(&delivery)?;
            continue;
        }
        let params: PersistCurrentParams = serde_json::from_value(frame["params"].clone())
            .map_err(|error| violation(format!("malformed persistCurrent {frame}: {error}")))?;
        // The first request is deferred, as a client at a conflict prompt
        // defers it; the controller asks again.
        let outcome = if answers.is_empty() {
            "deferred"
        } else {
            editor.save(&uri, &file)?;
            "saved"
        };
        editor
            .bridge
            .respond(&frame["id"], json!({ "outcome": outcome }))?;
        answers.push((outcome, params.expected_content_hash));
    };
    expect!(
        status.success(),
        "the agent write must finish once the bridge client saved: {status:?}\n{}",
        write.stderr()
    );
    expect!(
        answers.len() >= 2,
        "the controller never asked again after a deferred answer: {answers:?}"
    );
    let identity = format!("identity={}:", run.kind.identity_prefix());
    let ops = project.ops_log();
    let receipts = ops
        .lines()
        .filter(|line| {
            line.contains("controller_crdt_replica_persist_receipt") && line.contains(&identity)
        })
        .collect::<Vec<_>>();
    if !receipts_advertised {
        expect!(
            receipts.is_empty(),
            "{} does not advertise {LAZILY_TRANSPORT_RECEIPTS_CAPABILITY}, so it must send no receipt: {receipts:?}",
            run.kind
        );
        return editor.bridge.shutdown();
    }
    for (outcome, hash) in &answers {
        let content_hash = format!("content_hash={hash}");
        let outcome_field = format!("outcome={outcome}");
        expect!(
            receipts.iter().any(|line| line.contains(&content_hash)
                && line.contains(&outcome_field)
                && line.contains("recorded=true")),
            "the controller never recorded the {outcome} receipt for {hash}: {receipts:?}"
        );
    }
    let inspected = ops
        .lines()
        .filter(|line| {
            line.contains("editor_projection_persistence_pending")
                && line.contains("save_diagnosis=no_live_registration")
        })
        .collect::<Vec<_>>();
    expect!(
        inspected.is_empty(),
        "a joined bridge's save must never read as no live registration: {inspected:?}"
    );
    expect!(
        ops.contains("save_diagnosis=awaiting_receipt:1")
            || ops.contains("native_editor_save_request_bridge"),
        "the save never routed through the bridge's receipt:\n{ops}"
    );
    editor.bridge.shutdown()
}

/// `agent-doc/caret` publishes the caret, and a selection while one is
/// active, as the replica's presence in code points of the buffer.
fn caret_presence_published(run: &Run) -> Result<()> {
    let body = session_doc(
        "presence",
        "# Presence\n日本語 the caret line\nsecond line\n",
    );
    let project = Project::new(&[("doc.md", &body)])?;
    let uri = project.uri("doc.md");
    let mut editor = Editor::start(run, &project)?;
    editor.open(&uri, &body)?;
    editor.settle(&project, "doc.md", &uri)?;
    let agent = AgentPeer::attach(&project, "doc.md")?;
    let text = editor.text(&uri).to_string();
    let encoding = editor.encoding;
    let caret = char_offset(&text, "caret");
    let second = char_offset(&text, "second");
    editor.bridge.notify(
        "agent-doc/caret",
        json!({
            "textDocument": { "uri": uri },
            "position": position_of(&text, caret, encoding),
            "selection": {
                "start": position_of(&text, second, encoding),
                "end": position_of(&text, second + 6, encoding)
            }
        }),
    )?;
    let at = |offset: usize| u32::try_from(offset).ok();
    agent.presence_becomes(
        run.kind.as_str(),
        Presence {
            cursor: at(caret),
            selection: Some((at(second).unwrap(), at(second + 6).unwrap())),
        },
    )?;
    // The caret moves on and the selection ends.
    let line = char_offset(&text, "line\nsecond");
    editor.bridge.notify(
        "agent-doc/caret",
        json!({ "textDocument": { "uri": uri }, "position": position_of(&text, line, encoding) }),
    )?;
    agent.presence_becomes(
        run.kind.as_str(),
        Presence {
            cursor: at(line),
            selection: None,
        },
    )?;
    agent.detach()?;
    editor.bridge.shutdown()
}

/// `agent-doc/documentState` reports a session buffer attached, a delivery
/// pending until the editor applies it, and the buffer detached once it
/// leaves agent-doc mode; a Markdown buffer that never was a session gets
/// none.
fn document_state_reports_attachment(run: &Run) -> Result<()> {
    let body = session_doc("state", "# State\none\n");
    let plain = "# Plain\nnotes\n";
    let project = Project::new(&[("doc.md", &body), ("plain.md", plain)])?;
    let uri = project.uri("doc.md");
    let plain_uri = project.uri("plain.md");
    let mut editor = Editor::start_with(
        run,
        &project,
        Path::new(env!("CARGO_BIN_EXE_agent-doc")),
        &[],
        ClientProfile::with_extensions(run.kind),
    )?;
    let expect_state = |editor: &mut Editor, attachment: &str, delivery: &str| -> Result<()> {
        editor
            .bridge
            .wait_for(WAIT, |frame| {
                frame["method"] == "agent-doc/documentState"
                    && frame["params"]["textDocument"]["uri"] == uri
                    && frame["params"]["attachment"] == attachment
                    && frame["params"]["delivery"] == delivery
                    && frame["params"]["editorKind"] == run.kind.as_str()
            })
            .map(drop)
            .ok_or_else(|| {
                violation(format!(
                    "no documentState {attachment}/{delivery} for {uri}; the bridge sent {:?}",
                    editor.bridge.unsolicited()
                ))
            })
    };
    editor.open(&uri, &body)?;
    expect_state(&mut editor, "attached", "idle")?;
    editor.open(&plain_uri, plain)?;
    editor.type_after(&plain_uri, "notes\n", "typed\n")?;

    let mut agent = AgentPeer::attach(&project, "doc.md")?;
    agent.insert_after("one\n", "agent line\n")?;
    let delivery = editor.next_delivery()?;
    expect_state(&mut editor, "attached", "pending")?;
    editor.answer(&delivery)?;
    expect_state(&mut editor, "attached", "idle")?;

    // Emptying the session marker leaves agent-doc mode.
    editor.delete(&uri, "state")?;
    expect_state(&mut editor, "detached", "idle")?;
    editor.barrier(&plain_uri)?;
    let plain_states = editor
        .bridge
        .unsolicited()
        .into_iter()
        .filter(|frame| {
            frame["method"] == "agent-doc/documentState"
                && frame["params"]["textDocument"]["uri"] == plain_uri
        })
        .collect::<Vec<_>>();
    expect!(
        plain_states.is_empty(),
        "a buffer that never was a session gets no documentState: {plain_states:?}"
    );
    agent.detach()?;
    editor.bridge.shutdown()
}

/// [`L1::AwaitsMessage`]: the proposed message is neither served nor sent.
fn awaits_message(run: &Run) -> Result<()> {
    let L1::AwaitsMessage(message) = run.scenario.l1() else {
        unreachable!("awaits_message runs only for L1::AwaitsMessage");
    };
    let body = session_doc("awaits", "# Awaits\none\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let uri = project.uri("doc.md");
    let mut editor = Editor::start(run, &project)?;
    editor.open(&uri, &body)?;
    editor.type_after(&uri, "one\n", "two\n")?;
    editor.save(&uri, &project.file("doc.md"))?;
    let answer = editor
        .bridge
        .request(message, json!({ "textDocument": { "uri": uri } }))?;
    expect!(
        answer["error"]["code"] == -32601,
        "{message} is proposed, so the bridge must answer method-not-found: {answer}"
    );
    std::thread::sleep(QUIET);
    let sent = editor.bridge.unsolicited();
    expect!(
        sent.iter().all(|frame| frame["method"] != message),
        "the bridge sent proposed {message}: {sent:?}"
    );
    editor.bridge.shutdown()
}

// ---------------------------------------------------------------------------
// L2: client conformance (EDITOR-API.md section 5.1). A real editor runs its
// real client package against the real bridge and controller.
// ---------------------------------------------------------------------------

/// What the L2 runner does with one scenario for one client.
#[derive(Clone, Copy)]
enum L2 {
    /// The client's harness drives the scenario, and it must pass.
    Client(Case),
    /// Not driven at L2 yet, and why. A capability the scenario proves cannot
    /// graduate in the client's `plugin-parity.tsv` column meanwhile.
    NotYet(&'static str),
}

/// One client's L2 table: one disposition per scenario (an exhaustive
/// match), and one `<module>::<id>` test per driven scenario. The tests need
/// the editor, so they are ignored in the ordinary suite; `make
/// editor-conformance` runs them when the editor is on `PATH` and reports
/// them skipped otherwise.
macro_rules! l2_table {
    (
        $table:ident, $module:ident, $kind:ident, $ignore:literal,
        client { $($id:ident => $case:expr,)* }
        not_yet { $($waiting:ident => $why:expr,)* }
    ) => {
        fn $table(scenario: Scenario) -> L2 {
            match scenario {
                $(Scenario::$id => L2::Client($case),)*
                $(Scenario::$waiting => L2::NotYet($why),)*
            }
        }

        mod $module {
            $(
                #[test]
                #[ignore = $ignore]
                fn $id() {
                    super::run_l2(super::Scenario::$id, super::BridgeEditorKind::$kind);
                }
            )*
        }
    };
}

l2_table! {
    nvim_l2, l2_nvim, Nvim, "L2 needs nvim: run by `make editor-conformance`",
    client {
        attach_bootstrap_from_canonical => l2_attach_bootstrap_from_canonical,
        non_session_markdown_noop => l2_non_session_markdown_noop,
        concurrent_edits_converge => l2_concurrent_edits_converge,
        deleted_text_not_resurrected => l2_deleted_text_not_resurrected,
        queue_claim_markers_roundtrip => l2_queue_claim_markers_roundtrip,
        caret_outside_edit_stable => l2_caret_outside_edit_stable,
        background_delivery_focus_neutral => l2_background_delivery_focus_neutral,
        save_projects_exact_revision => l2_save_projects_exact_revision,
        command_actions_invoke_cli => l2_command_actions_invoke_cli,
        capabilities_match_parity => l2_capabilities_match_parity,
        local_edit_bounded_splice => l2_local_edit_bounded_splice,
        rapid_row_rewrites_keep_one_row => l2_rapid_row_rewrites_keep_one_row,
        utf8_position_encoding => l2_utf8_position_encoding,
        operator_edit_survives_client_reload => l2_operator_edit_survives_client_reload,
        controller_restart_self_heal => l2_controller_restart_self_heal,
        divergent_history_reregister => l2_divergent_history_reregister,
        queue_view_matches_native => l2_queue_view_matches_native,
        persist_current_exact => l2_persist_current_exact,
        caret_presence_published => l2_caret_presence_published,
        document_state_reports_attachment => l2_document_state_reports_attachment,
        third_party_disk_change_not_adopted => l2_third_party_disk_change_not_adopted,
        session_actions_invoke_cli => l2_session_actions_invoke_cli,
        terminal_attach_outside_tmux => l2_terminal_attach_outside_tmux,
        claim_artifact_invokes_cli => l2_claim_artifact_invokes_cli,
        action_menu_invokes_actions => l2_action_menu_invokes_actions,
        queue_tree_glyphs_and_folds => l2_queue_tree_glyphs_and_folds,
        liveness_membership_published => l2_liveness_membership_published,
        persist_receipt_recorded => l2_persist_receipt_recorded,
        tree_status_action => l2_tree_status_action,
        visual_tokens_match_native => l2_visual_tokens_match_native,
        document_rename_moves_membership => l2_document_rename_moves_membership,
        peer_replica_pull_rebuilds => l2_peer_replica_pull_rebuilds,
        claim_new_pane_on_cross_session_reject => l2_claim_new_pane_on_cross_session_reject,
        nvim_surface_and_notices => l2_nvim_surface_and_notices,
    }
    not_yet {
        operator_edit_survives_binary_replacement => "the handoff is bridge-internal and proven at L1; an L2 case would add a binary swap under a live Neovim",
        split_echo_publishes_nothing => "the echo shape is scripted at L1; the Neovim client sends an end-of-buffer insert as one change (EDITOR-API.md section 5.1)",
        operator_edit_with_echo_survives => "the echo shape is scripted at L1; a headless Neovim cannot place a keystroke inside the event-loop turn that applies a delivery",
    }
}

l2_table! {
    emacs_l2, l2_emacs, Emacs, "L2 needs emacs 29+: run by `make editor-conformance`",
    client {
        attach_bootstrap_from_canonical => l2_attach_bootstrap_from_canonical,
        non_session_markdown_noop => l2_non_session_markdown_noop,
        concurrent_edits_converge => l2_concurrent_edits_converge,
        deleted_text_not_resurrected => l2_deleted_text_not_resurrected,
        queue_claim_markers_roundtrip => l2_queue_claim_markers_roundtrip,
        caret_outside_edit_stable => l2_caret_outside_edit_stable,
        background_delivery_focus_neutral => l2_background_delivery_focus_neutral,
        save_projects_exact_revision => l2_save_projects_exact_revision,
        command_actions_invoke_cli => l2_command_actions_invoke_cli,
        capabilities_match_parity => l2_capabilities_match_parity,
        local_edit_bounded_splice => l2_local_edit_bounded_splice,
        rapid_row_rewrites_keep_one_row => l2_rapid_row_rewrites_keep_one_row,
        utf8_position_encoding => l2_utf8_position_encoding,
        operator_edit_survives_client_reload => l2_operator_edit_survives_client_reload,
        controller_restart_self_heal => l2_controller_restart_self_heal,
        divergent_history_reregister => l2_divergent_history_reregister,
        queue_view_matches_native => l2_queue_view_matches_native,
        persist_current_exact => l2_persist_current_exact,
        caret_presence_published => l2_caret_presence_published,
        document_state_reports_attachment => l2_document_state_reports_attachment,
        third_party_disk_change_not_adopted => l2_third_party_disk_change_not_adopted,
        liveness_membership_published => l2_liveness_membership_published,
        persist_receipt_recorded => l2_persist_receipt_recorded,
    }
    not_yet {
        operator_edit_survives_binary_replacement => "the handoff is bridge-internal and proven at L1; an L2 case would add a binary swap under a live Emacs",
        tree_status_action => "the code action is bridge-served and proven at L1; the Emacs client adds no surface for it beyond eglot's own code actions",
        split_echo_publishes_nothing => "the echo shape is scripted at L1; the Emacs client sends each delivery's echo at once, as its own didChange",
        operator_edit_with_echo_survives => "the echo shape is scripted at L1; the Emacs client sends each delivery's echo at once, so no keystroke shares its didChange",
        session_actions_invoke_cli => "the Emacs client binds only Run, Start, Claim and the queue view so far",
        terminal_attach_outside_tmux => "the opt-in terminal command is Neovim-only so far; ide_hosted_tmux_v1 is still staged for Emacs",
        claim_artifact_invokes_cli => "the Emacs client binds only Run, Start, Claim and the queue view so far",
        action_menu_invokes_actions => "the Emacs client binds only Run, Start, Claim and the queue view so far",
        queue_tree_glyphs_and_folds => "the Emacs client does not turn on eglot's inlay hints or folding for session buffers yet",
        visual_tokens_match_native => "the Emacs client paints no visual tokens from agent-doc/visualTokens yet",
        document_rename_moves_membership => "the Emacs client does not send workspace/didRenameFiles on a buffer rename yet",
        peer_replica_pull_rebuilds => "peer_replica_pull_v1 stays staged for Emacs; the bridge asks only for a kind that advertises it",
        claim_new_pane_on_cross_session_reject => "the Emacs client binds only Run, Start, Claim and the queue view so far",
        nvim_surface_and_notices => "the Neovim client owns measured layout, session notices and section navigation",
    }
}

l2_table! {
    vim_l2, l2_vim, Vim, "L2 needs vim 9.1+: run by `make editor-conformance`",
    client {
        attach_bootstrap_from_canonical => l2_attach_bootstrap_from_canonical,
        non_session_markdown_noop => l2_non_session_markdown_noop,
        concurrent_edits_converge => l2_concurrent_edits_converge,
        deleted_text_not_resurrected => l2_deleted_text_not_resurrected,
        queue_claim_markers_roundtrip => l2_queue_claim_markers_roundtrip,
        caret_outside_edit_stable => l2_caret_outside_edit_stable,
        background_delivery_focus_neutral => l2_background_delivery_focus_neutral,
        save_projects_exact_revision => l2_save_projects_exact_revision,
        command_actions_invoke_cli => l2_command_actions_invoke_cli,
        capabilities_match_parity => l2_capabilities_match_parity,
        local_edit_bounded_splice => l2_local_edit_bounded_splice,
        rapid_row_rewrites_keep_one_row => l2_rapid_row_rewrites_keep_one_row,
        utf8_position_encoding => l2_utf8_position_encoding,
        operator_edit_survives_client_reload => l2_operator_edit_survives_client_reload,
        controller_restart_self_heal => l2_controller_restart_self_heal,
        divergent_history_reregister => l2_divergent_history_reregister,
        queue_view_matches_native => l2_queue_view_matches_native,
        persist_current_exact => l2_persist_current_exact,
        caret_presence_published => l2_caret_presence_published,
        document_state_reports_attachment => l2_document_state_reports_attachment,
        third_party_disk_change_not_adopted => l2_third_party_disk_change_not_adopted,
        liveness_membership_published => l2_liveness_membership_published,
        persist_receipt_recorded => l2_persist_receipt_recorded,
    }
    not_yet {
        operator_edit_survives_binary_replacement => "the handoff is bridge-internal and proven at L1; an L2 case would add a binary swap under a live Vim",
        tree_status_action => "the code action is bridge-served and proven at L1; the Vim client speaks no code actions",
        split_echo_publishes_nothing => "the echo shape is scripted at L1; the Vim client sends each delivery's echo at once, as its own didChange",
        operator_edit_with_echo_survives => "the echo shape is scripted at L1; the Vim client sends pending typing before it applies a delivery and the echo at once, so no keystroke shares its didChange",
        session_actions_invoke_cli => "the Vim client binds only Run, Start, Claim and the queue view so far",
        terminal_attach_outside_tmux => "the opt-in terminal command is Neovim-only so far",
        claim_artifact_invokes_cli => "the Vim client binds only Run, Start, Claim and the queue view so far",
        action_menu_invokes_actions => "the Vim client binds only Run, Start, Claim and the queue view so far",
        queue_tree_glyphs_and_folds => "the Vim client requests no inlay hints or folding ranges",
        visual_tokens_match_native => "the Vim client paints no visual tokens from agent-doc/visualTokens yet",
        document_rename_moves_membership => "the Vim client does not send workspace/didRenameFiles on a buffer rename yet",
        peer_replica_pull_rebuilds => "peer_replica_pull_v1 stays staged for Vim; the bridge asks only for a kind that advertises it",
        claim_new_pane_on_cross_session_reject => "the Vim client binds only Run, Start, Claim and the queue view so far",
        nvim_surface_and_notices => "the Neovim client owns measured layout, session notices and section navigation",
    }
}

/// The L2 table of a bridge kind whose client ships a harness.
fn l2_table(kind: BridgeEditorKind) -> Option<fn(Scenario) -> L2> {
    match kind {
        BridgeEditorKind::Nvim => Some(nvim_l2),
        BridgeEditorKind::Emacs => Some(emacs_l2),
        BridgeEditorKind::Vim => Some(vim_l2),
        BridgeEditorKind::Zed => None,
    }
}

/// Whether `plugin-parity.tsv` has a column for the kind.
fn has_parity_column(kind: BridgeEditorKind) -> bool {
    PARITY_MANIFEST
        .lines()
        .find(|line| line.starts_with("# feature\t"))
        .is_some_and(|header| header.split('\t').any(|name| name == kind.as_str()))
}

fn run_l2(scenario: Scenario, kind: BridgeEditorKind) {
    let table = l2_table(kind).unwrap_or_else(|| panic!("{kind} has no L2 harness"));
    let L2::Client(case) = table(scenario) else {
        panic!("{} is not an L2 case for {kind}", scenario.id());
    };
    let run = Run { scenario, kind };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| case(&run))) {
        Ok(Ok(())) => eprintln!("[conformance] L2 {} {kind}: pass", scenario.id()),
        Ok(Err(error)) => panic!("L2 scenario {} failed for {kind}: {error:#}", scenario.id()),
        Err(panic) => std::panic::resume_unwind(panic),
    }
}

/// A client column advertises a capability only when every scenario that
/// proves it passes at L1 for the kind and is driven by the client's L2
/// harness; and a client with a harness covers every required scenario the
/// bridge has no half of. The selection is the column itself, so graduating a
/// cell means passing its scenarios, not editing the cell.
#[test]
fn client_capabilities_graduate_only_with_passing_l2_scenarios() {
    let rows = scenario_rows();
    let scenario_of = |id: &str| {
        *Scenario::ALL
            .iter()
            .find(|scenario| scenario.id() == id)
            .unwrap()
    };
    for kind in BridgeEditorKind::ALL {
        let Some(table) = l2_table(kind) else {
            assert!(
                kind == BridgeEditorKind::Zed || !has_parity_column(kind),
                "{kind} has a plugin-parity.tsv column but no L2 harness"
            );
            continue;
        };
        assert!(
            has_parity_column(kind),
            "{kind} ships an L2 harness but has no plugin-parity.tsv column"
        );
        for row in &rows {
            let scenario = scenario_of(row.id);
            if row.requirement == Requirement::Required
                && matches!(scenario.l1(), L1::ClientOnly(_))
            {
                assert!(
                    matches!(table(scenario), L2::Client(_)),
                    "required client-only scenario {} has no {kind} L2 case",
                    row.id
                );
            }
            if let (L2::Client(_), L1::KnownGap { .. } | L1::AwaitsMessage(_)) =
                (table(scenario), scenario.l1())
            {
                panic!(
                    "{} cannot pass at L2 for {kind} while its bridge half does not pass at L1",
                    row.id
                );
            }
        }
        for capability in selected_capabilities(kind) {
            for row in rows.iter().filter(|row| row.capability == Some(capability)) {
                let scenario = scenario_of(row.id);
                assert!(
                    matches!(scenario.l1(), L1::Bridge(_)),
                    "{kind} advertises {capability}, but scenario {} does not pass at L1",
                    row.id
                );
                if let L2::NotYet(why) = table(scenario) {
                    panic!(
                        "{kind} advertises {capability}, but scenario {} is not driven at L2: {why}",
                        row.id
                    );
                }
            }
        }
    }
}

/// The Neovim L2 driver, `editors/nvim/test/harness.lua`.
const NVIM_HARNESS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/editors/nvim/test/harness.lua");

/// The Emacs L2 driver, `editors/emacs/test/harness.el`.
const EMACS_HARNESS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/editors/emacs/test/harness.el");

/// The Vim L2 driver, `editors/vim/test/harness.vim`.
const VIM_HARNESS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/editors/vim/test/harness.vim");

/// An editor action the command scenario runs, spelled per client: an Ex
/// command in Neovim and Vim, a Lisp form in Emacs.
#[derive(Clone, Copy)]
enum Action {
    Run,
    Start,
    Claim,
    ClaimTop,
    /// Split the window side by side; the current window stays on the left.
    SplitRight,
    /// Make the window on the right current.
    FocusRight,
}

impl Action {
    fn spelled(self, kind: BridgeEditorKind) -> &'static str {
        match (kind, self) {
            (BridgeEditorKind::Emacs, Self::Run) => "(agent-doc-run)",
            (BridgeEditorKind::Emacs, Self::Start) => "(agent-doc-start)",
            (BridgeEditorKind::Emacs, Self::Claim) => "(agent-doc-claim)",
            (BridgeEditorKind::Emacs, Self::ClaimTop) => "(agent-doc-claim \"top\")",
            (BridgeEditorKind::Emacs, Self::SplitRight) => "(split-window-right)",
            (BridgeEditorKind::Emacs, Self::FocusRight) => "(other-window 1)",
            (_, Self::Run) => "AgentDocRun",
            (_, Self::Start) => "AgentDocStart",
            (_, Self::Claim) => "AgentDocClaim",
            (_, Self::ClaimTop) => "AgentDocClaim top",
            (_, Self::SplitRight) => "vsplit",
            (_, Self::FocusRight) => "wincmd l",
        }
    }
}

/// A real editor running the client package from this checkout, driven
/// over its harness's NDJSON stdin/stdout: a headless Neovim
/// (`nvim --headless --clean -l`), a batch Emacs (`emacs --batch -Q -l`) or a
/// Vim in silent Ex mode (`vim -N -u NONE -i NONE -n -es -S`), which reads
/// each command as an Ex command line (`AgentDocHarness <json>`).
struct L2Editor {
    kind: BridgeEditorKind,
    child: Child,
    input: Option<ChildStdin>,
    replies: Receiver<Value>,
    root: PathBuf,
    /// Neovim: `vim.version()`, and Vim: `<major>.<minor>.<patch>`, which
    /// each sends as `clientInfo.version`.
    version: String,
    /// The editor's own pid, which names its client id.
    pid: u64,
    /// Private `HOME`, XDG directories and the `PATH` directory for
    /// `agent-doc`.
    state: tempfile::TempDir,
}

impl L2Editor {
    /// Start the run's editor in the project root with the built
    /// `agent-doc` first on `PATH`.
    fn start(run: &Run, project: &Project) -> Result<Self> {
        let state = tempfile::Builder::new()
            .prefix(&format!("conf-{}-", run.kind))
            .tempdir()?;
        let bin = state.path().join("bin");
        std::fs::create_dir_all(&bin)?;
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_agent-doc"), bin.join("agent-doc"))?;
        Self::start_with(run.kind, project, state, &bin, &[])
    }

    fn start_with(
        kind: BridgeEditorKind,
        project: &Project,
        state: tempfile::TempDir,
        bin: &Path,
        env: &[(&str, &Path)],
    ) -> Result<Self> {
        let (override_env, default, args, isolate): (&str, &str, &[&str], &[&str]) = match kind {
            BridgeEditorKind::Nvim => (
                "AGENT_DOC_NVIM",
                "nvim",
                &["--headless", "--clean", "-l", NVIM_HARNESS],
                &[
                    "NVIM",
                    "NVIM_LISTEN_ADDRESS",
                    "NVIM_APPNAME",
                    "VIMINIT",
                    "MYVIMRC",
                ],
            ),
            BridgeEditorKind::Emacs => (
                "AGENT_DOC_EMACS",
                "emacs",
                &["--batch", "-Q", "-l", EMACS_HARNESS],
                &["EMACS_SERVER_FILE", "INSIDE_EMACS", "EMACS_SOCKET_NAME"],
            ),
            BridgeEditorKind::Vim => (
                "AGENT_DOC_VIM",
                "vim",
                &[
                    "-N",
                    "-u",
                    "NONE",
                    "-i",
                    "NONE",
                    "-n",
                    "-es",
                    "-S",
                    VIM_HARNESS,
                ],
                &["VIMINIT", "EXINIT", "MYVIMRC", "MYGVIMRC", "VIM_SERVERNAME"],
            ),
            BridgeEditorKind::Zed => bail!("{kind} has no L2 harness"),
        };
        let editor = std::env::var_os(override_env).unwrap_or_else(|| default.into());
        let inherited = std::env::var_os("PATH").unwrap_or_default();
        let path = std::env::join_paths(
            std::iter::once(bin.to_path_buf()).chain(std::env::split_paths(&inherited)),
        )?;
        let mut command = Command::new(&editor);
        command
            .args(args)
            .current_dir(&project.root)
            .env("PATH", path)
            .env(
                agent_doc_controller_io::project_controller::TEST_CONTROLLER_LAUNCH_REASON_ENV,
                CONTROLLER_LAUNCH_REASON,
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Never the operator's tmux server, editor session or config. The
        // private `-L` name is inherited by `editor-lsp`, which publishes
        // measured layout through the controller on that socket.
        isolate_tmux(&mut command);
        for key in isolate {
            command.env_remove(key);
        }
        for (key, dir) in [
            ("XDG_CONFIG_HOME", "config"),
            ("XDG_DATA_HOME", "data"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_CACHE_HOME", "cache"),
        ] {
            let dir = state.path().join(dir);
            std::fs::create_dir_all(&dir)?;
            command.env(key, dir);
        }
        // Emacs keeps its state (`~/.emacs.d`, the project list) under
        // `HOME`, which `-Q` does not change; Vim never reads `~/.vim` with
        // `-u NONE`, but a private `HOME` keeps it so for anything it starts.
        if matches!(kind, BridgeEditorKind::Emacs | BridgeEditorKind::Vim) {
            let home = state.path().join("home");
            std::fs::create_dir_all(&home)?;
            command.env("HOME", home);
        }
        for (key, value) in env {
            command.env(key, value);
        }
        let mut child = command.spawn().map_err(|error| {
            anyhow!(
                "could not start {editor:?} ({error}); L2 needs {kind} on PATH \
                 (`make editor-conformance` reports L2 skipped without it)"
            )
        })?;
        let input = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().context("editor stdout")?);
        let (send, replies) = mpsc::channel();
        let tag = kind.as_str();
        std::thread::spawn(move || {
            for line in stdout.lines().map_while(Result::ok) {
                match serde_json::from_str::<Value>(&line) {
                    Ok(value) if value["harness"] == tag => {
                        if send.send(value).is_err() {
                            break;
                        }
                    }
                    _ if line.trim().is_empty() => {}
                    _ => eprintln!("[{tag}] {line}"),
                }
            }
        });
        let stderr = BufReader::new(child.stderr.take().context("editor stderr")?);
        std::thread::spawn(move || {
            for line in stderr.lines().map_while(Result::ok) {
                eprintln!("[{tag}] {line}");
            }
        });
        let mut editor = Self {
            kind,
            child,
            input,
            replies,
            root: project.root.clone(),
            version: String::new(),
            pid: 0,
            state,
        };
        let ready = editor.reply(WAIT)?;
        anyhow::ensure!(ready["ready"] == true, "the harness did not start: {ready}");
        editor.version = ready["version"].as_str().unwrap_or_default().to_string();
        editor.pid = ready["pid"].as_u64().context("the harness names no pid")?;
        Ok(editor)
    }

    /// The editor's name in messages.
    fn name(&self) -> &'static str {
        match self.kind {
            BridgeEditorKind::Nvim => "Neovim",
            BridgeEditorKind::Emacs => "Emacs",
            BridgeEditorKind::Vim => "Vim",
            BridgeEditorKind::Zed => "Zed",
        }
    }

    /// The `clientInfo.version` the editor's LSP client sent, which the
    /// bridge registers as the editor version: Neovim sends its own version;
    /// eglot sends its package version, or (eglot 1.12, Emacs 29) none,
    /// which registers as `unknown`.
    fn client_version(&mut self) -> Result<String> {
        if self.kind != BridgeEditorKind::Emacs {
            return Ok(self.version.clone());
        }
        let reply = self.request(json!({ "command": "client_info" }))?;
        Ok(reply["client_info"]["version"]
            .as_str()
            .unwrap_or("unknown")
            .to_string())
    }

    fn reply(&mut self, wait: Duration) -> Result<Value> {
        self.replies
            .recv_timeout(wait)
            .map_err(|error| anyhow!("the {} harness did not answer: {error}", self.kind))
    }

    /// Send one command and return its reply; a failed command is a harness
    /// error, not a violation.
    fn request(&mut self, command: Value) -> Result<Value> {
        self.request_answering(command, None)
    }

    /// [`Self::request`], with `answer` as the next stdin line: what the
    /// operator types at a prompt the command raises in Vim's silent Ex mode,
    /// which reads it from stdin. A line no prompt takes runs as an Ex
    /// command, so it must be harmless as one.
    fn request_answering(&mut self, command: Value, answer: Option<&str>) -> Result<Value> {
        let input = self.input.as_mut().context("editor stdin is closed")?;
        // Vim's silent Ex mode reads each stdin line as an Ex command.
        if self.kind == BridgeEditorKind::Vim {
            input.write_all(b"AgentDocHarness ")?;
        }
        serde_json::to_writer(&mut *input, &command)?;
        input.write_all(b"\n")?;
        if let Some(answer) = answer {
            input.write_all(answer.as_bytes())?;
            input.write_all(b"\n")?;
        }
        input.flush()?;
        let reply = self.reply(WAIT * 3)?;
        anyhow::ensure!(
            reply["ok"] == true,
            "{} harness command {command} failed: {reply}",
            self.kind
        );
        Ok(reply)
    }

    fn path(&self, name: &str) -> String {
        self.root.join(name).display().to_string()
    }

    /// Open the document in the current window and wait for the bridge
    /// client to attach.
    fn open(&mut self, name: &str) -> Result<Value> {
        let path = self.path(name);
        self.request(json!({ "command": "open", "path": path }))?;
        let attached = self.request(
            json!({ "command": "attached", "path": path, "timeout_ms": WAIT.as_millis() as u64 }),
        )?;
        expect!(
            attached["attached"] == true,
            "the {} client never attached the bridge to {name}: {attached}",
            self.name()
        );
        Ok(attached)
    }

    fn text(&mut self, name: &str) -> Result<String> {
        let path = self.path(name);
        let reply = self.request(json!({ "command": "text", "path": path }))?;
        Ok(reply["text"].as_str().context("text")?.to_string())
    }

    /// Wait until the buffer shows `expected`.
    fn shows(&mut self, name: &str, expected: &str) -> Result<()> {
        let path = self.path(name);
        let reply = self.request(json!({
            "command": "wait_text", "path": path, "text": expected,
            "timeout_ms": WAIT.as_millis() as u64,
        }))?;
        expect!(
            reply["matched"] == true,
            "the {} buffer never showed {expected:?}; it shows {:?}",
            self.name(),
            reply["text"]
        );
        Ok(())
    }

    /// Wait until the buffer and the controller agree and stay agreed for a
    /// moment; returns that text.
    fn settle(&mut self, project: &Project, name: &str) -> Result<String> {
        let deadline = Instant::now() + WAIT;
        let mut agreed_since: Option<Instant> = None;
        loop {
            let text = self.text(name)?;
            if project.controller_text(name).ok().as_deref() == Some(text.as_str()) {
                let since = *agreed_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= Duration::from_millis(600) {
                    return Ok(text);
                }
            } else {
                agreed_since = None;
            }
            if Instant::now() >= deadline {
                return Err(violation(format!(
                    "the {} buffer never settled on the controller text; buffer {text:?}, controller {:?}",
                    self.name(),
                    project
                        .controller_text(name)
                        .map_err(|error| format!("{error:#}"))
                )));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Replace code points `start..end` with `insert`, as one API change.
    fn splice(&mut self, name: &str, start: usize, end: usize, insert: &str) -> Result<String> {
        let path = self.path(name);
        let reply = self.request(json!({
            "command": "edit", "path": path, "start": start, "end": end, "insert": insert,
        }))?;
        Ok(reply["text"].as_str().context("text")?.to_string())
    }

    /// Type `insert` right after the first `anchor` the buffer shows now.
    fn type_after(&mut self, name: &str, anchor: &str, insert: &str) -> Result<String> {
        let path = self.path(name);
        let reply = self.request(json!({
            "command": "type", "path": path, "anchor": anchor, "after": true, "insert": insert,
        }))?;
        Ok(reply["text"].as_str().context("text")?.to_string())
    }

    /// Type `insert` right before the first `anchor` the buffer shows now.
    fn type_before(&mut self, name: &str, anchor: &str, insert: &str) -> Result<String> {
        let path = self.path(name);
        let reply = self.request(json!({
            "command": "type", "path": path, "anchor": anchor, "after": false, "insert": insert,
        }))?;
        Ok(reply["text"].as_str().context("text")?.to_string())
    }

    fn delete(&mut self, name: &str, needle: &str) -> Result<String> {
        let path = self.path(name);
        let reply = self.request(json!({ "command": "delete", "path": path, "needle": needle }))?;
        Ok(reply["text"].as_str().context("text")?.to_string())
    }

    /// Move the caret to a code-point offset (`Some`), or read it (`None`).
    fn caret(&mut self, name: &str, offset: Option<usize>) -> Result<usize> {
        let path = self.path(name);
        let reply = self.request(json!({ "command": "caret", "path": path, "offset": offset }))?;
        Ok(reply["offset"].as_u64().context("caret offset")? as usize)
    }

    /// Save the buffer.
    fn save(&mut self, name: &str) -> Result<()> {
        let path = self.path(name);
        self.request(json!({ "command": "save", "path": path }))
            .map(drop)
    }

    /// Save the buffer over a file another program rewrote (Neovim:
    /// `:write!`, which answers the "changed since reading it" prompt; Vim
    /// asks it even for `:write!`, and the operator answers `y`, which as an
    /// Ex command would only yank a line).
    fn save_forced(&mut self, name: &str) -> Result<()> {
        let path = self.path(name);
        let answer = (self.kind == BridgeEditorKind::Vim).then_some("y");
        self.request_answering(
            json!({ "command": "save", "path": path, "force": true }),
            answer,
        )
        .map(drop)
    }

    /// Run an editor action and wait for `await_events` agent-doc command
    /// events; returns them.
    fn command(&mut self, action: Action, await_events: usize) -> Result<Vec<Value>> {
        self.ex(action.spelled(self.kind), await_events)
    }

    /// Run a command as the client's harness spells it (an Ex command line,
    /// or a Lisp form in Emacs) and wait for `await_events` agent-doc command
    /// events; returns them.
    fn ex(&mut self, ex: &str, await_events: usize) -> Result<Vec<Value>> {
        let reply = self.request(json!({
            "command": "command", "ex": ex, "await": await_events,
            "timeout_ms": WAIT.as_millis() as u64,
        }))?;
        expect!(
            reply["done"] == true,
            "{ex} finished {} of {await_events} agent-doc commands: {reply}",
            reply["events"].as_array().map_or(0, Vec::len)
        );
        Ok(reply["events"].as_array().cloned().unwrap_or_default())
    }

    /// Stop the buffer's bridge client, as a client reload does.
    fn detach(&mut self, name: &str) -> Result<()> {
        let path = self.path(name);
        let reply = self.request(
            json!({ "command": "detach", "path": path, "timeout_ms": WAIT.as_millis() as u64 }),
        )?;
        expect!(
            reply["stopped"] == true,
            "the bridge client of {name} never stopped: {reply}"
        );
        Ok(())
    }

    /// Start the bridge client of an open buffer again.
    fn reattach(&mut self, name: &str) -> Result<()> {
        let path = self.path(name);
        let reply = self.request(
            json!({ "command": "reattach", "path": path, "timeout_ms": WAIT.as_millis() as u64 }),
        )?;
        expect!(
            reply["attached"] == true,
            "the bridge client never attached to {name} again: {reply}"
        );
        Ok(())
    }

    /// Fail if the buffer leaves `expected` within a quiet moment.
    fn stays(&mut self, name: &str, expected: &str, why: &str) -> Result<()> {
        let deadline = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < deadline {
            let text = self.text(name)?;
            expect!(text == expected, "{why}: the buffer became {text:?}");
            std::thread::sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    fn view(&mut self) -> Result<Value> {
        Ok(self.request(json!({ "command": "view" }))?["view"].clone())
    }

    /// Let the editor notice that another program rewrote the file. With
    /// `choice`, the operator answers the editor's own conflict prompt
    /// (`""` keeps the buffer, `"reload"` loads the file; Emacs asks it when
    /// the operator visits the file again); without it the editor's default
    /// flow runs ('autoread', or Auto Revert in Emacs). Returns the harness
    /// reply (`reason`, `text`, `modified`).
    fn disk_change(&mut self, name: &str, choice: Option<&str>) -> Result<Value> {
        let path = self.path(name);
        self.request(json!({ "command": "disk_change", "path": path, "choice": choice }))
    }

    /// The messages the editor has shown so far, oldest first (Neovim:
    /// `vim.notify` and `print`; Vim: `:messages`; Emacs: `message`).
    fn messages(&mut self) -> Result<Vec<String>> {
        let reply = self.request(json!({ "command": "messages" }))?;
        Ok(reply["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|message| {
                message["message"]
                    .as_str()
                    .or(message.as_str())
                    .unwrap_or_default()
                    .to_string()
            })
            .collect())
    }

    /// Whether the buffer has unsaved changes.
    fn modified(&mut self, name: &str) -> Result<bool> {
        let path = self.path(name);
        let reply = self.request(json!({ "command": "text", "path": path }))?;
        reply["modified"].as_bool().context("modified")
    }

    /// The client's queue view of the buffer: the lines it shows, the view
    /// the bridge answered, and the window width the client asked for.
    fn queue_view(&mut self, name: &str) -> Result<Value> {
        let path = self.path(name);
        let reply = self.request(json!({
            "command": "queue_view", "path": path, "timeout_ms": WAIT.as_millis() as u64,
        }))?;
        expect!(
            reply["shown"] == true,
            "the {} client showed no queue view: {reply}",
            self.name()
        );
        Ok(reply)
    }

    /// Wait until the buffer's reported state names `attachment` (and
    /// `delivery`).
    fn state(&mut self, name: &str, attachment: &str, delivery: Option<&str>) -> Result<Value> {
        let path = self.path(name);
        let mut command = json!({
            "command": "state", "path": path, "attachment": attachment,
            "timeout_ms": WAIT.as_millis() as u64,
        });
        if let Some(delivery) = delivery {
            command["delivery"] = json!(delivery);
        }
        let reply = self.request(command)?;
        expect!(
            reply["matched"] == true,
            "the {} buffer never reported {attachment}/{delivery:?}: {reply}",
            self.name()
        );
        Ok(reply)
    }

    /// Answer a persistCurrent naming `content_hash` (default: the buffer's
    /// own) as the client answers the bridge's.
    fn persist(&mut self, name: &str, content_hash: Option<&str>) -> Result<Value> {
        let path = self.path(name);
        let mut command = json!({ "command": "persist", "path": path });
        if let Some(hash) = content_hash {
            command["content_hash"] = json!(hash);
        }
        self.request(command)
    }

    fn shutdown(mut self) -> Result<()> {
        let reply = self.request(json!({ "command": "shutdown" }))?;
        expect!(
            reply["stopped"] == true,
            "the bridge client did not stop: {reply}"
        );
        drop(self.input.take());
        let deadline = Instant::now() + WAIT;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait()? {
                anyhow::ensure!(status.success(), "{} exited with {status:?}", self.kind);
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        bail!("{} did not exit after shutdown", self.kind)
    }
}

impl Drop for L2Editor {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        // `AGENT_DOC_NVIM_LSP_LOG=debug`: every frame Neovim exchanged, and
        // `AGENT_DOC_VIM_LSP_LOG=1`: every message on Vim's channels.
        // (`AGENT_DOC_EMACS_LSP_LOG=1` makes the Emacs harness print eglot's
        // events buffer itself.)
        let log = match self.kind {
            BridgeEditorKind::Nvim => Some(("AGENT_DOC_NVIM_LSP_LOG", "state/nvim/lsp.log")),
            BridgeEditorKind::Vim => Some(("AGENT_DOC_VIM_LSP_LOG", "state/vim/channel.log")),
            BridgeEditorKind::Emacs | BridgeEditorKind::Zed => None,
        };
        if let Some((switch, file)) = log
            && std::env::var_os(switch).is_some()
        {
            let log = self.state.path().join(file);
            for line in std::fs::read_to_string(&log).unwrap_or_default().lines() {
                eprintln!("[{} {file}] {line}", self.kind);
            }
        }
    }
}

/// Lines of ops.log from the kind's bridge that hold `event`.
fn l2_ops(project: &Project, kind: BridgeEditorKind, event: &str) -> Vec<String> {
    let identity = format!("identity={}:", kind.identity_prefix());
    project
        .ops_log()
        .lines()
        .filter(|line| line.contains(event) && line.contains(&identity))
        .map(str::to_string)
        .collect()
}

fn ops_field(line: &str, name: &str) -> String {
    line.split_whitespace()
        .find_map(|token| token.strip_prefix(&format!("{name}=")))
        .unwrap_or_default()
        .to_string()
}

// ---------------------------------------------------------------------------
// L2 cases, one per scenario, for every client with a harness.
// ---------------------------------------------------------------------------

/// An editor opening a disk revision the controller has moved past shows
/// canonical, and its stale text never reaches a peer.
fn l2_attach_bootstrap_from_canonical(run: &Run) -> Result<()> {
    let disk = session_doc("attach", "# Attach\nfrom disk\n");
    let project = Project::new(&[("doc.md", &disk)])?;
    let uri = project.uri("doc.md");
    // A scripted editor holds the document live while an agent writes;
    // nothing saves, so the disk keeps the old revision.
    let mut first = Editor::start(run, &project)?;
    first.open(&uri, &disk)?;
    project.converges_to("doc.md", &disk)?;
    let mut agent = AgentPeer::attach(&project, "doc.md")?;
    agent.insert_after("from disk\n", "agent line\n")?;
    let canonical = session_doc("attach", "# Attach\nfrom disk\nagent line\n");
    first.receive_until(&uri, &canonical)?;
    project.converges_to("doc.md", &canonical)?;

    let mut editor = L2Editor::start(run, &project)?;
    editor.open("doc.md")?;
    editor.shows("doc.md", &canonical)?;
    first.no_delivery("the stale opening buffer must never reach a peer")?;
    project.converges_to("doc.md", &canonical)?;
    agent.pull()?;
    expect!(
        agent.text() == canonical,
        "the agent replica must still hold canonical: {:?}",
        agent.text()
    );
    agent.detach()?;
    editor.shutdown()?;
    first.bridge.shutdown()
}

/// A Markdown buffer of the project without a session marker attaches the
/// client, and the bridge keeps it a strict no-op.
fn l2_non_session_markdown_noop(run: &Run) -> Result<()> {
    let plain = "# Plain\nnotes\n";
    let empty = "---\nagent_doc_session: \"\"\n---\n# Empty marker\n";
    let project = Project::new(&[("plain.md", plain), ("empty.md", empty)])?;
    let mut editor = L2Editor::start(run, &project)?;
    let mut typed = Vec::new();
    for name in ["plain.md", "empty.md"] {
        editor.open(name)?;
        typed.push((name, editor.type_after(name, "\n", "typed\n")?));
        editor.save(name)?;
    }
    std::thread::sleep(QUIET);
    for (name, text) in typed {
        expect!(
            editor.text(name)? == text,
            "the bridge edited non-session buffer {name}"
        );
    }
    let ops = project.ops_log();
    expect!(
        !ops.contains(&run.kind.identity_prefix()),
        "the controller saw a {} request for a non-session buffer:\n{ops}",
        editor.name()
    );
    editor.shutdown()
}

/// Typing in the editor and an agent write interleave and converge everywhere.
fn l2_concurrent_edits_converge(run: &Run) -> Result<()> {
    let body = session_doc("converge", "# Converge\nalpha beta\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let mut editor = L2Editor::start(run, &project)?;
    editor.open("doc.md")?;
    let typed = editor.type_after("doc.md", "alpha", "X")?;
    project.converges_to("doc.md", &typed)?;
    let mut agent = AgentPeer::attach(&project, "doc.md")?;
    expect!(
        agent.text() == typed,
        "the agent attaches at the typed text"
    );
    // The agent writes, and the operator types before the delivery lands.
    agent.insert_before("beta", "AGENT ")?;
    editor.type_after("doc.md", "beta", "?")?;
    let converged = session_doc("converge", "# Converge\nalphaX AGENT beta?\n");
    editor.shows("doc.md", &converged)?;
    project.converges_to("doc.md", &converged)?;
    expect!(
        editor.settle(&project, "doc.md")? == converged,
        "the buffer moved after converging"
    );
    agent.pull()?;
    expect!(
        agent.text() == converged,
        "the agent replica must converge too: {:?}",
        agent.text()
    );
    agent.detach()?;
    editor.shutdown()
}

/// A row the operator deletes in the editor stays deleted across agent writes
/// from a stale replica.
fn l2_deleted_text_not_resurrected(run: &Run) -> Result<()> {
    let body = session_doc(
        "deleted",
        "<!-- agent:queue id=\"main\" -->\n- keep row\n- delete me row\n<!-- /agent:queue -->\n",
    );
    let project = Project::new(&[("doc.md", &body)])?;
    let mut editor = L2Editor::start(run, &project)?;
    editor.open("doc.md")?;
    let settled = editor.settle(&project, "doc.md")?;
    let mut agent = AgentPeer::attach(&project, "doc.md")?;
    editor.delete("doc.md", &line_containing(&settled, "delete me row"))?;
    editor.settle(&project, "doc.md")?;
    // The agent writes from the replica it had before the deletion.
    agent.insert_after("keep row\n", "- agent row\n")?;
    let deadline = Instant::now() + WAIT;
    let mut text = editor.settle(&project, "doc.md")?;
    while !text.contains("agent row") && Instant::now() < deadline {
        text = editor.settle(&project, "doc.md")?;
    }
    expect!(
        text.contains("agent row"),
        "the agent's write must land: {text:?}"
    );
    agent.pull()?;
    agent.insert_before("<!-- /agent:queue -->", "- agent retry row\n")?;
    while !text.contains("agent retry row") && Instant::now() < deadline {
        text = editor.settle(&project, "doc.md")?;
    }
    expect!(
        text.contains("agent retry row"),
        "the agent's retry must land: {text:?}"
    );
    agent.pull()?;
    for (holder, text) in [
        ("buffer", text.clone()),
        ("controller", project.controller_text("doc.md")?),
        ("agent replica", agent.text()),
    ] {
        expect!(
            !text.contains("delete me"),
            "the deleted row came back in the {holder}: {text:?}"
        );
    }
    agent.detach()?;
    editor.shutdown()
}

/// A claim marker delivered to the editor survives typing around it and a save.
fn l2_queue_claim_markers_roundtrip(run: &Run) -> Result<()> {
    let body = session_doc(
        "claim",
        "<!-- agent:queue id=\"main\" -->\n- do the thing [#alpha]\n<!-- /agent:queue -->\n",
    );
    let project = Project::new(&[("doc.md", &body)])?;
    let mut editor = L2Editor::start(run, &project)?;
    editor.open("doc.md")?;
    editor.settle(&project, "doc.md")?;
    let mut agent = AgentPeer::attach(&project, "doc.md")?;
    let marker = "[#subagent:alpha#1]";
    agent.insert_before("do the thing", &format!("🚧 {marker} "))?;
    let deadline = Instant::now() + WAIT;
    let mut text = editor.settle(&project, "doc.md")?;
    while !text.contains(marker) && Instant::now() < deadline {
        text = editor.settle(&project, "doc.md")?;
    }
    expect!(
        text.contains(marker),
        "the claim marker never reached the buffer: {text:?}"
    );
    editor.type_after("doc.md", "do the thing", " now")?;
    editor.type_before("doc.md", "<!-- agent:queue", "Notes above the queue.\n")?;
    editor.settle(&project, "doc.md")?;
    editor.save("doc.md")?;
    let text = editor.settle(&project, "doc.md")?;
    agent.pull()?;
    let disk = std::fs::read_to_string(project.file("doc.md"))?;
    expect!(
        text.contains("do the thing now") && text.contains("Notes above the queue."),
        "the operator's edits around the marker were lost: {text:?}"
    );
    for (holder, text) in [
        ("buffer", text.clone()),
        ("controller", project.controller_text("doc.md")?),
        ("agent replica", agent.text()),
        ("disk", disk),
    ] {
        expect!(
            text.matches(marker).count() == 1,
            "the {holder} must hold the claim marker exactly once: {text:?}"
        );
    }
    agent.detach()?;
    editor.shutdown()
}

/// Deliveries before the caret, on its line, after it and in another
/// component leave the editor's caret on the same character.
fn l2_caret_outside_edit_stable(run: &Run) -> Result<()> {
    let body = session_doc(
        "caret",
        "# Caret\nfirst line\nsecond line here\nthird line\n<!-- agent:queue id=\"main\" -->\n- row\n<!-- /agent:queue -->\n",
    );
    let project = Project::new(&[("doc.md", &body)])?;
    let mut editor = L2Editor::start(run, &project)?;
    editor.open("doc.md")?;
    let settled = editor.settle(&project, "doc.md")?;
    let mut agent = AgentPeer::attach(&project, "doc.md")?;
    editor.caret("doc.md", Some(char_offset(&settled, "here")))?;
    let remote: [(&str, bool, &str); 4] = [
        ("first line", false, "BEFORE "),
        ("second line", false, "same line "),
        ("third line", true, " AFTER"),
        ("row\n", true, "- agent row\n"),
    ];
    for (anchor, after, insert) in remote {
        agent.pull()?;
        if after {
            agent.insert_after(anchor, insert)?;
        } else {
            agent.insert_before(anchor, insert)?;
        }
        let deadline = Instant::now() + WAIT;
        let mut text = editor.settle(&project, "doc.md")?;
        while !text.contains(insert.trim_start_matches("- ")) && Instant::now() < deadline {
            text = editor.settle(&project, "doc.md")?;
        }
        expect!(
            text.contains(insert.trim_start_matches("- ")),
            "the buffer never received {insert:?}: {text:?}"
        );
        let caret = editor.caret("doc.md", None)?;
        let under = text.chars().skip(caret).take(4).collect::<String>();
        expect!(
            under == "here",
            "after {insert:?} the caret moved off its character: {under:?} at {caret} in {text:?}"
        );
    }
    agent.detach()?;
    editor.shutdown()
}

/// The bridge client stops and starts again while the operator keeps typing
/// in the open buffer: the reopened buffer is not rolled back, and typing
/// after the reload converges.
fn l2_operator_edit_survives_client_reload(run: &Run) -> Result<()> {
    let body = session_doc("reload", "# Reload\none\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let mut editor = L2Editor::start(run, &project)?;
    editor.open("doc.md")?;
    editor.type_after("doc.md", "one\n", "before reload\n")?;
    editor.settle(&project, "doc.md")?;

    editor.detach("doc.md")?;
    let during = editor.type_after("doc.md", "before reload\n", "during reload\n")?;
    editor.reattach("doc.md")?;
    editor.stays(
        "doc.md",
        &during,
        "the reopened buffer must not be rolled back",
    )?;
    let settled = editor.settle(&project, "doc.md")?;
    expect!(
        settled == during,
        "the controller settled on {settled:?}, not the reopened buffer {during:?}"
    );
    let after = editor.type_after("doc.md", "during reload\n", "after reload\n")?;
    let settled = editor.settle(&project, "doc.md")?;
    expect!(
        settled == after,
        "typing after the reload settled on {settled:?}, not {after:?}"
    );
    editor.shutdown()
}

/// After the controller is killed and its socket left stale, the next
/// operator edit in the editor converges with no manual step, and the buffer is
/// not rolled back.
fn l2_controller_restart_self_heal(run: &Run) -> Result<()> {
    let body = session_doc("reboot", "# Reboot\none\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let mut editor = L2Editor::start(run, &project)?;
    editor.open("doc.md")?;
    editor.type_after("doc.md", "one\n", "before kill\n")?;
    editor.settle(&project, "doc.md")?;

    let pid = project.controller_pid()?;
    // SIGKILL: no shutdown path runs, so the socket file stays behind.
    let killed = Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()?;
    anyhow::ensure!(killed.success(), "could not kill controller {pid}");
    let deadline = Instant::now() + WAIT;
    while Path::new(&format!("/proc/{pid}")).exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    // The socket stays behind. Under load the bridge's own poll may already
    // be relaunching the controller, which replaces the stale socket: in that
    // window no socket exists, so wait for it to come back.
    let socket = project.root.join(".agent-doc/controller.sock");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !socket.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    anyhow::ensure!(
        socket.exists(),
        "the killed controller's socket must be left stale (or replaced by a relaunch)"
    );

    let expected = editor.type_after("doc.md", "before kill\n", "after kill\n")?;
    let settled = editor.settle(&project, "doc.md")?;
    expect!(
        settled == expected,
        "after a controller kill the controller settled on {settled:?}, not the buffer {expected:?}"
    );
    editor.stays(
        "doc.md",
        &expected,
        "the buffer must not be rolled back after the restart",
    )?;
    editor.shutdown()
}

/// When the controller retires the history the editor buffer's registration
/// was bootstrapped from (a controller relaunch, as at L1), the bridge
/// re-registers from the visible buffer once, with no rollback.
fn l2_divergent_history_reregister(run: &Run) -> Result<()> {
    let body = session_doc("lineage", "# Lineage\none\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let mut editor = L2Editor::start(run, &project)?;
    editor.open("doc.md")?;
    let typed = editor.type_after("doc.md", "one\n", "typed\n")?;
    let settled = editor.settle(&project, "doc.md")?;
    expect!(
        settled == typed,
        "the controller settled on {settled:?}, not {typed:?}"
    );
    let registrations = |project: &Project| {
        project
            .ops_log()
            .lines()
            .filter(|line| {
                line.contains("controller_crdt_replica_editor_generation")
                    && line.contains(&format!("identity={}:", run.kind.identity_prefix()))
            })
            .count()
    };
    let before = registrations(&project);
    let shutdown = agent_doc_command()
        .args(["controller", "shutdown", "--project-root"])
        .arg(&project.root)
        .output()?;
    anyhow::ensure!(shutdown.status.success(), "controller shutdown failed");
    project.ensure_controller()?;
    let deadline = Instant::now() + WAIT;
    while registrations(&project) == before {
        if Instant::now() >= deadline {
            return Err(violation(format!(
                "the {} bridge never re-registered with the relaunched controller",
                editor.name()
            )));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let settled = editor.settle(&project, "doc.md")?;
    expect!(
        settled == typed,
        "after the re-registration the controller settled on {settled:?}, not the buffer {typed:?}"
    );
    editor.stays(
        "doc.md",
        &typed,
        "the re-registration bootstraps from the visible buffer",
    )?;
    expect!(
        registrations(&project) == before + 1,
        "the bridge re-registered more than once: {} registrations after {before}",
        registrations(&project)
    );
    editor.shutdown()
}

/// A delivery to a hidden buffer edits only that buffer and leaves the
/// current window, buffer, caret and viewport alone.
fn l2_background_delivery_focus_neutral(run: &Run) -> Result<()> {
    let current = session_doc("current", "# Current\nfocused\n");
    let hidden = session_doc("hidden", "# Hidden\nbackground\n");
    let project = Project::new(&[("current.md", &current), ("hidden.md", &hidden)])?;
    let mut editor = L2Editor::start(run, &project)?;
    editor.open("hidden.md")?;
    editor.open("current.md")?;
    project.converges_to("hidden.md", &hidden)?;
    project.converges_to("current.md", &current)?;
    editor.caret("current.md", Some(char_offset(&current, "focused") + 2))?;
    let before = editor.view()?;
    let shown = editor.messages()?.len();
    let mut agent = AgentPeer::attach(&project, "hidden.md")?;
    agent.insert_after("background\n", "delivered\n")?;
    let expected = session_doc("hidden", "# Hidden\nbackground\ndelivered\n");
    editor.shows("hidden.md", &expected)?;
    std::thread::sleep(QUIET);
    let after = editor.view()?;
    expect!(
        after == before,
        "a background delivery changed the view: before {before}, after {after}"
    );
    // Nor does it show a message (Neovim's own `workspace/applyEdit` handler
    // prints every edit's label). Emacs's batch harness also records eglot's
    // own asynchronous messages, so only Neovim and Vim are held to it.
    if matches!(run.kind, BridgeEditorKind::Nvim | BridgeEditorKind::Vim) {
        let messages = editor.messages()?;
        let new = messages.get(shown..).unwrap_or_default();
        expect!(
            new.is_empty(),
            "a background delivery showed a message: {new:?}"
        );
    }
    expect!(
        editor.text("current.md")? == current,
        "the current buffer changed"
    );
    agent.detach()?;
    editor.shutdown()
}

/// `:write` projects `disk_persisted` exactly once, for the saved text.
fn l2_save_projects_exact_revision(run: &Run) -> Result<()> {
    let body = session_doc("save", "# Save\none\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let mut editor = L2Editor::start(run, &project)?;
    editor.open("doc.md")?;
    let typed = editor.type_after("doc.md", "one\n", "two\n")?;
    project.converges_to("doc.md", &typed)?;
    expect!(
        l2_ops(&project, run.kind, "controller_crdt_replica_disk_persisted").is_empty(),
        "disk_persisted projected before any save"
    );
    editor.save("doc.md")?;
    let deadline = Instant::now() + WAIT;
    while l2_ops(&project, run.kind, "controller_crdt_replica_disk_persisted").is_empty()
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(QUIET);
    let lines = l2_ops(&project, run.kind, "controller_crdt_replica_disk_persisted");
    let hash = format!("content_hash={}", agent_doc_hash::content_hash(&typed));
    expect!(
        lines.len() == 1 && lines[0].contains(&hash),
        "a save must project disk_persisted once with {hash}: {lines:?}"
    );
    expect!(
        std::fs::read_to_string(project.file("doc.md"))? == typed,
        "the disk must hold the saved buffer"
    );
    editor.shutdown()
}

/// A third-party write to the file stays in the editor's own conflict flow
/// (Neovim's, Vim's or Emacs's) and never replaces editor authority. With
/// unsaved text, `:checktime` raises the W12 conflict (`FileChangedShell`,
/// reason `conflict`; in Emacs, visiting the file again asks "changed on
/// disk.  Discard your edits?"), and keeping the buffer keeps it and the
/// controller unchanged. With a saved buffer, 'autoread' (Emacs: Auto
/// Revert) reloads the file, which the client reports as a reopen
/// (`didClose`, `didOpen`; eglot's own revert hooks in Emacs); the bridge
/// reads that buffer as a stale opening of the disk revision and projects
/// canonical over it, so the controller never takes the third-party text and
/// the buffer shows canonical again. The reload runs first on a buffer never
/// edited since it opened, where the controller holds nothing uncommitted.
fn l2_third_party_disk_change_not_adopted(run: &Run) -> Result<()> {
    let body = session_doc("thirdparty", "# Third party\none\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let mut editor = L2Editor::start(run, &project)?;
    editor.open("doc.md")?;
    let not_adopted = |project: &Project, expected: &str, why: &str| -> Result<()> {
        let text = project.controller_text("doc.md")?;
        expect!(
            text == expected,
            "{why}: the controller adopted the third-party disk write: {text:?}"
        );
        Ok(())
    };
    // Never edited: the controller has nothing uncommitted, and the client's
    // reload is a reopen the bridge must not take as a fresh open of the disk.
    project.converges_to("doc.md", &body)?;
    let early = session_doc("thirdparty", "# Third party\nwritten before any edit\n");
    std::fs::write(project.file("doc.md"), &early)?;
    let noticed = editor.disk_change("doc.md", None)?;
    expect!(
        noticed["text"] == early.as_str(),
        "the editor must reload the never-edited buffer: {noticed}"
    );
    editor.shows("doc.md", &body)?;
    not_adopted(&project, &body, "after the reload of a never-edited buffer")?;

    let typed = editor.type_after("doc.md", "one\n", "operator\n")?;
    project.converges_to("doc.md", &typed)?;
    let foreign = session_doc("thirdparty", "# Third party\nrewritten by another tool\n");

    // Unsaved text: the operator keeps the buffer at the conflict prompt.
    std::fs::write(project.file("doc.md"), &foreign)?;
    let noticed = editor.disk_change("doc.md", Some(""))?;
    expect!(
        noticed["reason"] == "conflict" && noticed["modified"] == true,
        "a third-party write under unsaved text must raise {}'s own conflict: {noticed}",
        editor.name()
    );
    editor.stays("doc.md", &typed, "keeping the buffer must keep it")?;
    not_adopted(&project, &typed, "after the conflict")?;
    // A save on request would ask whether to overwrite the other write, so it
    // waits for the operator and writes nothing.
    let persisted = editor.persist("doc.md", None)?;
    expect!(
        persisted["answer"]["outcome"] == "deferred" && persisted["modified"] == true,
        "a save on request over a third-party write must defer, not overwrite or ask: {persisted}"
    );
    expect!(
        std::fs::read_to_string(project.file("doc.md"))? == foreign,
        "a deferred save must leave the third-party write on disk"
    );
    // A file that already holds exactly the buffer's text loses nothing, so
    // the save goes ahead.
    std::fs::write(project.file("doc.md"), &typed)?;
    let persisted = editor.persist("doc.md", None)?;
    expect!(
        persisted["answer"]["outcome"] == "saved" && persisted["modified"] == false,
        "a save on request over a third-party write of the same text must save: {persisted}"
    );
    let typed = editor.type_after("doc.md", "operator\n", "still typing\n")?;
    project.converges_to("doc.md", &typed)?;

    // A saved buffer: 'autoread' reloads the file without asking.
    editor.save_forced("doc.md")?;
    std::fs::write(project.file("doc.md"), &foreign)?;
    let noticed = editor.disk_change("doc.md", None)?;
    expect!(
        noticed["text"] == foreign.as_str(),
        "'autoread' must reload the unmodified buffer: {noticed}"
    );
    editor.shows("doc.md", &typed)?;
    not_adopted(&project, &typed, "after the reload")?;
    let typed = editor.type_after("doc.md", "still typing\n", "after the reload\n")?;
    project.converges_to("doc.md", &typed)?;
    editor.shutdown()
}

/// The registration from a real editor advertises exactly its column
/// of `plugin-parity.tsv`, and names the kind, the editor version and
/// document-only routing.
fn l2_capabilities_match_parity(run: &Run) -> Result<()> {
    let body = session_doc("parity", "# Parity\none\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let mut editor = L2Editor::start(run, &project)?;
    editor.open("doc.md")?;
    project.converges_to("doc.md", &body)?;
    let deadline = Instant::now() + WAIT;
    while l2_ops(
        &project,
        run.kind,
        "controller_crdt_replica_editor_generation",
    )
    .is_empty()
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(100));
    }
    let lines = l2_ops(
        &project,
        run.kind,
        "controller_crdt_replica_editor_generation",
    );
    let generation = lines.first().ok_or_else(|| {
        violation(format!(
            "no {} registration in ops.log:\n{}",
            editor.name(),
            project.ops_log()
        ))
    })?;
    let advertised = match ops_field(generation, "capabilities").as_str() {
        "none" | "" => Vec::new(),
        list => list.split(',').map(str::to_string).collect::<Vec<_>>(),
    };
    let selected = selected_capabilities(run.kind);
    expect!(
        advertised == selected,
        "{} advertises {advertised:?}; the {} column of plugin-parity.tsv selects {selected:?}",
        editor.name(),
        run.kind
    );
    expect!(
        ops_field(generation, "editor_kind") == run.kind.as_str(),
        "registration names editor_kind={}",
        ops_field(generation, "editor_kind")
    );
    expect!(
        ops_field(generation, "status") == "informational",
        "a {} client version is informational: {generation}",
        editor.name()
    );
    let version = editor.client_version()?;
    expect!(
        ops_field(generation, "running") == version,
        "registration must name the {} version {version}: {generation}",
        editor.name()
    );
    expect!(
        ops_field(generation, "layout_authority") == "document_only",
        "a bridge client declares document-only routing: {generation}"
    );
    expect!(
        project
            .ops_log()
            .contains(&format!("source={}", run.kind.request_source())),
        "no controller request from source {}",
        run.kind.request_source()
    );
    editor.shutdown()
}

/// The editor's change for an edit is one bounded splice of the buffer it was
/// made against: deleting the first `ab` of `abab` keeps an agent's stale
/// insert inside the surviving pair, where a diff of the two lines would
/// misplace it.
fn l2_local_edit_bounded_splice(run: &Run) -> Result<()> {
    let body = session_doc("splice", "# Splice\nabab\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let mut editor = L2Editor::start(run, &project)?;
    editor.open("doc.md")?;
    let settled = editor.settle(&project, "doc.md")?;
    let mut agent = AgentPeer::attach(&project, "doc.md")?;
    let abab = char_offset(&settled, "abab");
    editor.splice("doc.md", abab, abab + 2, "")?;
    project.converges_to("doc.md", &session_doc("splice", "# Splice\nab\n"))?;
    let stale = char_offset(&agent.text(), "abab") + 3;
    agent.splice(stale, stale, "X")?;
    let expected = session_doc("splice", "# Splice\naXb\n");
    project.converges_to("doc.md", &expected)?;
    editor.shows("doc.md", &expected)?;
    agent.detach()?;
    editor.shutdown()
}

/// A burst of whole-row rewrites typed in the real editor leaves one row
/// with the last text (see [`rapid_row_rewrites_keep_one_row`]).
fn l2_rapid_row_rewrites_keep_one_row(run: &Run) -> Result<()> {
    let project = row_rewrite_project(&[])?;
    let mut editor = L2Editor::start(run, &project)?;
    editor.open("doc.md")?;
    let settled = editor.settle(&project, "doc.md")?;
    let row = line_containing(&settled, "before the burst");
    let start = char_offset(&settled, &row);
    let prefix = row
        .strip_suffix("before the burst\n")
        .context("row prefix")?;
    let mut end = start + row.chars().count();
    let mut last = 0;
    let deadline = Instant::now() + WAIT;
    while burst_goes_on(&project, last, deadline) {
        last += 1;
        let replacement = format!("{prefix}{}\n", rewritten_row(last));
        editor.splice("doc.md", start, end, &replacement)?;
        end = start + replacement.chars().count();
        std::thread::sleep(REWRITE_GAP);
        // Eglot sends nothing until Emacs has been idle for half a second. It
        // would join the whole burst into one update, which keeps none of the
        // earlier rewrites' text as history and so crosses no compaction.
        if run.kind == BridgeEditorKind::Emacs {
            project.controller_shows("doc.md", &rewritten_row(last))?;
        }
    }
    let buffer = editor.settle(&project, "doc.md")?;
    one_rewritten_row_remains(&project, &settled, &buffer, last)?;
    editor.shutdown()
}

/// The editor negotiates utf-8 positions, and edits both ways land on the right
/// characters of multi-byte text.
fn l2_utf8_position_encoding(run: &Run) -> Result<()> {
    let body = session_doc("utf8", "日本語 ok\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let mut editor = L2Editor::start(run, &project)?;
    let attached = editor.open("doc.md")?;
    expect!(
        attached["offset_encoding"] == "utf-8",
        "{} must negotiate utf-8 positions: {attached}",
        editor.name()
    );
    let typed = editor.type_after("doc.md", "日本語", "!")?;
    expect!(
        typed == session_doc("utf8", "日本語! ok\n"),
        "typed {typed:?}"
    );
    project.converges_to("doc.md", &typed)?;
    let mut agent = AgentPeer::attach(&project, "doc.md")?;
    agent.insert_before("ok", "AGENT ")?;
    let converged = session_doc("utf8", "日本語! AGENT ok\n");
    editor.shows("doc.md", &converged)?;
    project.converges_to("doc.md", &converged)?;
    agent.detach()?;
    editor.shutdown()
}

/// The Run, Start and Claim commands (`:AgentDocRun`, `M-x agent-doc-run`, ...)
/// invoke the expected
/// agent-doc argv from the project root, through a recording fake
/// `agent-doc` on `PATH`, and nothing runs tmux.
/// A recording fake `agent-doc` and `tmux` first on `PATH`, for the command
/// scenarios. Each `agent-doc` invocation appends one line to `log`: cwd,
/// `AGENT_DOC_PROGRESS`, then each argument, tab-separated, in one write, so
/// the bridge start and a command running at once never interleave.
/// `editor-lsp` exits at once, so no bridge runs; a `<log>.fail-<first
/// argument>` file makes that command fail; `version` prints the build-info
/// JSON of version `0.0.0-fake`, and `tmux ensure` a receipt for session
/// `proj` whose attach command runs the fake `tmux` by its path. `tmux` only
/// records that it ran. The logs live in the editor's private state
/// directory.
struct FakeCli {
    log: PathBuf,
    tmux_log: PathBuf,
    root: String,
}

impl FakeCli {
    /// Start the run's editor with the fake on `PATH`, and open `doc.md`
    /// (whose bridge never starts).
    fn start(run: &Run, project: &Project) -> Result<(Self, L2Editor)> {
        let state = tempfile::Builder::new()
            .prefix(&format!("conf-{}-", run.kind))
            .tempdir()?;
        let bin = state.path().join("bin");
        std::fs::create_dir_all(&bin)?;
        let log = state.path().join("argv.log");
        let tmux_log = state.path().join("tmux.log");
        let fake = "#!/bin/sh\n\
            line=$(printf 'cwd=%s\\tprogress=%s' \"$PWD\" \"${AGENT_DOC_PROGRESS:-}\")\n\
            for arg in \"$@\"; do line=$(printf '%s\\t%s' \"$line\" \"$arg\"); done\n\
            printf '%s\\n' \"$line\" >> \"$AGENT_DOC_FAKE_LOG\"\n\
            [ \"$1\" = editor-lsp ] && exit 0\n\
            if [ -e \"$AGENT_DOC_FAKE_LOG.fail-$1\" ]; then echo \"fake $1 failure\" >&2; exit 3; fi\n\
            if [ -e \"$AGENT_DOC_FAKE_LOG.reject-$1\" ]; then rm -f \"$AGENT_DOC_FAKE_LOG.reject-$1\"; echo \"[claim] cross-session-reject pane_id=%43 pane_session=other configured=0\" >&2; exit 4; fi\n\
            if [ \"$1\" = version ]; then echo '{\"schema\":\"agent-doc-build-info-v1\",\"version\":\"0.0.0-fake\",\"build_id\":\"0.0.0-fake+0\",\"executable\":\"fake\"}'; exit 0; fi\n\
            if [ \"$1 $2\" = 'tmux ensure' ]; then printf '{\"session_name\":\"proj\",\"attach_command\":\"%s/tmux -L agent-doc-conformance attach-session -t proj\"}\\n' \"$(dirname \"$0\")\"; exit 0; fi\n\
            echo \"fake agent-doc $1\"\n";
        let tmux = "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$AGENT_DOC_FAKE_TMUX_LOG\"\nexit 1\n";
        for (name, script) in [("agent-doc", fake), ("tmux", tmux)] {
            use std::os::unix::fs::PermissionsExt;
            let path = bin.join(name);
            std::fs::write(&path, script)?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        }
        let env = [
            ("AGENT_DOC_FAKE_LOG", log.as_path()),
            ("AGENT_DOC_FAKE_TMUX_LOG", tmux_log.as_path()),
        ];
        let fake = Self {
            log: log.clone(),
            tmux_log: tmux_log.clone(),
            root: project.root.display().to_string(),
        };
        let mut editor = L2Editor::start_with(run.kind, project, state, &bin, &env)?;
        let path = editor.path("doc.md");
        editor.request(json!({ "command": "open", "path": path }))?;
        Ok((fake, editor))
    }

    /// The `agent-doc` invocations since the last check, the bridge's start
    /// left out.
    fn invocations(&self) -> Vec<Vec<String>> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(|line| line.split('\t').map(str::to_string).collect())
            .filter(|fields: &Vec<String>| fields.get(2).map(String::as_str) != Some("editor-lsp"))
            .collect()
    }

    /// Fail unless the invocations since the last check are exactly
    /// `expected` (`AGENT_DOC_PROGRESS`, argv), each from the project root;
    /// then forget them.
    fn expect_calls(&self, label: &str, expected: &[(&str, &[&str])]) -> Result<()> {
        let calls = self.invocations();
        let expected = expected
            .iter()
            .map(|(progress, args)| {
                let mut fields = vec![format!("cwd={}", self.root), format!("progress={progress}")];
                fields.extend(args.iter().map(|arg| arg.to_string()));
                fields
            })
            .collect::<Vec<_>>();
        expect!(
            calls == expected,
            "{label} invoked {calls:?}; expected {expected:?}"
        );
        std::fs::write(&self.log, "")?;
        Ok(())
    }

    /// The next invocation whose first argument is `first` exits 4 with the
    /// cross-session reject marker, once.
    fn reject_once(&self, first: &str) -> Result<()> {
        std::fs::write(format!("{}.reject-{first}", self.log.display()), "")?;
        Ok(())
    }

    /// Make every invocation whose first argument is `first` fail until the
    /// guard drops.
    fn failing(&self, first: &str) -> Result<FailGuard> {
        let path = PathBuf::from(format!("{}.fail-{first}", self.log.display()));
        std::fs::write(&path, "")?;
        Ok(FailGuard(path))
    }

    /// Fail if the client ran `tmux` itself.
    fn no_tmux(&self) -> Result<()> {
        let tmux = std::fs::read_to_string(&self.tmux_log).unwrap_or_default();
        expect!(
            tmux.is_empty(),
            "the client must never run tmux itself: {tmux:?}"
        );
        Ok(())
    }
}

/// Removes a `FakeCli::failing` marker.
struct FailGuard(PathBuf);

impl Drop for FailGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn l2_command_actions_invoke_cli(run: &Run) -> Result<()> {
    let body = session_doc("commands", "# Commands\none\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let (fake, mut editor) = FakeCli::start(run, &project)?;
    let pid = editor.pid;
    let expect_calls =
        |label: &str, expected: &[(&str, &[&str])]| fake.expect_calls(label, expected);
    // Only the Neovim client follows a successful claim with `tmux start`.
    let expect_claim = |label: &str, claim: &[&str]| -> Result<()> {
        if run.kind == BridgeEditorKind::Nvim {
            expect_calls(label, &[("", claim), ("", &["tmux", "start", "doc.md"])])
        } else {
            expect_calls(label, &[("", claim)])
        }
    };

    // Run saves first, starts the pane with progress reporting, then routes.
    editor.type_after("doc.md", "one\n", "typed before run\n")?;
    let events = editor.command(Action::Run, 1)?;
    expect!(
        events[0]["action"] == "run" && events[0]["code"] == 0,
        "Run reported {events:?}"
    );
    expect!(
        std::fs::read_to_string(project.file("doc.md"))?.contains("typed before run"),
        "Run must save the document before invoking the CLI"
    );
    expect_calls(
        "Run",
        &[
            ("1", &["tmux", "start", "doc.md"]),
            (
                "",
                &[
                    "route",
                    "doc.md",
                    "--dispatch-only",
                    "--plain-trigger",
                    "--wait-for-ready",
                    "120",
                ],
            ),
        ],
    )?;
    // A failing pane start stops Run before the route, and reports it.
    let failing = fake.failing("tmux")?;
    let events = editor.command(Action::Run, 1)?;
    drop(failing);
    expect!(
        events[0]["code"] == 3,
        "a failed Run must report the CLI status: {events:?}"
    );
    expect_calls("a failing Run", &[("1", &["tmux", "start", "doc.md"])])?;

    editor.command(Action::Start, 1)?;
    let client_id = format!("{}-pid:{pid}", run.kind);
    expect_calls(
        "Start",
        &[("1", &["tmux", "start", "doc.md", "--client-id", &client_id])],
    )?;

    editor.command(Action::Claim, 1)?;
    expect_claim("Claim in a single window", &["claim", "doc.md"])?;
    // A vertical split keeps the current window on the left.
    editor.command(Action::SplitRight, 0)?;
    editor.command(Action::Claim, 1)?;
    expect_claim(
        "Claim in the left split",
        &["claim", "doc.md", "--position", "left"],
    )?;
    editor.command(Action::FocusRight, 0)?;
    editor.command(Action::Claim, 1)?;
    expect_claim(
        "Claim in the right split",
        &["claim", "doc.md", "--position", "right"],
    )?;
    editor.command(Action::ClaimTop, 1)?;
    expect_claim(
        "Claim with an explicit position",
        &["claim", "doc.md", "--position", "top"],
    )?;
    fake.no_tmux()?;
    editor.shutdown()
}

/// The optional session actions (EDITOR-API.md section 3.5; `editors/SPEC.md`
/// sections 2a, 6a, 6b and 6c) invoke the argv the JetBrains and VS Code
/// actions do, from the project root, show a report beside the document
/// without taking the focus, and never run tmux.
fn l2_session_actions_invoke_cli(run: &Run) -> Result<()> {
    let body = "---\nagent_doc_session: actions\nagent: codex\n---\n# Actions\none\n";
    let project = Project::new(&[("doc.md", body)])?;
    let (fake, mut editor) = FakeCli::start(run, &project)?;
    let doc = editor.path("doc.md");
    let one = |editor: &mut L2Editor, ex: &str| -> Result<Value> {
        let events = editor.ex(ex, 1)?;
        let event = events.first().cloned().unwrap_or_default();
        Ok(event)
    };
    let report = |editor: &mut L2Editor, event: &Value, name: &str| -> Result<Vec<String>> {
        let buf = event["buf"]
            .as_u64()
            .context("the action named no report buffer")?;
        let reply = editor.request(json!({ "command": "lines", "buf": buf }))?;
        expect!(
            reply["name"] == name,
            "the report is {}, not {name}",
            reply["name"]
        );
        Ok(reply["lines"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|line| line.as_str().unwrap_or_default().to_string())
            .collect())
    };
    let focused = |editor: &mut L2Editor, why: &str| -> Result<()> {
        let view = editor.view()?;
        expect!(
            view["buffer"] == doc.as_str(),
            "{why}: the focus left the document: {view}"
        );
        Ok(())
    };

    // Clear saves first, then asks the binary to clear.
    editor.type_after("doc.md", "one\n", "typed before clear\n")?;
    let event = one(&mut editor, "AgentDocClear")?;
    expect!(event["code"] == 0, "Clear reported {event}");
    expect!(
        std::fs::read_to_string(project.file("doc.md"))?.contains("typed before clear"),
        "Clear must save the document before invoking the CLI"
    );
    fake.expect_calls("Clear", &[("", &["session", "clear", "doc.md"])])?;
    // A refused clear names the interrupting action.
    let failing = fake.failing("session")?;
    let event = one(&mut editor, "AgentDocClear")?;
    drop(failing);
    let messages = editor.messages()?;
    expect!(
        event["code"] == 3
            && messages
                .last()
                .is_some_and(|message| message.contains(":AgentDocInterruptClear")),
        "a refused Clear must report the CLI status and name Interrupt and Clear: {event} {messages:?}"
    );
    fake.expect_calls("a refused Clear", &[("", &["session", "clear", "doc.md"])])?;
    // `!` is the explicit confirmation Interrupt and Clear requires.
    one(&mut editor, "AgentDocInterruptClear!")?;
    fake.expect_calls(
        "Interrupt and Clear",
        &[("", &["session", "interrupt-clear", "doc.md"])],
    )?;

    one(&mut editor, "AgentDocRecycle")?;
    fake.expect_calls(
        "Recycle Supervisor",
        &[("", &["session", "restart-supervisor", "doc.md"])],
    )?;
    one(&mut editor, "AgentDocRecycle!")?;
    fake.expect_calls(
        "Interrupt and restart",
        &[("", &["session", "restart-supervisor", "--force", "doc.md"])],
    )?;
    // Restart Agent names the agent the visible frontmatter asks for.
    one(&mut editor, "AgentDocRestartAgent")?;
    fake.expect_calls(
        "Restart Agent",
        &[(
            "",
            &[
                "session",
                "restart-agent",
                "--expect-agent",
                "codex",
                "doc.md",
            ],
        )],
    )?;
    one(&mut editor, "AgentDocCompact")?;
    fake.expect_calls(
        "Compact Exchange",
        &[(
            "",
            &["compact", "doc.md", "--component", "exchange", "--commit"],
        )],
    )?;
    one(&mut editor, "AgentDocInit")?;
    fake.expect_calls("Initialize Session", &[("", &["init-session", "doc.md"])])?;
    one(&mut editor, "AgentDocForceClaim")?;
    fake.expect_calls(
        "Force Claim",
        &[
            ("", &["claim", "doc.md", "--force"]),
            ("", &["tmux", "start", "doc.md"]),
        ],
    )?;
    one(&mut editor, "AgentDocJunie")?;
    fake.expect_calls(
        "Run with Junie",
        &[("", &["run", "--agent", "junie", "doc.md"])],
    )?;
    one(&mut editor, "AgentDocFix")?;
    fake.expect_calls("Fix Document", &[("", &["fix", "doc.md"])])?;
    one(&mut editor, "AgentDocStop")?;
    fake.expect_calls("Stop", &[("", &["session", "stop-agent", "doc.md"])])?;
    one(&mut editor, "AgentDocCancelTurn")?;
    fake.expect_calls(
        "Cancel Turn",
        &[("", &["session", "cancel-turn", "doc.md"])],
    )?;
    one(&mut editor, "AgentDocKillSupervisor")?;
    fake.expect_calls("Kill Supervisor", &[("", &["admin", "kill-supervisor"])])?;
    one(&mut editor, "AgentDocResync")?;
    fake.expect_calls("Resync", &[("", &["resync", "--fix"])])?;
    one(&mut editor, "AgentDocGc")?;
    fake.expect_calls("GC", &[("", &["gc"])])?;

    // Status and diagnostics are shown in full beside the document.
    let event = one(&mut editor, "AgentDocStatus")?;
    fake.expect_calls(
        "Show Session Status",
        &[("", &["session", "status", "doc.md"])],
    )?;
    let lines = report(&mut editor, &event, "agent-doc://status/doc.md")?;
    expect!(
        lines == ["fake agent-doc session"],
        "the status split must show the CLI output: {lines:?}"
    );
    focused(&mut editor, "Show Session Status")?;
    let event = one(&mut editor, "AgentDocDoctor")?;
    fake.expect_calls(
        "Copy Session Diagnostics",
        &[("", &["session", "doctor", "doc.md"])],
    )?;
    let lines = report(&mut editor, &event, "agent-doc://doctor/doc.md")?;
    let copied = editor.request(json!({ "command": "register", "name": "\"" }))?;
    expect!(
        lines == ["fake agent-doc session"] && copied["text"] == "fake agent-doc session",
        "the diagnostics must be shown and copied: {lines:?} {copied}"
    );
    focused(&mut editor, "Copy Session Diagnostics")?;

    // About names this client, the bridge and the CLI the binary reports.
    let event = one(&mut editor, "AgentDocAbout")?;
    fake.expect_calls("About", &[("", &["version", "--json"])])?;
    let lines = report(&mut editor, &event, "agent-doc://about/agent-doc")?;
    expect!(
        lines
            .iter()
            .any(|line| line == "CLI: 0.0.0-fake (0.0.0-fake+0) fake")
            && lines
                .iter()
                .any(|line| line.starts_with("Client: checkout ")),
        "About must name the client and the CLI: {lines:?}"
    );
    focused(&mut editor, "About")?;

    // The dashboard projection is opened, which takes the focus.
    let event = one(&mut editor, "AgentDocDashboard")?;
    fake.expect_calls("Dashboard", &[("", &["dashboard", "--write"])])?;
    let view = editor.view()?;
    let dashboard = project
        .root
        .join(".agent-doc/dashboard.md")
        .display()
        .to_string();
    expect!(
        event["code"] == 0 && view["buffer"] == dashboard.as_str(),
        "Dashboard must open {dashboard}: {event} {view}"
    );
    fake.no_tmux()?;
    editor.shutdown()
}

/// `:AgentDocTerminal` (opt-in; `ide_hosted_tmux_v1` is `not_applicable` for
/// the client) refuses inside tmux, where a tmux client in the editor's
/// terminal would nest tmux, without running the CLI or tmux. Outside tmux it
/// asks the binary for the project session (`agent-doc tmux ensure <file>
/// --json`) and runs exactly the receipt's attach command in a new terminal
/// window. The fake `tmux` is named by its path and a private `-L` socket, so
/// no real tmux server is ever reached.
fn l2_terminal_attach_outside_tmux(run: &Run) -> Result<()> {
    let body = session_doc("terminal", "# Terminal\none\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let (fake, mut editor) = FakeCli::start(run, &project)?;
    let doc = editor.path("doc.md");

    // Inside tmux: refused, and nothing runs.
    editor.ex(
        "lua vim.env.TMUX = '/tmp/agent-doc-conformance-no-server,1,0'",
        0,
    )?;
    let events = editor.ex("AgentDocTerminal", 1)?;
    let messages = editor.messages()?;
    expect!(
        events[0]["refused"] == "inside_tmux"
            && messages
                .last()
                .is_some_and(|message| message.contains("nest tmux")),
        "AgentDocTerminal inside tmux must refuse and say why: {events:?} {messages:?}"
    );
    fake.expect_calls("a refused Terminal", &[])?;
    fake.no_tmux()?;
    let view = editor.view()?;
    expect!(
        view["buffer"] == doc.as_str(),
        "a refused Terminal must leave the focus on the document: {view}"
    );

    // Outside tmux (Neovide, a plain terminal): the receipt's attach command
    // runs in a new terminal window.
    editor.ex("lua vim.env.TMUX = nil", 0)?;
    let events = editor.ex("AgentDocTerminal", 1)?;
    let event = events.first().cloned().unwrap_or_default();
    expect!(
        event["code"] == 0 && event["session"] == "proj",
        "AgentDocTerminal outside tmux reported {event}"
    );
    fake.expect_calls("Terminal", &[("", &["tmux", "ensure", "doc.md", "--json"])])?;
    let buf = event["buf"].as_u64().context("Terminal named no buffer")?;
    let shown = editor.request(json!({ "command": "lines", "buf": buf }))?;
    let view = editor.view()?;
    expect!(
        shown["name"]
            .as_str()
            .is_some_and(|name| name.starts_with("term://"))
            && view["buffer"] == shown["name"],
        "Terminal must open its terminal buffer in the current window: {shown} {view}"
    );
    let attach = "-L agent-doc-conformance attach-session -t proj";
    let deadline = Instant::now() + WAIT;
    let mut tmux = String::new();
    while Instant::now() < deadline {
        tmux = std::fs::read_to_string(&fake.tmux_log).unwrap_or_default();
        if !tmux.is_empty() {
            break;
        }
        editor.request(json!({ "command": "wait", "ms": 100 }))?;
    }
    expect!(
        tmux == format!("{attach}\n"),
        "the terminal must run exactly the receipt's attach command once: {tmux:?}"
    );
    editor.shutdown()
}

/// Claim Artifact Session (`editors/SPEC.md` section 2c): the focused file is
/// the artifact and is never claimed. The operator confirms the control
/// session path, `<stem>.session.md` by default; a missing control session
/// is created with `agent-doc init <control> --artifact <artifact>`, and the
/// control session is claimed with the window's split position. An existing
/// control session is only claimed; a cancelled prompt or an unusable path
/// runs nothing.
fn l2_claim_artifact_invokes_cli(run: &Run) -> Result<()> {
    let project = Project::new(&[("doc.md", "# Plan\none\n")])?;
    let (fake, mut editor) = FakeCli::start(run, &project)?;
    let doc = editor.path("doc.md");
    let answers = |editor: &mut L2Editor, answers: Value| -> Result<()> {
        editor.request(json!({ "command": "ui_answers", "answers": answers }))?;
        Ok(())
    };

    // The offered path is the default control session; the artifact is saved
    // first, and the control session is created, then claimed.
    editor.type_after("doc.md", "one\n", "typed before claim\n")?;
    answers(&mut editor, json!([{ "input_default": true }]))?;
    let events = editor.ex("AgentDocClaimArtifact", 1)?;
    let prompts = editor.request(json!({ "command": "ui_prompts" }))?;
    expect!(
        prompts["prompts"][0]["kind"] == "input"
            && prompts["prompts"][0]["default"] == "doc.session.md",
        "Claim Artifact Session must offer doc.session.md: {prompts}"
    );
    expect!(
        events[0]["action"] == "claim-artifact" && events[0]["code"] == 0,
        "Claim Artifact Session reported {events:?}"
    );
    expect!(
        std::fs::read_to_string(project.file("doc.md"))?.contains("typed before claim"),
        "Claim Artifact Session must save the artifact before invoking the CLI"
    );
    fake.expect_calls(
        "Claim Artifact Session for a new control session",
        &[
            ("", &["init", "doc.session.md", "--artifact", "doc.md"]),
            ("", &["claim", "doc.session.md"]),
            ("", &["tmux", "start", "doc.session.md"]),
        ],
    )?;

    // An existing control session is only claimed, at the split position.
    std::fs::write(
        project.file("doc.session.md"),
        session_doc("control", "# Control\n"),
    )?;
    editor.command(Action::SplitRight, 0)?;
    answers(&mut editor, json!([{ "input_default": true }]))?;
    editor.ex("AgentDocClaimArtifact", 1)?;
    fake.expect_calls(
        "Claim Artifact Session for an existing control session",
        &[
            ("", &["claim", "doc.session.md", "--position", "left"]),
            ("", &["tmux", "start", "doc.session.md"]),
        ],
    )?;
    // A path given on the command line skips the prompt.
    editor.ex("AgentDocClaimArtifact notes/plan.session.md", 1)?;
    fake.expect_calls(
        "Claim Artifact Session with a named control session",
        &[
            (
                "",
                &["init", "notes/plan.session.md", "--artifact", "doc.md"],
            ),
            (
                "",
                &["claim", "notes/plan.session.md", "--position", "left"],
            ),
            ("", &["tmux", "start", "notes/plan.session.md"]),
        ],
    )?;
    let prompts = editor.request(json!({ "command": "ui_prompts" }))?;
    expect!(
        prompts["prompts"]
            .as_array()
            .is_some_and(|asked| asked.len() == 1),
        "a named control session must not prompt again: {prompts}"
    );

    // A cancelled prompt and the artifact itself run nothing.
    answers(&mut editor, json!([{ "cancel": true }]))?;
    editor.ex("AgentDocClaimArtifact", 0)?;
    let events = editor.ex("AgentDocClaimArtifact doc.md", 1)?;
    expect!(
        events[0]["refused"] == "control_path",
        "the artifact cannot be its own control session: {events:?}"
    );
    fake.expect_calls("a cancelled or refused Claim Artifact Session", &[])?;
    let view = editor.view()?;
    expect!(
        view["buffer"] == doc.as_str(),
        "Claim Artifact Session must leave the focus on the artifact: {view}"
    );
    fake.no_tmux()?;
    editor.shutdown()
}

/// The action menu (`:AgentDocActions`, `editors/SPEC.md` section 6) lists
/// every session action of the client in one `vim.ui.select` picker, in the
/// order of the JetBrains and VS Code popup, and runs the chosen one; a
/// cancelled pick runs nothing.
fn l2_action_menu_invokes_actions(run: &Run) -> Result<()> {
    let body = session_doc("menu", "# Menu\none\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let (fake, mut editor) = FakeCli::start(run, &project)?;
    let doc = editor.path("doc.md");
    let pick = |editor: &mut L2Editor, label: &str, await_events: usize| -> Result<Vec<Value>> {
        editor.request(json!({ "command": "ui_answers", "answers": [{ "select": label }] }))?;
        editor.ex("AgentDocActions", await_events)
    };

    // Outside tmux, the opt-in terminal is listed last.
    editor.ex("lua vim.env.TMUX = nil", 0)?;
    editor.request(json!({ "command": "ui_answers", "answers": [{ "cancel": true }] }))?;
    editor.ex("AgentDocActions", 0)?;
    fake.expect_calls("a cancelled action menu", &[])?;
    let prompts = editor.request(json!({ "command": "ui_prompts" }))?;
    let labels = prompts["prompts"][0]["items"]
        .as_array()
        .context("the action menu offered no items")?
        .iter()
        .map(|item| item.as_str().unwrap_or_default().to_string())
        .collect::<Vec<_>>();
    let expected = [
        "Run (Submit)",
        "Initialize Session",
        "Claim Control Session",
        "Compact Exchange",
        "Show Session Status",
        "Clear Session Context",
        "Claim Artifact Session",
        "Recycle Supervisor",
        "Restart Agent",
        "Interrupt and Clear Session Context",
        "Copy Session Diagnostics",
        "Dashboard",
        "Start Agent Doc",
        "Queue View",
        "Tree Status",
        "About Agent Doc",
        "Force Claim",
        "Run with Junie",
        "Fix Document",
        "Stop",
        "Cancel Turn",
        "Kill Supervisor",
        "Resync",
        "GC",
        "Sync Layout",
        "Load Tmux Window",
        "Go to Section",
        "Open Session in Terminal",
    ];
    expect!(
        prompts["prompts"][0]["kind"] == "select" && labels == expected,
        "the action menu must list the session actions in popup order: {labels:?}"
    );
    // Inside tmux, where it would nest tmux, it is left out.
    editor.ex(
        "lua vim.env.TMUX = '/tmp/agent-doc-conformance-no-server,1,0'",
        0,
    )?;
    editor.ex("AgentDocActions", 0)?;
    let prompts = editor.request(json!({ "command": "ui_prompts" }))?;
    let inside = prompts["prompts"][0]["items"]
        .as_array()
        .map_or(0, Vec::len);
    expect!(
        inside == expected.len() - 1,
        "inside tmux the menu must leave the terminal out: {prompts}"
    );

    // Each pick runs that action's command.
    pick(&mut editor, "Claim Control Session", 1)?;
    fake.expect_calls(
        "Claim Control Session from the menu",
        &[
            ("", &["claim", "doc.md"]),
            ("", &["tmux", "start", "doc.md"]),
        ],
    )?;
    let events = pick(&mut editor, "Show Session Status", 1)?;
    expect!(
        events[0]["action"] == "status",
        "the Show Session Status pick reported {events:?}"
    );
    fake.expect_calls(
        "Show Session Status from the menu",
        &[("", &["session", "status", "doc.md"])],
    )?;
    pick(&mut editor, "Compact Exchange", 1)?;
    fake.expect_calls(
        "Compact Exchange from the menu",
        &[(
            "",
            &["compact", "doc.md", "--component", "exchange", "--commit"],
        )],
    )?;
    pick(&mut editor, "Recycle Supervisor", 1)?;
    fake.expect_calls(
        "Recycle Supervisor from the menu",
        &[("", &["session", "restart-supervisor", "doc.md"])],
    )?;
    let view = editor.view()?;
    expect!(
        view["buffer"] == doc.as_str(),
        "the action menu must leave the focus on the document: {view}"
    );
    fake.no_tmux()?;
    editor.shutdown()
}

/// Tree Status (`:AgentDocTreeStatus`) shows the bridge's native text for the
/// caret's queue row and offers the deletable-row deletions. Done applies
/// none of them. The focus stays on the document.
fn l2_tree_status_action(run: &Run) -> Result<()> {
    let body = session_doc(
        "tree",
        "<!-- agent:queue id=\"main\" -->\n- ~~do [#alpha]~~\n  - ~~step one~~\n- do [#beta]\n<!-- /agent:queue -->\n",
    );
    let project = Project::new(&[("doc.md", &body)])?;
    let mut editor = L2Editor::start(run, &project)?;
    editor.open("doc.md")?;
    editor.settle(&project, "doc.md")?;
    let at = body.find("- ~~do [#alpha]~~").context("alpha row")?;
    editor.caret("doc.md", Some(at))?;
    editor.request(json!({ "command": "ui_answers", "answers": [{ "select": "Done" }] }))?;
    let events = editor.ex("AgentDocTreeStatus", 1)?;
    expect!(
        events[0]["action"] == "tree-status" && events[0]["code"] == 0,
        "Tree Status reported {events:?}"
    );
    let text = events[0]["text"].as_str().unwrap_or_default();
    expect!(
        text.contains("[#alpha]") && text.contains("Deletable:"),
        "Tree Status must show the caret row's native text: {text:?}"
    );
    let messages = editor.request(json!({ "command": "messages" }))?;
    expect!(
        messages["messages"]
            .as_array()
            .is_some_and(|messages| messages.iter().any(|message| {
                message["message"]
                    .as_str()
                    .is_some_and(|text| text.contains("alpha"))
            })),
        "window/showMessage must notify the native text: {messages}"
    );
    let prompts = editor.request(json!({ "command": "ui_prompts" }))?;
    expect!(
        prompts["prompts"][0]["kind"] == "select"
            && prompts["prompts"][0]["items"]
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item == "Done")),
        "Tree Status must offer the deletions and Done: {prompts}"
    );
    let view = editor.view()?;
    expect!(
        view["buffer"] == editor.path("doc.md"),
        "Tree Status must leave the focus on the document: {view}"
    );
    editor.shutdown()
}

/// A session buffer paints `agent-doc/visualTokens`, including the opening
/// context of a component close. Other Markdown gets none.
fn l2_visual_tokens_match_native(run: &Run) -> Result<()> {
    let body = session_doc(
        "visual",
        "# Title\n\n<!-- agent:queue id=\"main\" -->\n- row [#alpha]\n<!-- /agent:queue -->\n",
    );
    let plain = "# Plain\nnotes\n";
    let project = Project::new(&[("doc.md", &body), ("plain.md", plain)])?;
    let mut editor = L2Editor::start(run, &project)?;
    editor.open("doc.md")?;
    editor.settle(&project, "doc.md")?;
    let path = editor.path("doc.md");
    let deadline = Instant::now() + WAIT;
    let shown = loop {
        let shown = editor.request(json!({ "command": "visual_marks", "path": path }))?;
        let marks = shown["marks"].as_array().map(Vec::len).unwrap_or(0);
        let labeled = shown["marks"].as_array().is_some_and(|marks| {
            marks.iter().any(|mark| {
                mark["virt"]
                    .as_str()
                    .is_some_and(|text| text.contains("queue") && text.contains("main"))
            })
        });
        if marks > 0 && labeled || Instant::now() >= deadline {
            break shown;
        }
        editor.request(json!({ "command": "wait", "ms": 100 }))?;
    };
    expect!(
        shown["marks"]
            .as_array()
            .is_some_and(|marks| !marks.is_empty()),
        "a session buffer must paint visual tokens: {shown}"
    );
    expect!(
        shown["marks"].as_array().is_some_and(|marks| {
            marks.iter().any(|mark| {
                mark["virt"]
                    .as_str()
                    .is_some_and(|text| text.contains("queue") && text.contains("main"))
            })
        }),
        "a component close must show its opening context: {shown}"
    );
    editor.open("plain.md")?;
    editor.request(json!({ "command": "wait", "ms": 400 }))?;
    let plain_marks = editor.request(json!({
        "command": "visual_marks",
        "path": editor.path("plain.md"),
    }))?;
    expect!(
        plain_marks["marks"]
            .as_array()
            .is_some_and(|marks| marks.is_empty()),
        "other Markdown must have no visual tokens: {plain_marks}"
    );
    editor.shutdown()
}

/// `:file` notifies `workspace/didRenameFiles` before the next splice, and
/// that splice converges on the new path.
fn l2_document_rename_moves_membership(run: &Run) -> Result<()> {
    let body = session_doc("rename", "keep\n");
    let project = Project::new(&[("doc.md", &body)])?;
    std::fs::write(project.file("moved.md"), &body)?;
    let mut editor = L2Editor::start(run, &project)?;
    editor.open("doc.md")?;
    editor.settle(&project, "doc.md")?;
    let moved = editor.path("moved.md");
    editor.ex(&format!("file {moved}"), 0)?;
    editor.request(json!({ "command": "wait", "ms": 400 }))?;
    let typed = editor.type_after("moved.md", "keep", "!")?;
    let expected = session_doc("rename", "keep!\n");
    expect!(typed == expected, "typed {typed:?}");
    editor.shows("moved.md", &expected)?;
    project.converges_to("moved.md", &expected)?;
    editor.shutdown()
}

/// The Neovim bridge asks for a peer replica pull. The ask is in the LSP
/// log, which records the bridge's stderr.
fn l2_peer_replica_pull_rebuilds(run: &Run) -> Result<()> {
    let body = session_doc("pull", "keep\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let mut editor = L2Editor::start(run, &project)?;
    editor.open("doc.md")?;
    editor.settle(&project, "doc.md")?;
    let deadline = Instant::now() + WAIT;
    let mut found = Value::Null;
    while Instant::now() < deadline {
        found = editor.request(json!({
            "command": "lsp_log",
            "needle": "peer replica pull asked",
        }))?;
        if found["found"] == true {
            break;
        }
        editor.request(json!({ "command": "wait", "ms": 200 }))?;
    }
    expect!(
        found["found"] == true,
        "the Neovim bridge never asked for a peer replica pull: {found}"
    );
    editor.type_after("doc.md", "keep", "!")?;
    project.converges_to("doc.md", &session_doc("pull", "keep!\n"))?;
    editor.shutdown()
}

/// A cross-session reject offers New Pane in This Session, which claims
/// with `--new-pane` and no position. Cancel reports the rejection and
/// claims nothing further.
fn l2_claim_new_pane_on_cross_session_reject(run: &Run) -> Result<()> {
    let body = session_doc("claim", "# Claim\none\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let (fake, mut editor) = FakeCli::start(run, &project)?;
    fake.reject_once("claim")?;
    editor.request(json!({
        "command": "ui_answers",
        "answers": [{ "select": "New Pane in This Session" }],
    }))?;
    let events = editor.ex("AgentDocClaim", 1)?;
    expect!(
        events[0]["action"] == "claim" && events[0]["code"] == 0,
        "New Pane recovery reported {events:?}"
    );
    fake.expect_calls(
        "New Pane in This Session",
        &[
            ("", &["claim", "doc.md"]),
            ("", &["claim", "doc.md", "--new-pane"]),
            ("", &["tmux", "start", "doc.md"]),
        ],
    )?;
    let prompts = editor.request(json!({ "command": "ui_prompts" }))?;
    expect!(
        prompts["prompts"][0]["items"]
            .as_array()
            .is_some_and(|items| {
                items.iter().any(|item| item == "New Pane in This Session")
                    && items.iter().any(|item| item == "Force Claim")
                    && items.iter().any(|item| item == "Switch Project Session")
            }),
        "the recovery must offer the three choices: {prompts}"
    );
    fake.reject_once("claim")?;
    editor.request(json!({ "command": "ui_answers", "answers": [{ "cancel": true }] }))?;
    let events = editor.ex("AgentDocClaim", 1)?;
    expect!(
        events[0]["code"] == 4,
        "a cancelled recovery must report the rejection: {events:?}"
    );
    fake.expect_calls("a cancelled recovery", &[("", &["claim", "doc.md"])])?;
    fake.no_tmux()?;
    editor.shutdown()
}

/// Measured layout, session notices, and a silent steering delivery. The
/// client reports `winlayout()` evidence and renders notices; it does not
/// derive columns, poll, or run the tmux binary. Canned CLI text is fed to
/// the real bridge derivation.
fn l2_nvim_surface_and_notices(run: &Run) -> Result<()> {
    let body = session_doc("surface", "# Surface\n\n## One\nbody\n");
    let other = session_doc("other", "# Other\n");
    let project = Project::new(&[("doc.md", &body), ("other.md", &other)])?;
    let mut editor = L2Editor::start(run, &project)?;
    editor.open("doc.md")?;
    editor.settle(&project, "doc.md")?;
    editor.command(Action::SplitRight, 0)?;
    editor.ex("edit other.md", 0)?;
    editor.request(json!({ "command": "wait", "ms": 250 }))?;
    let doc = editor.path("doc.md");
    let derived = editor.request(json!({ "command": "surface_request", "path": doc }))?;
    let columns = derived["result"]["columns"].as_array();
    expect!(
        derived["result"]["complete"] == true && columns.is_some_and(|columns| columns.len() == 2),
        "a two-window row must derive two columns: {derived}"
    );

    let incomplete = editor.request(json!({
        "command": "surface_request",
        "path": doc,
        "evidence": {
            "projectRoot": project.root,
            "layout": ["row", [["leaf", 1], ["leaf", 2]]],
            "windows": [
                { "id": 1, "path": null },
                { "id": 2, "path": project.file("doc.md"), "markdown": true }
            ],
            "focused": 2
        }
    }))?;
    expect!(
        incomplete["result"]["complete"] == false && incomplete["result"]["published"] == false,
        "an unknown path publishes nothing: {incomplete}"
    );

    let before = editor.request(json!({ "command": "last_surface" }))?;
    editor.request(json!({ "command": "mark_rename", "path": doc }))?;
    editor.ex("doautocmd WinEnter", 0)?;
    editor.request(json!({ "command": "wait", "ms": 200 }))?;
    let after = editor.request(json!({ "command": "last_surface" }))?;
    expect!(
        before == after,
        "a :file rename must not publish a layout: before {before} after {after}"
    );
    editor.request(json!({ "command": "clear_rename", "path": doc }))?;

    let queued = editor.request(json!({
        "command": "report_session",
        "path": doc,
        "cli": "clear",
        "succeeded": true,
        "relative": "doc.md",
        "output": "session_clear queued for doc.md — a turn is live in pane %185 (harness_turn_live=true evidence=turn_active_lease evidence_age_secs=4000 rearmed=true)"
    }))?;
    expect!(
        queued["response"]["result"]["notified"] == true
            && queued["new_messages"].as_array().is_some_and(|messages| {
                messages
                    .iter()
                    .any(|message| message.as_str().unwrap_or("").contains("re-armed"))
            }),
        "a queued clear is one info notice: {queued}"
    );
    expect!(
        queued["response"]["result"]["rearmed"] == true
            || queued["new_messages"]
                .as_array()
                .is_some_and(|messages| !messages.is_empty()),
        "a queued clear notice carries the derived summary: {queued}"
    );

    let refused = editor.request(json!({
        "command": "report_session",
        "path": doc,
        "cli": "clear",
        "succeeded": false,
        "relative": "doc.md",
        "output": "Error: session_clear refused for doc.md because pane %1 is alive-busy"
    }))?;
    let labels = refused["prompts"]
        .get(0)
        .and_then(|prompt| prompt["items"].as_array())
        .cloned()
        .unwrap_or_default();
    expect!(
        labels.iter().any(|item| item == "Interrupt and clear")
            && labels.iter().any(|item| item == "Show status")
            && labels.iter().any(|item| item == "Copy details"),
        "a busy clear offers the three actions: {refused}"
    );

    let superseded = editor.request(json!({
        "command": "show_notice",
        "notice": {
            "kind": "deferred_clear_superseded",
            "level": "info",
            "summary": "Queued Clear Session Context was not sent for doc.md (pane %9). Press Clear Session Context again, or Interrupt and clear, if you still want a fresh context.",
            "actions": [{ "id": "clear", "label": "Clear Session Context" }]
        }
    }))?;
    expect!(
        superseded["new_messages"]
            .get(0)
            .and_then(Value::as_str)
            .is_some_and(|message| message.contains("was not sent"))
            && superseded["prompts"][0]["items"][0] == "Clear Session Context",
        "a superseded clear renders once: {superseded}"
    );

    let silent = editor.request(json!({
        "command": "report_outcome",
        "action": "route",
        "stdout": "routed ui_outcome=steering_delivered_to_owner\n"
    }))?;
    expect!(
        silent["new_messages"]
            .as_array()
            .is_some_and(|messages| messages.is_empty()),
        "steering delivered to the owner does not notify: {silent}"
    );
    editor.shutdown()
}

/// A session buffer shows the bridge's queue tree by default: Neovim's inlay
/// hints are on, so each row shows its native glyph, and the window folds
/// with the bridge's folding ranges, so a closed subtree collapses below its
/// row. Other Markdown keeps its own settings.
fn l2_queue_tree_glyphs_and_folds(run: &Run) -> Result<()> {
    let pending_row = "- ### 📥 Fix gamma [#q-gamma]";
    let body = session_doc(
        "glyphs",
        &QUEUE_TREE_BODY.replace("- ### Fix gamma [#q-gamma]", pending_row),
    );
    let plain = "# Plain\nnotes\n";
    let project = Project::new(&[("doc.md", &body), ("plain.md", plain)])?;
    let mut editor = L2Editor::start(run, &project)?;
    editor.open("doc.md")?;
    editor.settle(&project, "doc.md")?;
    let path = editor.path("doc.md");

    let queue_tree_shown = |editor: &mut L2Editor, last_glyph: &str| {
        editor.request(json!({
            "command": "queue_tree_shown", "path": path, "hints": 3, "hidden": 1,
            "last_glyph": last_glyph, "timeout_ms": WAIT.as_millis() as u64,
        }))
    };
    let compare_hints = |shown: &Value, last_glyph: &str| -> Result<_> {
        let live = shown["text"].as_str().context("queue buffer snapshot")?;
        let tree = agent_doc_queue::queue_tree::queue_tree(
            live,
            &agent_doc_queue::queue_tree::QueueTreeOptions::default(),
        )?;
        let glyphs = tree
            .nodes
            .iter()
            .map(|node| json!({ "line": node.line - 1, "label": node.glyph, "tooltip": format!("agent-doc queue: {}", node.tooltip) }))
            .collect::<Vec<_>>();
        expect!(
            tree.nodes
                .last()
                .is_some_and(|node| node.glyph == last_glyph),
            "the last row of the fixture must have glyph {last_glyph}: {live}"
        );
        expect!(
            shown["inlay_enabled"] == true && shown["hints"] == json!(glyphs),
            "a session buffer must show the native glyph of every row: {shown}, native {glyphs:?}"
        );
        Ok(tree)
    };
    let shown = queue_tree_shown(&mut editor, "📥")?;
    let tree = compare_hints(&shown, "📥")?;
    let closed = tree
        .nodes
        .iter()
        .find(|node| node.closed && node.end_line > node.line)
        .context("the queue has no closed subtree")?;
    let hidden = (closed.line..=closed.end_line).collect::<Vec<_>>();
    expect!(
        shown["foldmethod"] == "expr" && shown["hidden"] == json!(hidden),
        "a session buffer must fold its closed subtree: {shown}, expected lines {hidden:?}"
    );
    expect!(
        shown["fold_texts"][0]
            .as_str()
            .is_some_and(|text| text.contains(&closed.glyph)),
        "the closed fold must show the bridge's collapsed text: {shown}"
    );

    editor.command(Action::SplitRight, 0)?;
    editor.open("plain.md")?;
    let live = editor.text("doc.md")?;
    let start = char_offset(&live, pending_row);
    editor.splice(
        "doc.md",
        start,
        start + pending_row.chars().count(),
        "- ### ~~Fix gamma [#q-gamma]~~",
    )?;
    let shown = queue_tree_shown(&mut editor, "✓")?;
    compare_hints(&shown, "✓")?;

    let plain_path = editor.path("plain.md");
    let shown = editor.request(json!({
        "command": "queue_tree_shown", "path": plain_path, "timeout_ms": 500,
    }))?;
    expect!(
        shown["inlay_enabled"] == false && shown["foldmethod"] == "manual",
        "other Markdown must keep its own settings: {shown}"
    );
    editor.shutdown()
}

/// The queue view (`:AgentDocQueue`, `M-x agent-doc-queue`) shows the bridge's `agent-doc/queueView` of the live
/// buffer, unsaved rows included, line for line as the native view.
fn l2_queue_view_matches_native(run: &Run) -> Result<()> {
    let body = session_doc(
        "view",
        "<!-- agent:queue id=\"main\" -->\n- do the first thing [#alpha]\n<!-- /agent:queue -->\n",
    );
    let project = Project::new(&[("doc.md", &body)])?;
    let mut editor = L2Editor::start(run, &project)?;
    editor.open("doc.md")?;
    editor.settle(&project, "doc.md")?;
    let live = editor.type_before(
        "doc.md",
        "<!-- /agent:queue -->",
        "- an unsaved row [#beta]\n",
    )?;
    let shown = editor.queue_view("doc.md")?;
    let width = shown["width"].as_u64().context("width")?.max(24);
    let native: Value = serde_json::from_str(&agent_doc_queue::queue_view::queue_view_json(
        &live,
        &json!({ "width": width }).to_string(),
    )?)?;
    expect!(
        shown["view"] == native,
        "the view the client showed must be the native view of the live buffer:\n{}\nnative:\n{native}",
        shown["view"]
    );
    let lines = shown["lines"]
        .as_array()
        .context("lines")?
        .iter()
        .map(|line| line.as_str().unwrap_or_default().to_string())
        .collect::<Vec<_>>();
    let expected = native["text"]
        .as_str()
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect::<Vec<_>>();
    expect!(
        lines == expected && lines.iter().any(|line| line.contains("unsaved row")),
        "the scratch split must show the view's text: {lines:?}, expected {expected:?}"
    );
    expect!(
        !std::fs::read_to_string(project.file("doc.md"))?.contains("unsaved row"),
        "the view reads the buffer, not the file"
    );
    if run.kind == BridgeEditorKind::Nvim {
        let path = editor.path("doc.md");
        let selected = editor.request(json!({
            "command": "queue_view",
            "path": path,
            "lens": ["By queue", "Done", "3 per group"],
            "timeout_ms": WAIT.as_millis() as u64,
        }))?;
        let expected: Value = serde_json::from_str(&agent_doc_queue::queue_view::queue_view_json(
            &live,
            &json!({"width": width, "group_by": "queue", "states": ["done"], "limit": 3})
                .to_string(),
        )?)?;
        expect!(
            selected["view"] == expected,
            "the selected lens must use the bridge's option values: {selected}"
        );
        let lens_file = editor
            .state
            .path()
            .join("state/nvim/agent-doc/queue-lens.json");
        let lenses: Value = serde_json::from_slice(&std::fs::read(&lens_file)?)?;
        let key = project
            .root
            .to_str()
            .context("UTF-8 temporary project path")?;
        expect!(
            lenses[key] == json!({"group_by": "queue", "states": ["done"], "limit": 3}),
            "the lens must be saved for the project: {lenses}"
        );
        let reopened = editor.request(json!({
            "command": "queue_view",
            "path": path,
            "check_hidden_follow": true,
            "timeout_ms": WAIT.as_millis() as u64,
        }))?;
        expect!(
            reopened["view"] == expected,
            "reopening the view must use the saved lens: {reopened}"
        );
        expect!(
            reopened["followed_after_close"] == false,
            "editing the source must not reopen or steal focus from a closed Queue View: {reopened}"
        );
    }
    editor.shutdown()
}

/// The editor saves an agent's response when the bridge asks
/// (`agent-doc/persistCurrent`), so the write finishes without the
/// operator saving; a request naming another revision writes nothing.
fn l2_persist_current_exact(run: &Run) -> Result<()> {
    let body = session_doc(
        "persist",
        "# Persist\n\n<!-- agent:exchange -->\nWhat is the answer?\n<!-- /agent:exchange -->\n",
    );
    let project = Project::new(&[("doc.md", &body)])?;
    let file = project.file("doc.md");
    let mut editor = L2Editor::start(run, &project)?;
    editor.open("doc.md")?;
    editor.type_after(
        "doc.md",
        "What is the answer?\n",
        "Typed before the answer.\n",
    )?;
    editor.settle(&project, "doc.md")?;
    let other = agent_doc_hash::content_hash("another revision");
    let refused = editor.persist("doc.md", Some(&other))?;
    expect!(
        refused["answer"]["outcome"] == "rejected" && refused["modified"] == true,
        "a request naming another revision must be rejected and save nothing: {refused}"
    );
    expect!(
        std::fs::read_to_string(&file)? == body,
        "a rejected request wrote the file"
    );

    let mut write = AgentWrite::start(&project, "doc.md", "Forty-two.")?;
    let deadline = Instant::now() + WAIT * 2;
    let status = loop {
        if let Some(status) = write.finished()? {
            break status;
        }
        if Instant::now() >= deadline {
            return Err(violation(format!(
                "the agent write never finished; stderr:\n{}",
                write.stderr()
            )));
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    expect!(
        status.success(),
        "the agent write must finish once {} saved: {status:?}\n{}",
        editor.name(),
        write.stderr()
    );
    let text = editor.text("doc.md")?;
    expect!(
        text.contains("Forty-two.")
            && text.contains("Typed before the answer.")
            && std::fs::read_to_string(&file)? == text,
        "the disk must hold the buffer {} saved: {text:?}",
        editor.name()
    );
    expect!(
        !editor.modified("doc.md")?,
        "the saved buffer must not stay modified"
    );
    expect!(
        project
            .ops_log()
            .contains("retained_persistence_bridge_save_requested"),
        "the controller never staged a bridge save"
    );
    editor.shutdown()
}

/// The editor's bridge holds the document on the reliable-sync liveness
/// plane while it is attached: one registration naming the bridge's pid, the
/// kind and its column, with receipts because the client saves on request.
/// Stopping the client retires it, starting it again registers again, and
/// quitting the editor retires it.
fn l2_liveness_membership_published(run: &Run) -> Result<()> {
    let body = session_doc("liveness", "# Liveness\none\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let mut editor = L2Editor::start(run, &project)?;
    editor.open("doc.md")?;
    editor.settle(&project, "doc.md")?;
    let expected = plane_capabilities(run.kind, true);
    let live = project.wait_plane("doc.md", "the attached bridge never registered", |live| {
        !live.is_empty()
    })?;
    let identity = format!("{}:{}:", run.kind.identity_prefix(), live[0].pid);
    expect!(
        live.len() == 1
            && live[0].pid != editor.pid
            && live[0].editor_kind == run.kind.as_str()
            && live[0].editor_id.starts_with(&identity)
            && live[0].capabilities == expected,
        "the plane must hold one registration of the bridge (not the editor, pid {}), {} and {expected:?}: {live:?}",
        editor.pid,
        run.kind
    );
    let first = live[0].pid;
    editor.detach("doc.md")?;
    project.wait_plane(
        "doc.md",
        "stopping the client never retired the registration",
        |live| live.is_empty(),
    )?;
    editor.reattach("doc.md")?;
    let again = project.wait_plane(
        "doc.md",
        "a restarted client never registered again",
        |live| live.len() == 1,
    )?;
    expect!(
        again[0].pid != first,
        "a restarted client runs a new bridge: {again:?}"
    );
    editor.shutdown()?;
    project.wait_plane(
        "doc.md",
        "quitting the editor never retired the registration",
        |live| live.is_empty(),
    )?;
    Ok(())
}

/// The editor's answer to the save the bridge asks for reaches the
/// controller as a typed receipt for that exact revision.
fn l2_persist_receipt_recorded(run: &Run) -> Result<()> {
    let body = session_doc(
        "receipt",
        "# Receipt\n\n<!-- agent:exchange -->\nWhat is the answer?\n<!-- /agent:exchange -->\n",
    );
    let project = Project::new(&[("doc.md", &body)])?;
    let file = project.file("doc.md");
    let mut editor = L2Editor::start(run, &project)?;
    editor.open("doc.md")?;
    editor.settle(&project, "doc.md")?;
    let mut write = AgentWrite::start(&project, "doc.md", "Forty-two.")?;
    let deadline = Instant::now() + WAIT * 2;
    let status = loop {
        if let Some(status) = write.finished()? {
            break status;
        }
        if Instant::now() >= deadline {
            return Err(violation(format!(
                "the agent write never finished; stderr:\n{}",
                write.stderr()
            )));
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    expect!(
        status.success(),
        "the agent write must finish once {} saved: {status:?}\n{}",
        editor.name(),
        write.stderr()
    );
    let saved = std::fs::read_to_string(&file)?;
    let hash = format!("content_hash={}", agent_doc_hash::content_hash(&saved));
    let receipts = l2_ops(
        &project,
        run.kind,
        "controller_crdt_replica_persist_receipt",
    );
    expect!(
        saved.contains("Forty-two.")
            && receipts.iter().any(|line| line.contains(&hash)
                && line.contains("outcome=saved")
                && line.contains("recorded=true")),
        "the controller never recorded {}'s saved receipt for {hash}: {receipts:?}",
        editor.name()
    );
    editor.shutdown()
}

/// Moving the editor's caret publishes it, debounced, as the replica's presence
/// in code points, on multi-byte text.
fn l2_caret_presence_published(run: &Run) -> Result<()> {
    let body = session_doc(
        "presence",
        "# Presence\n日本語 the caret line\nsecond line\n",
    );
    let project = Project::new(&[("doc.md", &body)])?;
    let mut editor = L2Editor::start(run, &project)?;
    editor.open("doc.md")?;
    let text = editor.settle(&project, "doc.md")?;
    let agent = AgentPeer::attach(&project, "doc.md")?;
    for needle in ["caret", "second"] {
        let offset = char_offset(&text, needle);
        editor.caret("doc.md", Some(offset))?;
        agent.presence_becomes(
            run.kind.as_str(),
            Presence {
                cursor: u32::try_from(offset).ok(),
                selection: None,
            },
        )?;
    }
    agent.detach()?;
    editor.shutdown()
}

/// The buffer's state (`b:agent_doc_state`, `agent-doc-state`) follows `agent-doc/documentState`: attached on open,
/// attached and idle again after a delivery, detached once the session
/// marker is emptied.
fn l2_document_state_reports_attachment(run: &Run) -> Result<()> {
    let body = session_doc("state", "# State\none\n");
    let project = Project::new(&[("doc.md", &body)])?;
    let mut editor = L2Editor::start(run, &project)?;
    editor.open("doc.md")?;
    let attached = editor.state("doc.md", "attached", Some("idle"))?;
    expect!(
        attached["statusline"] == "agent-doc",
        "an attached, idle buffer shows `agent-doc`: {attached}"
    );
    let mut agent = AgentPeer::attach(&project, "doc.md")?;
    agent.insert_after("one\n", "agent line\n")?;
    editor.shows(
        "doc.md",
        &session_doc("state", "# State\none\nagent line\n"),
    )?;
    editor.state("doc.md", "attached", Some("idle"))?;
    editor.delete("doc.md", "state")?;
    let detached = editor.state("doc.md", "detached", None)?;
    expect!(
        detached["statusline"] == "agent-doc: detached",
        "a detached buffer says so: {detached}"
    );
    agent.detach()?;
    editor.shutdown()
}
