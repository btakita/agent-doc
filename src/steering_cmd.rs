//! `agent-doc steering <FILE>` — poll or follow mid-turn operator steering
//! (`#midturn-steering`).
//!
//! The in-turn delivery path is the `PostToolUse` hook
//! (`agent-doc hook steering-post-tool-use`). This command is the same core
//! for harnesses without a post-tool hook (OpenCode) and for monitors: a
//! one-shot poll prints the settled steering since this consumer's last
//! poll; `--follow` watches the document (filesystem events, per
//! `#reactive-boundary-ingress`) and prints one JSON line per settled batch.
//! Each mode keeps its own watermark, so polling never steals steering from
//! the hook. Polls keep reporting unsurfaced changes after the cycle closes,
//! until the next preflight re-seeds (`#closeout-steering`).

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};

use agent_doc_session_check_io::midturn_steering::{
    self as steering, CONSUMER_CLI, CONSUMER_FOLLOW, SteeringReport,
};

fn print_report(
    report: Option<SteeringReport>,
    reported_closeout: Option<String>,
    json: bool,
) -> Result<()> {
    if json {
        let mut value = match report {
            Some(report) => serde_json::to_value(&report)?,
            None => serde_json::json!({ "items": [], "pending": 0 }),
        };
        if let Some(reported_closeout) = reported_closeout {
            value["reported_closeout"] = serde_json::Value::String(reported_closeout);
        }
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    let rendered = report.as_ref().and_then(SteeringReport::render);
    let notice = report
        .as_ref()
        .and_then(|report| report.low_priority_notice.clone());
    let pending = report.as_ref().map(|report| report.pending).unwrap_or(0);
    match rendered {
        Some(context) => println!("{context}"),
        None if pending > 0 => {
            println!("[agent-doc] no settled steering yet; {pending} item(s) still being typed");
        }
        None if notice.is_none() => println!("[agent-doc] no new operator steering"),
        None => {}
    }
    if let Some(notice) = notice {
        println!("{notice}");
    }
    if let Some(reported_closeout) = reported_closeout {
        println!("{reported_closeout}");
    }
    Ok(())
}

fn reported_closeout_for(file: &Path, consumer: &str, record: bool) -> Option<String> {
    match steering::reported_closeout_midturn_checkpoint(file, consumer, record) {
        Ok(value) => value,
        Err(err) => {
            eprintln!(
                "[agent-doc] reported closeout checkpoint skipped for {}: {err:#}",
                file.display()
            );
            None
        }
    }
}

pub fn run(file: &Path, json: bool, peek: bool, follow: bool, token: Option<&str>) -> Result<()> {
    anyhow::ensure!(file.is_file(), "document not found: {}", file.display());
    if let Some(token) = token {
        println!("{}", steering::take_steering_surrogate(file, token)?);
        return Ok(());
    }
    if !follow {
        let report = steering::observe(file, CONSUMER_CLI, !peek)?;
        let reported_closeout = reported_closeout_for(file, CONSUMER_CLI, !peek);
        return print_report(report, reported_closeout, json);
    }
    follow_document(file)
}

/// Stream settled steering as JSON lines until interrupted.
///
/// Filesystem events wake the loop; the bounded timeout exists only so an
/// item held by the debounce is re-evaluated once its quiet period elapses
/// (no further event will arrive for a settled document).
fn follow_document(file: &Path) -> Result<()> {
    use ::notify::RecursiveMode;
    use agent_doc_watch_io::{ResourceAwareWatcher, WatchBackend, WatchFallback};

    let canonical = file
        .canonicalize()
        .with_context(|| format!("canonicalize {}", file.display()))?;
    let parent = canonical
        .parent()
        .context("document has no parent directory")?
        .to_path_buf();
    let (tx, rx) = std::sync::mpsc::channel();
    let mut watcher = ResourceAwareWatcher::new(tx, Duration::from_millis(500))?;
    if watcher.backend() == WatchBackend::Polling {
        eprintln!(
            "[agent-doc] steering follow: native file-watch quota is exhausted; using bounded polling"
        );
    }
    if watcher.watch(&parent, RecursiveMode::NonRecursive)? == WatchFallback::Activated {
        eprintln!(
            "[agent-doc] steering follow: native file-watch quota is exhausted; switched to bounded polling"
        );
    }
    let mut pending = 0usize;
    loop {
        if let Some(report) = steering::observe(&canonical, CONSUMER_FOLLOW, true)? {
            pending = report.pending;
            if !report.items.is_empty() || report.low_priority_notice.is_some() {
                println!("{}", serde_json::to_string(&report)?);
            }
        }
        if let Some(reported_closeout) = reported_closeout_for(&canonical, CONSUMER_FOLLOW, true) {
            println!(
                "{}",
                serde_json::json!({ "reported_closeout": reported_closeout })
            );
        }
        let wait = if pending > 0 {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(30)
        };
        match rx.recv_timeout(wait) {
            Ok(Ok(event)) => {
                if !event.paths.iter().any(|path| path == &canonical) {
                    continue;
                }
            }
            Ok(Err(error)) => match watcher.recover_from_event_error(&error)? {
                WatchFallback::Activated => eprintln!(
                    "[agent-doc] steering follow: native file-watch quota is exhausted; switched to bounded polling"
                ),
                WatchFallback::Unchanged => {
                    eprintln!("[agent-doc] steering follow watch error: {error}")
                }
            },
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                anyhow::bail!("steering follow: file watcher stopped")
            }
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The project a dataset/explain read targets: `file`'s, else the current
/// directory's.
fn gate_log_project(file: Option<&Path>) -> Result<std::path::PathBuf> {
    let anchor = match file {
        Some(file) => {
            anyhow::ensure!(file.is_file(), "document not found: {}", file.display());
            file.to_path_buf()
        }
        None => std::env::current_dir().context("current directory")?,
    };
    agent_doc_fs::find_project_root(&anchor).with_context(|| {
        format!(
            "no agent-doc project (.agent-doc/) above {}",
            anchor.display()
        )
    })
}

/// `agent-doc steering dataset [--json] [--file <FILE>] [--limit N]`
/// (`#steergatelog`): read-only export of the completion-gate decision log.
pub fn run_dataset(file: Option<&Path>, json: bool, limit: Option<usize>) -> Result<()> {
    use agent_doc_session_check_io::steering_gate_log::{self as gate_log, GateLabel};
    let root = gate_log_project(file)?;
    let document = file.map(|file| gate_log::document_key(&root, file));
    let window = match file {
        Some(file) => gate_log::label_window_ms_for(file),
        None => agent_doc_project_config_io::load_project_for_doc(&root.join("."))
            .agent_doc_steering_label_window_ms
            .unwrap_or(gate_log::DEFAULT_LABEL_WINDOW_MS),
    };
    let mut rows = gate_log::export_dataset(&root, document.as_deref(), now_ms(), window)?;
    if let Some(limit) = limit {
        let skip = rows.len().saturating_sub(limit);
        rows.drain(..skip);
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    let count = |label: Option<GateLabel>| rows.iter().filter(|r| r.row.label == label).count();
    println!(
        "[agent-doc] steering gate dataset: {} row(s) in {} — premature={} late={} on_time={} open={}",
        rows.len(),
        root.display(),
        count(Some(GateLabel::Premature)),
        count(Some(GateLabel::Late)),
        count(Some(GateLabel::OnTime)),
        count(None),
    );
    println!("[agent-doc] export with `agent-doc steering dataset --json`");
    Ok(())
}

/// `agent-doc steering --explain [FILE] [--json]` (`#steergateperceptron`):
/// the learned gate's weights and each feature's contribution to the latest
/// logged decision. Read-only.
pub fn run_explain(file: Option<&Path>, json: bool) -> Result<()> {
    use agent_doc_debounce::learned_gate::{FEATURE_NAMES, GateZone};
    use agent_doc_session_check_io::steering_gate_log as gate_log;
    let root = gate_log_project(file)?;
    let operator = gate_log::operator_id();
    let weights = gate_log::load_weights(&root, &operator)?;
    let enabled =
        gate_log::learned_gate_enabled(&file.map_or_else(|| root.join("."), Path::to_path_buf));
    let document = file.map(|file| gate_log::document_key(&root, file));
    let latest = gate_log::latest_row(&root, document.as_deref())?;
    let decision = latest.as_ref().map(|row| {
        let probability = weights.probability(&row.features);
        serde_json::json!({
            "row": row,
            "probability": probability,
            "zone": GateZone::of(probability).as_str(),
            "score": weights.score(&row.features),
            "contributions": weights.contributions(&row.features).iter().map(|c| serde_json::json!({
                "feature": c.feature,
                "value": c.value,
                "weight": c.weight,
                "contribution": c.contribution,
            })).collect::<Vec<_>>(),
        })
    });
    if json {
        let value = serde_json::json!({
            "project": root.display().to_string(),
            "operator": operator,
            "learned_gate_enabled": enabled,
            "updates": weights.updates,
            "weights": FEATURE_NAMES.iter().zip(&weights.weights)
                .map(|(name, weight)| serde_json::json!({"feature": name, "weight": weight}))
                .collect::<Vec<_>>(),
            "latest_decision": decision,
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    println!(
        "[agent-doc] learned completion gate: {} (operator {operator}, {} labelled update(s); send >= 0.8, hold <= 0.3, deterministic tier in between)",
        if enabled {
            "on"
        } else {
            "off (deterministic only)"
        },
        weights.updates,
    );
    println!("weights:");
    for (name, weight) in FEATURE_NAMES.iter().zip(&weights.weights) {
        println!("  {name:<32} {weight:>8.3}");
    }
    match latest {
        None => println!("latest decision: none logged yet"),
        Some(row) => {
            let probability = weights.probability(&row.features);
            println!(
                "latest decision: {} {} ({}) at {} — tier {}, decision {}, label {}",
                row.document,
                row.phase.as_str(),
                row.consumer,
                row.decided_at_ms,
                row.tier.as_str(),
                row.decision,
                row.label.map_or("open", |label| label.as_str()),
            );
            println!(
                "  p(finished) = {probability:.3} -> {} (score {:.3})",
                GateZone::of(probability).as_str(),
                weights.score(&row.features)
            );
            println!("  contributions (weight x value):");
            for c in weights.contributions(&row.features) {
                if c.value != 0.0 {
                    println!(
                        "    {:<32} {:>8.3} = {:>7.3} x {:.3}",
                        c.feature, c.contribution, c.weight, c.value
                    );
                }
            }
        }
    }
    Ok(())
}
