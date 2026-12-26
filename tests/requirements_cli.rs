use agent_doc_test_support::ProjectControllerReaper;
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

const TOPIC: &str = "docs/topics/steering-handoff.md";
const PILOT: &str = "agent-doc-session-check-io/src/midturn_steering.rs";
const CONTRACT: &str = "docs/reference/active-turn-lifecycle-and-replay.md";

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_agent-doc"))
        .current_dir(root)
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .arg("requirements")
        .args(args)
        .output()
        .unwrap()
}

fn json_result(output: Output) -> Value {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn steering_topic_exposes_both_rounds_and_traces_acceptance() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let current = json_result(run(root, &["current", TOPIC]));
    assert_eq!(
        current["requirements"]["reference-delivery"]["revision"],
        "reference-delivery-v2"
    );
    assert!(current["requirements"]["global-application-order"].is_null());

    let history = json_result(run(root, &["history", TOPIC]));
    let records = &history["topic"]["records"];
    assert_eq!(
        records["round-one"]["baseline"],
        records["round-two"]["baseline"]
    );
    assert_eq!(
        records["round-one-immediate"]["result"],
        records["round-one-buffered"]["result"]
    );
    assert!(
        records["round-two-immediate"]["result"]
            .as_str()
            .unwrap()
            .contains("1, 2, 4, 5, 6, 3")
    );
    assert!(
        records["round-two-buffered"]["result"]
            .as_str()
            .unwrap()
            .contains("4, 5, 6, 1, 2, 3")
    );

    let traced = json_result(run(root, &["explain", TOPIC, "reference-delivery-v2"]));
    assert_eq!(
        traced["related"]["reference-delivery-decision"]["resolved"]["state"],
        "accepted"
    );
    assert_eq!(
        traced["related"]["handoff-replay"]["resolved"]["path"],
        PILOT
    );
    assert_eq!(
        traced["related"]["compact-reference-handoff"]["resolved"]["path"],
        CONTRACT
    );

    let result = json_result(run(root, &["match", TOPIC, "result-crosses-ownership"]));
    let matches = result["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 2);
    assert_eq!(matches[0]["status"], "proposed");
    assert_eq!(
        matches[0]["match"]["bindings"]["result"],
        "round-two-buffered"
    );
    assert_eq!(matches[0]["match"]["evidence"].as_array().unwrap().len(), 3);
}

#[test]
fn topic_apply_rejects_changes_to_either_reviewed_input() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let _controller = ProjectControllerReaper::under(root);
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .status()
            .unwrap()
            .success()
    );
    fs::create_dir(root.join(".agent-doc")).unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR"));
    for relative in [TOPIC, PILOT, CONTRACT, "decisions.md"] {
        let destination = root.join(relative);
        fs::create_dir_all(destination.parent().unwrap()).unwrap();
        fs::copy(source.join(relative), destination).unwrap();
    }
    let base = fs::read_to_string(root.join(TOPIC)).unwrap();
    let proposed = format!("{base}\n<!-- Proposed editorial note -->\n");
    fs::write(root.join("proposed.md"), &proposed).unwrap();
    let preview = json_result(run(root, &["preview", TOPIC, "proposed.md"]));
    assert!(
        preview["diff"]
            .as_str()
            .unwrap()
            .contains("+<!-- Proposed editorial note -->")
    );
    let args = [
        "apply",
        TOPIC,
        "proposed.md",
        "--base-revision",
        preview["base_revision"].as_str().unwrap(),
        "--proposal-revision",
        preview["proposal_revision"].as_str().unwrap(),
    ];

    let changed_base = format!("{base}\nNew operator note.\n");
    fs::write(root.join(TOPIC), &changed_base).unwrap();
    let stale_base = run(root, &args);
    assert!(!stale_base.status.success());
    assert!(String::from_utf8_lossy(&stale_base.stderr).contains("topic changed since preview"));
    assert_eq!(fs::read_to_string(root.join(TOPIC)).unwrap(), changed_base);

    fs::write(root.join(TOPIC), &base).unwrap();
    fs::write(
        root.join("proposed.md"),
        format!("{proposed}\nUnreviewed change.\n"),
    )
    .unwrap();
    let stale_proposal = run(root, &args);
    assert!(!stale_proposal.status.success());
    assert!(
        String::from_utf8_lossy(&stale_proposal.stderr).contains("proposal changed since preview")
    );
    assert_eq!(fs::read_to_string(root.join(TOPIC)).unwrap(), base);

    fs::write(root.join("proposed.md"), &proposed).unwrap();
    json_result(
        Command::new(env!("CARGO_BIN_EXE_agent-doc"))
            .current_dir(root)
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env(
                "AGENT_DOC_TEST_CONTROLLER_LAUNCH_REASON",
                "apply through the document write queue",
            )
            .arg("requirements")
            .args(args)
            .output()
            .unwrap(),
    );
    assert_eq!(fs::read_to_string(root.join(TOPIC)).unwrap(), proposed);
}
