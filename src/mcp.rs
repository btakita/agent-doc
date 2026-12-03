use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

mod inline_effects;
mod queue_actions;

const MCP_PROTOCOL_VERSION: &str = "2025-06-18";
const MCP_REPLAY_REQUEST_ENV: &str = "AGENT_DOC_MCP_REPLAY_REQUEST";
const MCP_REPLAY_REQUEST_MAX_BYTES: usize = 96 * 1024;

pub fn serve(project_root: Option<&Path>) -> Result<()> {
    match project_root {
        Some(root) => std::env::set_current_dir(root)
            .with_context(|| format!("failed to enter MCP project root {}", root.display()))?,
        // `#skillinstallconfigpath`: with no explicit root, walk up from the
        // working directory to the nearest project. The installed Codex config
        // no longer carries an absolute `--project-root`, because baking the
        // installing machine's path into a tracked project file made it churn
        // per operator. A harness that spawns the server anywhere inside the
        // project still lands on the right root; outside any project we simply
        // stay put, which is what an absent flag already did.
        None => {
            if let Some(root) = agent_doc_fs::find_project_root(Path::new("."))
                && let Err(err) = std::env::set_current_dir(&root)
            {
                eprintln!(
                    "warning: failed to enter resolved MCP project root {}: {err}",
                    root.display()
                );
            }
        }
    }

    let stdin = io::stdin();
    let mut stdout = io::stdout();
    if let Some(line) = std::env::var_os(MCP_REPLAY_REQUEST_ENV) {
        // SAFETY: MCP serve is still single-threaded here; no worker has been
        // started that could concurrently inspect or mutate the environment.
        unsafe { std::env::remove_var(MCP_REPLAY_REQUEST_ENV) };
        serve_line(&line.to_string_lossy(), &mut stdout)?;
    }
    for line in stdin.lock().lines() {
        let line = line.context("failed to read MCP stdin")?;
        if line.trim().is_empty() {
            continue;
        }
        serve_line(&line, &mut stdout)?;
    }
    Ok(())
}

fn serve_line(line: &str, stdout: &mut impl Write) -> Result<()> {
    maybe_reexec_fresh_mcp_for_request(line);
    if let Some(response) = handle_message(line) {
        writeln!(stdout, "{}", response).context("failed to write MCP response")?;
        stdout.flush().context("failed to flush MCP response")?;
    }
    Ok(())
}

fn maybe_reexec_fresh_mcp_for_request(line: &str) {
    if line.len() > MCP_REPLAY_REQUEST_MAX_BYTES || !message_calls_mutating_tool(line) {
        return;
    }
    let Ok(true) = mcp_binary_is_stale() else {
        return;
    };

    #[cfg(all(unix, not(test)))]
    {
        use std::os::unix::process::CommandExt;

        let current_exe = std::env::current_exe().ok();
        let current_exe_launchable = current_exe
            .as_ref()
            .and_then(|path| std::fs::metadata(path).ok())
            .map(|metadata| metadata.is_file())
            .unwrap_or(false);
        let resolved_fresh = crate::lib_install::default_binary_target_dir()
            .ok()
            .map(|dir| dir.join(crate::lib_install::platform_binary_name()));
        let candidates = agent_doc_supervisor::reexec::build_reexec_candidates(
            resolved_fresh,
            current_exe,
            current_exe_launchable,
        );
        let args: Vec<_> = std::env::args_os().skip(1).collect();

        for (candidate, note) in candidates {
            let error = Command::new(&candidate)
                .args(&args)
                .env(MCP_REPLAY_REQUEST_ENV, line)
                .exec();
            eprintln!(
                "[mcp] fresh-binary exec handoff failed candidate={} note={} error={}",
                candidate.display(),
                note,
                error
            );
        }
    }
}

fn message_calls_mutating_tool(line: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    if value.get("method").and_then(Value::as_str) != Some("tools/call") {
        return false;
    }
    matches!(
        value
            .get("params")
            .and_then(Value::as_object)
            .and_then(|params| params.get("name"))
            .and_then(Value::as_str),
        Some(
            "agent_doc_admit"
                | "agent_doc_preflight"
                | "agent_doc_finalize"
                | "agent_doc_inline_effect"
                | "agent_doc_queue_action"
                | "agent_doc_session_check"
                | "agent_doc_steering"
        )
    )
}

pub(crate) fn handle_message(line: &str) -> Option<Value> {
    let value = match serde_json::from_str::<Value>(line) {
        Ok(value) => value,
        Err(err) => {
            return Some(error_response(
                Value::Null,
                -32700,
                format!("parse error: {err}"),
            ));
        }
    };

    let Some(object) = value.as_object() else {
        return Some(error_response(
            Value::Null,
            -32600,
            "invalid JSON-RPC request".to_string(),
        ));
    };

    let id = object.get("id").cloned();
    let response_id = id.clone().unwrap_or(Value::Null);
    let Some(method) = object.get("method").and_then(Value::as_str) else {
        return id
            .map(|_| error_response(response_id, -32600, "missing JSON-RPC method".to_string()));
    };

    id.as_ref()?;

    let result = match method {
        "initialize" => Ok(initialize_result(object.get("params"))),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(tools_list_result()),
        "tools/call" => handle_tools_call(object.get("params")),
        _ => Err(McpProtocolError::new(
            -32601,
            format!("method not found: {method}"),
        )),
    };

    Some(match result {
        Ok(result) => success_response(response_id, result),
        Err(err) => error_response(response_id, err.code, err.message),
    })
}

fn initialize_result(params: Option<&Value>) -> Value {
    let protocol_version = params
        .and_then(|params| params.get("protocolVersion"))
        .and_then(Value::as_str)
        .unwrap_or(MCP_PROTOCOL_VERSION);
    let negotiated = if protocol_version == MCP_PROTOCOL_VERSION {
        protocol_version
    } else {
        MCP_PROTOCOL_VERSION
    };

    json!({
        "protocolVersion": negotiated,
        "capabilities": {
            "tools": {
                "listChanged": false
            }
        },
        "serverInfo": {
            "name": "agent-doc",
            "title": "agent-doc MCP Server",
            "version": env!("CARGO_PKG_VERSION")
        },
        "instructions": "Use agent_doc_admit before answering a live session prompt, then agent_doc_finalize for binary-owned closeout; do not patch session documents directly. When a compact operator-steering reference names agent_doc_steering, call it with the supplied absolute file and token instead of asking for the multi-page payload in chat. Never emit a terminal final answer before agent_doc_finalize succeeds: keep progress pre-closeout, because Codex Stop must otherwise continue the same turn to preserve the response. A successful finalize result is the terminal closeout report and includes any queue continuation, so do not follow it with agent_doc_session_check. That tool remains available for explicit diagnostics."
    })
}

fn string_property(description: Option<&str>) -> Value {
    let mut property = Map::new();
    property.insert("type".to_string(), Value::String("string".to_string()));
    if let Some(description) = description {
        property.insert(
            "description".to_string(),
            Value::String(description.to_string()),
        );
    }
    Value::Object(property)
}

fn bool_property(description: Option<&str>) -> Value {
    let mut property = Map::new();
    property.insert("type".to_string(), Value::String("boolean".to_string()));
    if let Some(description) = description {
        property.insert(
            "description".to_string(),
            Value::String(description.to_string()),
        );
    }
    Value::Object(property)
}

fn string_array_property(description: Option<&str>) -> Value {
    let mut property = Map::new();
    property.insert("type".to_string(), Value::String("array".to_string()));
    property.insert("items".to_string(), json!({ "type": "string" }));
    if let Some(description) = description {
        property.insert(
            "description".to_string(),
            Value::String(description.to_string()),
        );
    }
    Value::Object(property)
}

fn finalize_input_schema() -> Value {
    let mut properties = Map::new();
    properties.insert(
        "file".to_string(),
        string_property(Some("Path to the session document.")),
    );
    properties.insert(
        "response".to_string(),
        string_property(Some("Assistant response or template patchback body.")),
    );
    properties.insert(
        "recap".to_string(),
        string_property(Some(
            "Optional turn recap body. On a template closeout this is written as `<!-- patch:recap -->` ... `<!-- /patch:recap -->` when `response` does not already contain a non-blank recap patch. A template closeout is refused before capture when both `response` and this field lack a non-blank recap. Not required for a non-template finalize, or when `response` already carries the block. Stop-hook repair of an already captured response is exempt.",
        )),
    );
    properties.insert(
        "template".to_string(),
        bool_property(Some("Treat the response as a template patchback body.")),
    );
    properties.insert(
        "stream".to_string(),
        bool_property(Some("Use stream-mode write semantics.")),
    );
    properties.insert(
        "ipc".to_string(),
        bool_property(Some("Use IPC-mode write semantics.")),
    );
    properties.insert(
        "done".to_string(),
        string_array_property(Some(
            "Optional backlog ids to mark done, equivalent to repeated --done.",
        )),
    );
    properties.insert(
        "pending_add".to_string(),
        string_array_property(Some(
            "Legacy name for backlog_add. Optional backlog items to add.",
        )),
    );
    properties.insert(
        "backlog_add".to_string(),
        string_array_property(Some(
            "Optional backlog items to add, equivalent to repeated --backlog-add.",
        )),
    );
    properties.insert(
        "pending_add_back".to_string(),
        string_array_property(Some(
            "Legacy name for backlog_add_back. Optional backlog items to append.",
        )),
    );
    properties.insert(
        "backlog_add_back".to_string(),
        string_array_property(Some(
            "Optional backlog items to append, equivalent to repeated --backlog-add-back.",
        )),
    );
    for key in [
        "backlog_add_to",
        "backlog_add_gated",
        "backlog_add_after",
        "backlog_add_before",
        "pending_add_to",
        "pending_add_gated",
        "pending_add_after",
        "pending_add_before",
        "icebox_add",
        "icebox_add_after",
        "icebox_add_before",
        "icebox_add_back",
        "icebox_edit",
        "backlog_edit",
        "backlog_gate",
        "backlog_ungate",
        "backlog_resolve_gate",
        "backlog_set_gate_type",
        "backlog_set_verify",
        "backlog_upsert",
        "pending_edit",
        "pending_gate",
        "pending_ungate",
        "pending_resolve_gate",
        "pending_set_gate_type",
        "pending_set_verify",
        "review_add",
        "review_edit",
        "review_remove",
        "review_resolve",
        "todo_add",
        "todo_done",
        "todo_edit",
        "todo_reopen",
        "todo_remove",
        "commit_sibling",
        "commit_sibling_message",
    ] {
        properties.insert(key.to_string(), string_array_property(None));
    }
    properties.insert("pending_clear".to_string(), bool_property(None));
    properties.insert("backlog_clear".to_string(), bool_property(None));
    properties.insert("icebox_clear".to_string(), bool_property(None));
    properties.insert("backlog_reorder".to_string(), string_property(None));
    properties.insert("icebox_reorder".to_string(), string_property(None));
    properties.insert("pending_reorder".to_string(), string_property(None));
    properties.insert("allow_replace_pending".to_string(), bool_property(None));
    properties.insert("force_disk".to_string(), bool_property(None));
    properties.insert(
        "no_followups".to_string(),
        bool_property(Some(
            "Declare that the response intentionally creates no actionable follow-up work.",
        )),
    );
    properties.insert(
        "no_pending_capture".to_string(),
        bool_property(Some("Legacy name for no_followups.")),
    );
    properties.insert(
        "force_disk_operator_override".to_string(),
        string_property(Some(
            "Required when force_disk=true. Summarize the operator's explicit decision to bypass live-editor convergence.",
        )),
    );
    properties.insert("origin".to_string(), string_property(None));
    properties.insert("status".to_string(), string_property(None));

    json!({
        "type": "object",
        "properties": Value::Object(properties),
        "required": ["file", "response"]
    })
}

fn tools_list_result() -> Value {
    json!({
        "tools": [
            {
                "name": "agent_doc_read",
                "title": "Read agent-doc document",
                "description": "Read a full agent-doc markdown document or one named component body.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "file": { "type": "string", "description": "Path to the session document." },
                        "component": { "type": "string", "description": "Optional component name such as exchange, queue, backlog, or status." }
                    },
                    "required": ["file"]
                }
            },
            {
                "name": "agent_doc_admit",
                "title": "Admit agent-doc response turn",
                "description": "Open a lightweight response-cycle checkpoint for a live session prompt without running legacy preflight maintenance. Omit `file` for the no-argument entrypoint: the binary admits the document this tmux pane claims and returns it as `file`, or refuses by name without guessing.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "file": { "type": "string", "description": "Path to the session document. Omit it to admit the document this tmux pane claims (the no-argument `/agent-doc` / `agent-doc` entrypoint)." }
                    },
                    "required": []
                }
            },
            {
                "name": "agent_doc_preflight",
                "title": "Run agent-doc preflight",
                "description": "Run preflight for a session document and return its JSON report plus captured diagnostics.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "file": { "type": "string", "description": "Path to the session document." },
                        "probe": { "type": "boolean", "description": "When true, run preflight as a side-effect-free probe." }
                    },
                    "required": ["file"]
                }
            },
            {
                "name": "agent_doc_plan",
                "title": "Build agent-doc plan",
                "description": "Derive the structured planning record for a session document, including connected queue-subagent dispatch and unbound-claim recovery actions.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "file": { "type": "string", "description": "Path to the session document." }
                    },
                    "required": ["file"]
                }
            },
            {
                "name": "agent_doc_session_check",
                "title": "Check agent-doc session state",
                "description": "Explicitly diagnose closeout state and active queue continuation. Do not call this after a successful agent_doc_finalize; finalize already returns the terminal closeout report.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "file": { "type": "string", "description": "Path to the session document." }
                    },
                    "required": ["file"]
                }
            },
            {
                "name": "agent_doc_inline_effect",
                "title": "Receipt a harness-owned inline effect",
                "description": "Before any operator-authorized external effect executed inline by the active harness, reserve one stable operation_id with an operation-specific adapter and JSON observation contract. After the native tool returns, settle the returned receipt_id as applied with its exact observation or failed with its observed reason. An unresolved reservation blocks prompt replay and closeout; this tool records evidence and grants no authorization.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "file": { "type": "string", "description": "Path to the admitted session document." },
                        "operation_id": { "type": "string", "description": "Stable id for one effect in the open cycle; present only when reserving." },
                        "adapter": { "type": "string", "description": "Operation-specific observer name; present only when reserving." },
                        "contract": { "type": "object", "description": "Adapter-owned before/expected-state facts; present only when reserving." },
                        "receipt_id": { "type": "string", "description": "Receipt returned by reservation; present only when settling." },
                        "outcome": { "type": "string", "enum": ["applied", "failed"], "description": "Exact native result when settling." },
                        "observation": { "type": "object", "description": "Adapter-owned observed result; required for applied and optional for failed." },
                        "reason": { "type": "string", "description": "Observed failure; required for failed." }
                    },
                    "required": ["file"]
                }
            },
            {
                "name": "agent_doc_queue_action",
                "title": "Apply a connected queue action",
                "description": "Inspect current queue actions when next_action_id is omitted. With an id, apply the exact transition or reserve its native spawn or external command once. Use worker_id to bind the returned native worker or confirm a due heartbeat. A failed receipt stays terminal for unchanged evidence.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "file": { "type": "string", "description": "Path to the session document." },
                        "next_action_id": { "type": "string", "description": "The opaque id returned by admit, finalize, or this tool." },
                        "worker_id": { "type": "string", "description": "Native worker identity from spawn or positive liveness evidence." },
                        "report": {
                            "type": "object",
                            "description": "Complete native worker handback with prose_only=true or exact repository delivery evidence.",
                            "properties": {
                                "response": { "type": "string" },
                                "prose_only": { "type": "boolean" },
                                "source_repo": { "type": "string" },
                                "source_sha": { "type": "string" },
                                "sink_repo": { "type": "string" },
                                "sink_ref": { "type": "string" }
                            },
                            "required": ["response"]
                        },
                        "outcome": { "type": "string", "enum": ["applied", "failed"], "description": "Outcome of a reserved external command, or failed native spawn." },
                        "reason": { "type": "string", "description": "Observed error when outcome is failed." }
                    },
                    "required": ["file"]
                }
            },
            {
                "name": "agent_doc_steering",
                "title": "Resolve compact agent-doc steering",
                "description": "Resolve and consume a one-shot compact steering reference. The token must match its canonical document and active cycle and must be used within five minutes.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "file": { "type": "string", "description": "Absolute path from the compact steering reference." },
                        "token": { "type": "string", "description": "One-shot token from the compact steering reference." }
                    },
                    "required": ["file", "token"]
                }
            },
            {
                "name": "agent_doc_finalize",
                "title": "Finalize agent-doc response",
                "description": "Write an assistant response through the strict agent-doc finalize path, require a committed closeout, and return any next queue continuation without a follow-up session-check. A template closeout also needs a non-blank recap, via `recap` or a `patch:recap` block in `response`.",
                "inputSchema": finalize_input_schema()
            }
        ]
    })
}

fn handle_tools_call(params: Option<&Value>) -> std::result::Result<Value, McpProtocolError> {
    let params = params
        .and_then(Value::as_object)
        .ok_or_else(|| McpProtocolError::invalid_params("tools/call requires params object"))?;
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| McpProtocolError::invalid_params("tools/call requires string name"))?;
    let args = match params.get("arguments") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(args)) => args.clone(),
        Some(_) => {
            return Err(McpProtocolError::invalid_params(
                "tools/call arguments must be an object",
            ));
        }
    };

    let result = match name {
        "agent_doc_read" => tool_read(&args),
        "agent_doc_admit" => tool_admit(&args),
        "agent_doc_preflight" => tool_preflight(&args),
        "agent_doc_plan" => tool_plan(&args),
        "agent_doc_inline_effect" => inline_effects::tool(&args),
        "agent_doc_queue_action" => queue_actions::tool(&args),
        "agent_doc_session_check" => tool_session_check(&args),
        "agent_doc_steering" => tool_steering(&args),
        "agent_doc_finalize" => tool_finalize(&args),
        _ => {
            return Err(McpProtocolError::invalid_params(format!(
                "unknown tool: {name}"
            )));
        }
    };

    Ok(match result {
        Ok(result) => result,
        Err(err) => tool_error_result(format_tool_error(&err)),
    })
}

fn format_tool_error(error: &anyhow::Error) -> String {
    format!("{error:#}")
}

fn tool_read(args: &Map<String, Value>) -> Result<Value> {
    let file = required_path_arg(args, "file")?;
    let component = optional_string_arg(args, "component")?;
    let content = read_document(&file, component.as_deref())?;
    let structured = json!({
        "ok": true,
        "file": file.display().to_string(),
        "component": component,
        "content": content,
    });
    Ok(tool_success_result(content, structured))
}

fn tool_admit(args: &Map<String, Value>) -> Result<Value> {
    ensure_mcp_binary_fresh_for_mutation()?;
    let (file, resolved_from_pane) = admit_target(
        args,
        &std::env::current_dir().context("failed to resolve MCP server working directory")?,
        agent_doc_tmux_io::current_pane_id_from_env().as_deref(),
    )?;
    // `#markdrift`: the model reads the document after admit. Repaint before
    // that read so a reported attempt shows ☑️ and a stopped worker is not 🚧.
    crate::plan::reconcile_visible_claim_markers(&file)?;
    let mut admitted_content = None;
    let admit =
        agent_doc_session_check_io::midturn_steering::admit_with_steering_seed(&file, |file| {
            let content =
                agent_doc_document_realtime_io::try_resolve_current_doc_from_file(file)?.content;
            admitted_content = Some(content.clone());
            Ok(content)
        })?;
    let mut structured = json!({
        "ok": true,
        "file": file.display().to_string(),
        "admission": admit,
    });
    if let Some(guidance) = admitted_content
        .as_deref()
        .and_then(agent_doc_queue::queue_sync_payload::hourglass_resolve_guidance)
    {
        structured["hourglass_resolve_guidance"] = json!(guidance);
    }
    if let Some(pane) = resolved_from_pane {
        structured["resolved_from_pane"] = json!(pane);
        structured["notice"] = json!(pane_document_notice(&file, &pane));
    }
    if let Some(content) = admitted_content.as_deref() {
        queue_actions::add_fields(&mut structured, &file, content);
    }
    Ok(tool_success_result(
        serde_json::to_string_pretty(&structured)?,
        structured,
    ))
}

/// The document `agent_doc_admit` opens a cycle on, and the pane it was
/// resolved from when the caller named none.
///
/// The connected-tool form of the no-argument entrypoint (Grok Build, and any
/// harness admitting through MCP): an absent or blank `file` admits the
/// document `pane` claims, through the same
/// [`agent_doc_session_registry_io::pane_document::resolve_pane_document`] the
/// Claude Code / Codex hooks and `agent-doc document` use. An
/// explicit `file` always wins. A pane that does not resolve to exactly one
/// claimed document is a named error, so nothing is admitted and no document is
/// guessed.
fn admit_target(
    args: &Map<String, Value>,
    cwd: &Path,
    pane: Option<&str>,
) -> Result<(PathBuf, Option<String>)> {
    if let Some(file) = optional_string_arg(args, "file")?
        && !file.trim().is_empty()
    {
        return Ok((PathBuf::from(file), None));
    }
    match agent_doc_session_registry_io::pane_document::resolve_pane_document(cwd, pane) {
        Ok(file) => Ok((file, pane.map(str::to_string))),
        Err(refusal) => bail!(
            "no FILE argument and no single pane claim ({kind}): {refusal}. Nothing was \
             admitted. Do not guess a document or run `agent-doc claim` yourself; report this \
             reason to the operator and stop.",
            kind = refusal.kind()
        ),
    }
}

fn pane_document_notice(file: &Path, pane: &str) -> String {
    format!(
        "[agent-doc] no FILE argument: this turn's FILE is `{}`, the document tmux pane {pane} \
         claims. Use it wherever the workflow says <FILE>.",
        file.display()
    )
}

fn tool_preflight(args: &Map<String, Value>) -> Result<Value> {
    ensure_mcp_binary_fresh_for_mutation()?;
    let file = required_path_arg(args, "file")?;
    let probe = bool_arg(args, "probe", false)?;
    let mut command =
        Command::new(std::env::current_exe().context("failed to resolve agent-doc binary")?);
    command.arg("preflight");
    if probe {
        command.arg("--probe");
    }
    command.arg(&file);
    let output = command
        .output()
        .with_context(|| format!("failed to run preflight for {}", file.display()))?;
    let stdout = String::from_utf8(output.stdout).context("preflight stdout was not UTF-8")?;
    let stderr = String::from_utf8(output.stderr).context("preflight stderr was not UTF-8")?;
    if !output.status.success() {
        bail!(
            "preflight failed for {} with status {}{}\n{}",
            file.display(),
            output.status,
            if stdout.trim().is_empty() {
                String::new()
            } else {
                format!("\nstdout:\n{}", stdout.trim_end())
            },
            stderr.trim_end()
        );
    }

    let report: Value = serde_json::from_str(stdout.trim())
        .with_context(|| format!("preflight for {} did not return JSON", file.display()))?;
    let structured = json!({
        "ok": true,
        "file": file.display().to_string(),
        "probe": probe,
        "report": report,
        "stderr": stderr,
    });
    let text = if stderr.trim().is_empty() {
        serde_json::to_string_pretty(&structured)?
    } else {
        format!(
            "{}\n{}",
            stderr.trim_end(),
            serde_json::to_string_pretty(&structured)?
        )
    };
    Ok(tool_success_result(text, structured))
}

fn tool_plan(args: &Map<String, Value>) -> Result<Value> {
    let file = required_path_arg(args, "file")?;
    crate::plan::reconcile_visible_claim_markers(&file)?;
    let plan = crate::plan::build(&file)?;
    let structured = json!({
        "ok": true,
        "file": file.display().to_string(),
        "plan": plan,
    });
    Ok(tool_success_result(
        serde_json::to_string_pretty(&structured)?,
        structured,
    ))
}

fn tool_session_check(args: &Map<String, Value>) -> Result<Value> {
    ensure_mcp_binary_fresh_for_mutation()?;
    let file = required_path_arg(args, "file")?;
    let report = agent_doc_session_check_io::inspect_read_only_with_warnings(
        &file,
        &agent_doc_closeout_runtime_io::session_check_effects(),
    )?;
    let (ok, status, message) = match report.status {
        agent_doc_session_check_io::SessionCheckStatus::Ok(message) => (true, "ok", message),
        // `#steerinterruptexit`: a successful closeout with operator steering
        // still to answer; `message` carries each item verbatim with its dispatch.
        agent_doc_session_check_io::SessionCheckStatus::SteeringPending(message) => {
            (true, "steering_pending", message)
        }
        agent_doc_session_check_io::SessionCheckStatus::Interrupted(message) => {
            (false, "interrupted", message)
        }
    };
    let continuation = ok
        .then(|| resolve_tool_queue_continuation(&file, "mcp_session_check_queue_continuation"))
        .transpose()?;
    let mut structured = json!({
        "ok": ok,
        "status": status,
        "message": message,
        "warnings": report.warnings,
    });
    add_queue_continuation_fields(
        structured
            .as_object_mut()
            .expect("session-check result is an object"),
        if ok {
            QueueContinuationProjection::from_tool(continuation.as_ref())
        } else {
            QueueContinuationProjection::Unsettled("closeout_unsettled")
        },
    );
    add_reported_closeout_fields(
        structured
            .as_object_mut()
            .expect("session-check result is an object"),
        continuation.as_ref(),
    )?;
    Ok(tool_success_result(
        serde_json::to_string_pretty(&structured)?,
        structured,
    ))
}

fn tool_steering(args: &Map<String, Value>) -> Result<Value> {
    ensure_mcp_binary_fresh_for_mutation()?;
    let file = required_path_arg(args, "file")?;
    let token = required_string_arg(args, "token")?;
    let payload =
        agent_doc_session_check_io::midturn_steering::take_steering_surrogate(&file, &token)?;
    let structured = json!({
        "ok": true,
        "file": file.display().to_string(),
        "steering": payload,
    });
    Ok(tool_success_result(payload, structured))
}

/// Attach `recap` when the response has no non-blank `patch:recap` yet.
///
/// The field is the body, not a second copy of a block the response already
/// carries. A blank field leaves the response unchanged so the closeout gate
/// can refuse it.
fn finalize_response_with_recap(response: String, recap: Option<&str>) -> String {
    if response_has_nonblank_recap(&response) {
        return response;
    }
    let Some(recap) = recap.map(str::trim).filter(|body| !body.is_empty()) else {
        return response;
    };
    let mut out = response;
    if !out.ends_with('\n') {
        out.push('\n');
    }
    if recap.contains("<!-- patch:recap") {
        out.push_str(recap);
        out.push('\n');
    } else {
        out.push_str("<!-- patch:recap -->\n");
        out.push_str(recap);
        out.push_str("\n<!-- /patch:recap -->\n");
    }
    out
}

fn response_has_nonblank_recap(response: &str) -> bool {
    agent_doc_template::parse_patches(response)
        .ok()
        .and_then(|(patches, _)| agent_doc_template::recap_patch_body(&patches).map(|_| ()))
        .is_some()
}

fn tool_finalize(args: &Map<String, Value>) -> Result<Value> {
    ensure_mcp_binary_fresh_for_mutation()?;
    let file = required_path_arg(args, "file")?;
    let response = finalize_response_with_recap(
        required_string_arg(args, "response")?,
        optional_string_arg(args, "recap")?.as_deref(),
    );
    let origin = optional_string_arg(args, "origin")?.unwrap_or_else(|| "mcp".to_string());
    let mut pending_add = string_vec_arg(args, "backlog_add")?;
    pending_add.extend(string_vec_arg(args, "pending_add")?);
    let mut pending_add_to = string_vec_arg(args, "backlog_add_to")?;
    pending_add_to.extend(string_vec_arg(args, "pending_add_to")?);
    let mut pending_add_gated = string_vec_arg(args, "backlog_add_gated")?;
    pending_add_gated.extend(string_vec_arg(args, "pending_add_gated")?);
    let mut pending_add_after = string_vec_arg(args, "backlog_add_after")?;
    pending_add_after.extend(string_vec_arg(args, "pending_add_after")?);
    let mut pending_add_before = string_vec_arg(args, "backlog_add_before")?;
    pending_add_before.extend(string_vec_arg(args, "pending_add_before")?);
    let mut pending_add_back = string_vec_arg(args, "backlog_add_back")?;
    pending_add_back.extend(string_vec_arg(args, "pending_add_back")?);
    let mut pending_edit = string_vec_arg(args, "backlog_edit")?;
    pending_edit.extend(string_vec_arg(args, "pending_edit")?);
    let pending_clear =
        bool_arg(args, "backlog_clear", false)? || bool_arg(args, "pending_clear", false)?;
    let pending_reorder = optional_string_arg(args, "backlog_reorder")?
        .or(optional_string_arg(args, "pending_reorder")?);
    let mut pending_gate = string_vec_arg(args, "backlog_gate")?;
    pending_gate.extend(string_vec_arg(args, "pending_gate")?);
    let mut pending_ungate = string_vec_arg(args, "backlog_ungate")?;
    pending_ungate.extend(string_vec_arg(args, "pending_ungate")?);
    let mut pending_resolve_gate = string_vec_arg(args, "backlog_resolve_gate")?;
    pending_resolve_gate.extend(string_vec_arg(args, "pending_resolve_gate")?);
    let mut pending_set_gate_type = string_vec_arg(args, "backlog_set_gate_type")?;
    pending_set_gate_type.extend(string_vec_arg(args, "pending_set_gate_type")?);
    let mut pending_set_verify = string_vec_arg(args, "backlog_set_verify")?;
    pending_set_verify.extend(string_vec_arg(args, "pending_set_verify")?);
    let force_disk = bool_arg(args, "force_disk", false)?;
    if force_disk {
        let override_note =
            optional_string_arg(args, "force_disk_operator_override")?.unwrap_or_default();
        if override_note.trim().is_empty() {
            bail!(
                "force_disk_operator_override is required when force_disk=true; use force-disk only after the operator explicitly chose to bypass live-editor convergence"
            );
        }
    }
    let options = agent_doc_write_command_io::CommandOptions {
        file: file.clone(),
        is_template: bool_arg(args, "template", false)?,
        is_stream: bool_arg(args, "stream", false)?,
        is_ipc: bool_arg(args, "ipc", false)?,
        force_disk,
        origin: Some(origin),
        response_input_provenance: agent_doc_write_command_io::ResponseInputProvenance::default(),
        no_pending_capture: bool_arg(args, "no_followups", false)?
            || bool_arg(args, "no_pending_capture", false)?,
        pending_add,
        pending_add_to,
        pending_add_gated,
        pending_add_after,
        pending_add_before,
        pending_add_back,
        backlog_queue_placement: optional_string_arg(args, "backlog_queue_placement")?,
        icebox_add: string_vec_arg(args, "icebox_add")?,
        icebox_add_after: string_vec_arg(args, "icebox_add_after")?,
        icebox_add_before: string_vec_arg(args, "icebox_add_before")?,
        icebox_add_back: string_vec_arg(args, "icebox_add_back")?,
        icebox_edit: string_vec_arg(args, "icebox_edit")?,
        icebox_clear: bool_arg(args, "icebox_clear", false)?,
        icebox_reorder: optional_string_arg(args, "icebox_reorder")?,
        pending_done: string_vec_arg(args, "done")?,
        pending_edit,
        pending_clear,
        pending_reorder,
        pending_gate,
        pending_ungate,
        pending_resolve_gate,
        pending_set_gate_type,
        pending_set_verify,
        pending_upsert: string_vec_arg(args, "backlog_upsert")?,
        review_add: string_vec_arg(args, "review_add")?,
        review_edit: string_vec_arg(args, "review_edit")?,
        review_remove: string_vec_arg(args, "review_remove")?,
        review_resolve: string_vec_arg(args, "review_resolve")?,
        todo_add: string_vec_arg(args, "todo_add")?,
        todo_done: string_vec_arg(args, "todo_done")?,
        todo_edit: string_vec_arg(args, "todo_edit")?,
        todo_reopen: string_vec_arg(args, "todo_reopen")?,
        todo_remove: string_vec_arg(args, "todo_remove")?,
        queue_operator_actions: Vec::new(),
        queue_completion_ids: Vec::new(),
        allow_replace_pending: bool_arg(args, "allow_replace_pending", false)?,
        pending_only: false,
        status: optional_string_arg(args, "status")?,
        lint_override: None,
        commit_sibling: path_vec_arg(args, "commit_sibling")?,
        commit_sibling_message: string_vec_arg(args, "commit_sibling_message")?,
    };

    agent_doc_write_runtime_io::run_command_with_response(
        options,
        agent_doc_write_command_io::CommitMode::Required,
        response,
    )?;
    let report = agent_doc_session_check_io::inspect_read_only_with_warnings(
        &file,
        &agent_doc_closeout_runtime_io::session_check_effects(),
    )?;
    let (ok, status, message) = match report.status {
        agent_doc_session_check_io::SessionCheckStatus::Ok(message) => (true, "ok", message),
        // `#steerinterruptexit`: a successful closeout with operator steering
        // still to answer; `message` carries each item verbatim with its dispatch.
        agent_doc_session_check_io::SessionCheckStatus::SteeringPending(message) => {
            (true, "steering_pending", message)
        }
        agent_doc_session_check_io::SessionCheckStatus::Interrupted(message) => {
            (false, "interrupted", message)
        }
    };
    let content = ok
        .then(|| {
            agent_doc_document_realtime_io::try_resolve_current_document_content(
                &file,
                "mcp_finalize_queue_continuation",
            )
        })
        .transpose()?;
    let continuation = content
        .as_deref()
        .map(|content| tool_queue_continuation_for_content(&file, content))
        .transpose()?;
    let mut structured = json!({
        "ok": ok,
        "status": status,
        "message": message,
        "warnings": report.warnings,
    });
    add_queue_continuation_fields(
        structured
            .as_object_mut()
            .expect("finalize result is an object"),
        if ok {
            QueueContinuationProjection::from_tool(continuation.as_ref())
        } else {
            QueueContinuationProjection::Unsettled("closeout_unsettled")
        },
    );
    add_reported_closeout_fields(
        structured
            .as_object_mut()
            .expect("finalize result is an object"),
        continuation.as_ref(),
    )?;
    if let Some(content) = content.as_deref() {
        queue_actions::add_fields(&mut structured, &file, content);
    }
    Ok(tool_success_result(
        serde_json::to_string_pretty(&structured)?,
        structured,
    ))
}

/// The queue continuation an MCP closeout tool reports, plus whether the
/// in-session drain hands this boundary to the supervisor's auto-clear
/// (`#bgclearpolicy`), so MCP agents follow the same yield as `session-check`.
struct ToolQueueContinuation {
    continuation: Option<agent_doc_queue::queue_continuation::QueueContinuation>,
    auto_clear_yield: bool,
    /// `#reportedcloseoutstall`: a reported attempt whose closeout is still
    /// owed and not yet waiting on an open operator request.
    reported_closeout: Option<agent_doc_queue::reported_closeout::PendingReportedCloseout>,
}

fn resolve_tool_queue_continuation(
    file: &Path,
    resolve_reason: &str,
) -> Result<ToolQueueContinuation> {
    let content =
        agent_doc_document_realtime_io::try_resolve_current_document_content(file, resolve_reason)?;
    tool_queue_continuation_for_content(file, &content)
}

fn tool_queue_continuation_for_content(
    file: &Path,
    content: &str,
) -> Result<ToolQueueContinuation> {
    let continuation = agent_doc_queue_io::queue_continuation::detect_for_content(file, content)?;
    let auto_clear_yield = continuation.is_some()
        && agent_doc_queue_io::queue_auto_clear::in_session_auto_clear_yield(file, content, true)
            .yields;
    let reported_closeout =
        agent_doc_queue_io::queue_claim::pending_reported_closeout_for_content(file, content)?;
    Ok(ToolQueueContinuation {
        continuation,
        auto_clear_yield,
        reported_closeout,
    })
}

#[derive(Clone, Copy)]
enum QueueContinuationProjection<'a> {
    Known(Option<&'a agent_doc_queue::queue_continuation::QueueContinuation>),
    /// `#bgclearpolicy`: continuation work remains, but the supervisor clears
    /// the context and dispatches it; the agent ends its turn.
    AutoClearYield(&'a agent_doc_queue::queue_continuation::QueueContinuation),
    /// `#reportedcloseoutstall`: no queue head is next, but a reported
    /// attempt's closeout is still owed, so the turn must not end as complete.
    ReportedCloseout(&'a agent_doc_queue::reported_closeout::PendingReportedCloseout),
    Unsettled(&'static str),
}

impl<'a> QueueContinuationProjection<'a> {
    fn from_tool(resolved: Option<&'a ToolQueueContinuation>) -> Self {
        match resolved {
            Some(ToolQueueContinuation {
                continuation: Some(continuation),
                auto_clear_yield: true,
                ..
            }) => Self::AutoClearYield(continuation),
            Some(ToolQueueContinuation {
                continuation: None,
                reported_closeout: Some(pending),
                ..
            }) => Self::ReportedCloseout(pending),
            Some(resolved) => Self::Known(resolved.continuation.as_ref()),
            None => Self::Known(None),
        }
    }
}

/// The owed reported closeout, reported beside any queue continuation so a
/// next queue head never hides it (`#reportedcloseoutstall`).
fn add_reported_closeout_fields(
    result: &mut Map<String, Value>,
    resolved: Option<&ToolQueueContinuation>,
) -> Result<()> {
    let pending = resolved.and_then(|resolved| resolved.reported_closeout.as_ref());
    result.insert(
        "reported_closeout_required".to_string(),
        Value::Bool(pending.is_some()),
    );
    result.insert(
        "next_reported_closeout".to_string(),
        pending
            .map(serde_json::to_value)
            .transpose()?
            .unwrap_or(Value::Null),
    );
    Ok(())
}

fn add_queue_continuation_fields(
    result: &mut Map<String, Value>,
    projection: QueueContinuationProjection<'_>,
) {
    let (known, continuation, unsettled_reason, auto_clear_yield) = match projection {
        QueueContinuationProjection::Known(continuation) => (true, continuation, None, false),
        QueueContinuationProjection::AutoClearYield(continuation) => {
            (true, Some(continuation), None, true)
        }
        QueueContinuationProjection::ReportedCloseout(_) => (true, None, None, false),
        QueueContinuationProjection::Unsettled(reason) => (false, None, Some(reason), false),
    };
    let reported_closeout = match projection {
        QueueContinuationProjection::ReportedCloseout(pending) => Some(pending),
        _ => None,
    };
    result.insert("queue_continuation_known".to_string(), Value::Bool(known));
    result.insert(
        "queue_continuation_required".to_string(),
        if known {
            Value::Bool(
                (continuation.is_some() && !auto_clear_yield) || reported_closeout.is_some(),
            )
        } else {
            Value::Null
        },
    );
    result.insert(
        "queue_auto_clear_yield".to_string(),
        Value::Bool(auto_clear_yield),
    );
    result.insert(
        "queue_continuation_guidance".to_string(),
        if auto_clear_yield {
            Value::String(
                agent_doc_queue::queue_continuation::QUEUE_AUTO_CLEAR_YIELD_GUIDANCE.to_string(),
            )
        } else if let Some(pending) = reported_closeout {
            Value::String(pending.guidance.clone())
        } else {
            Value::Null
        },
    );
    result.insert(
        "next_queue_prompt".to_string(),
        continuation
            .map(|item| Value::String(item.head_prompt.clone()))
            .unwrap_or(Value::Null),
    );
    result.insert(
        "next_queue_head_id".to_string(),
        continuation
            .and_then(|item| item.head_id.clone())
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    result.insert(
        "queue_continuation_reason".to_string(),
        continuation
            .map(|item| Value::String(item.reason.clone()))
            .or_else(|| {
                reported_closeout.map(|pending| {
                    Value::String(format!(
                        "reported queue item {:?} ({}#{}) still owes its {} closeout",
                        pending.item,
                        pending.owner,
                        pending.generation,
                        pending.shape.as_str()
                    ))
                })
            })
            .unwrap_or(Value::Null),
    );
    result.insert(
        "queue_continuation_unsettled_reason".to_string(),
        unsettled_reason
            .map(|reason| Value::String(reason.to_string()))
            .unwrap_or(Value::Null),
    );
}

fn ensure_mcp_binary_fresh_for_mutation() -> Result<()> {
    if mcp_binary_is_stale()? {
        bail!(stale_mcp_binary_message());
    }
    Ok(())
}

fn mcp_binary_is_stale() -> Result<bool> {
    if mcp_binary_stale_for_test() {
        return Ok(true);
    }

    let current =
        std::env::current_exe().context("failed to resolve running agent-doc MCP binary")?;
    let current_launchable = std::fs::metadata(&current)
        .map(|metadata| metadata.is_file())
        .unwrap_or(false);
    if !current_launchable {
        return Ok(true);
    }

    let Ok(target_dir) = crate::lib_install::default_binary_target_dir() else {
        return Ok(false);
    };
    let installed = target_dir.join(crate::lib_install::platform_binary_name());
    let same_install_path = current == installed
        || matches!(
            (current.canonicalize(), installed.canonicalize()),
            (Ok(current), Ok(installed)) if current == installed
        );
    if !same_install_path {
        return Ok(false);
    }

    Ok(binary_identity_is_stale(
        agent_doc_fs::running_exe_inode_for_pid(std::process::id()),
        agent_doc_fs::inode_of_path(&installed),
        current_launchable,
    ))
}

fn binary_identity_is_stale(
    running_inode: Option<u64>,
    installed_inode: Option<u64>,
    current_launchable: bool,
) -> bool {
    if !current_launchable {
        return true;
    }
    matches!(
        (running_inode, installed_inode),
        (Some(running), Some(installed)) if running != installed
    )
}

fn stale_mcp_binary_message() -> &'static str {
    "stale agent-doc MCP server: the running MCP process maps an agent-doc binary \
     superseded by `make install` or `cargo install`. Automatic exec handoff could \
     not replay this request; retry it, or restart/recycle the MCP server. Refusing \
     to run stale admit/preflight/finalize/session-check/steering logic against a live document."
}

#[cfg(test)]
fn mcp_binary_stale_for_test() -> bool {
    MCP_BINARY_STALE_FOR_TEST.with(|stale| stale.get())
}

#[cfg(not(test))]
fn mcp_binary_stale_for_test() -> bool {
    false
}

#[cfg(test)]
thread_local! {
    static MCP_BINARY_STALE_FOR_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn set_mcp_binary_stale_for_test(stale: bool) {
    MCP_BINARY_STALE_FOR_TEST.with(|value| value.set(stale));
}

fn read_document(file: &Path, component: Option<&str>) -> Result<String> {
    let content = agent_doc_document_realtime_io::try_resolve_current_doc_from_file(file)?.content;
    let Some(component) = component else {
        return Ok(content);
    };
    let components = agent_doc_element::element::parse(&content)
        .with_context(|| format!("failed to parse components in {}", file.display()))?;
    let component = components
        .iter()
        .find(|item| item.name == component)
        .with_context(|| format!("component '{}' not found in {}", component, file.display()))?;
    Ok(component.content(&content).to_string())
}

fn tool_success_result(text: String, structured: Value) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": structured,
        "isError": false
    })
}

fn tool_error_result(message: String) -> Value {
    json!({
        "content": [{ "type": "text", "text": message }],
        "structuredContent": {
            "ok": false,
            "error": message
        },
        "isError": true
    })
}

fn required_path_arg(args: &Map<String, Value>, key: &str) -> Result<PathBuf> {
    Ok(PathBuf::from(required_string_arg(args, key)?))
}

fn required_string_arg(args: &Map<String, Value>, key: &str) -> Result<String> {
    optional_string_arg(args, key)?.with_context(|| format!("missing required argument `{key}`"))
}

fn optional_string_arg(args: &Map<String, Value>, key: &str) -> Result<Option<String>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => bail!("argument `{key}` must be a string"),
    }
}

fn bool_arg(args: &Map<String, Value>, key: &str, default: bool) -> Result<bool> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => bail!("argument `{key}` must be a boolean"),
    }
}

fn string_vec_arg(args: &Map<String, Value>, key: &str) -> Result<Vec<String>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(value)) => Ok(vec![value.clone()]),
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_string)
                    .with_context(|| format!("argument `{key}` entries must be strings"))
            })
            .collect(),
        Some(_) => bail!("argument `{key}` must be a string or array of strings"),
    }
}

fn path_vec_arg(args: &Map<String, Value>, key: &str) -> Result<Vec<PathBuf>> {
    Ok(string_vec_arg(args, key)?
        .into_iter()
        .map(PathBuf::from)
        .collect())
}

fn success_response(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn error_response(id: Value, code: i64, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

#[derive(Debug)]
struct McpProtocolError {
    code: i64,
    message: String,
}

impl McpProtocolError {
    fn new(code: i64, message: String) -> Self {
        Self { code, message }
    }

    fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(-32602, message.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct LiveEditorFixture {
        file: PathBuf,
        identity: String,
        replica: agent_doc_merge::crdt_sync::ReplicaState,
    }

    impl LiveEditorFixture {
        fn new(file: &Path, editor_id: &str, content: &str) -> Self {
            let file = file.canonicalize().unwrap_or_else(|_| file.to_path_buf());
            agent_doc_test_support::seed_reliable_sync_editor_registration(
                &file,
                editor_id,
                &["operator_text_authority_v1", "lazily_transport_receipts_v1"],
            );
            let identity = format!("{editor_id}:{}", file.display());
            let (client_id, bootstrap) =
                agent_doc_crdt_relay_io::register_replica_for_file(&file, &identity)
                    .expect("test editor should register through the CRDT relay")
                    .expect("test editor should remain attached");
            let replica =
                agent_doc_merge::crdt_sync::ReplicaState::from_encoded(client_id, &bootstrap)
                    .expect("test editor should decode the relay bootstrap");
            let fixture = Self {
                file,
                identity,
                replica,
            };
            fixture.publish(content);
            fixture
        }

        fn publish(&self, content: &str) {
            let current = self.replica.text();
            self.replica
                .apply_local_edit(0, current.len() as u32, content);
            agent_doc_crdt_relay_io::relay_replica_update_for_file(
                &self.file,
                &self.identity,
                &self.replica.encode_state(),
            )
            .expect("test editor should publish through the CRDT relay")
            .expect("test editor update should be accepted");
        }
    }

    impl Drop for LiveEditorFixture {
        fn drop(&mut self) {
            agent_doc_crdt_relay_io::deregister_editor_replica_for_file(
                &self.file,
                &self.identity,
                std::process::id(),
            )
            .expect("test editor should deregister from the CRDT relay");
        }
    }

    fn response_for(request: Value) -> Value {
        handle_message(&request.to_string()).expect("request should produce response")
    }

    #[test]
    fn initialize_advertises_tools() {
        let response = response_for(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "1" }
            }
        }));
        assert_eq!(response["result"]["protocolVersion"], "2025-06-18");
        assert!(response["result"]["capabilities"]["tools"].is_object());
        let instructions = response["result"]["instructions"].as_str().unwrap();
        assert!(
            instructions
                .contains("Never emit a terminal final answer before agent_doc_finalize succeeds")
        );
        assert!(instructions.contains("Codex Stop must otherwise continue the same turn"));
        assert!(instructions.contains("do not follow it with agent_doc_session_check"));
        assert!(instructions.contains("available for explicit diagnostics"));
    }

    #[test]
    fn tools_list_includes_agent_doc_finalize() {
        let response = response_for(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list"
        }));
        let names: Vec<&str> = response["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert!(names.contains(&"agent_doc_read"));
        assert!(names.contains(&"agent_doc_admit"));
        assert!(names.contains(&"agent_doc_preflight"));
        assert!(names.contains(&"agent_doc_plan"));
        assert!(names.contains(&"agent_doc_inline_effect"));
        assert!(names.contains(&"agent_doc_session_check"));
        assert!(names.contains(&"agent_doc_steering"));
        assert!(names.contains(&"agent_doc_finalize"));

        let tools = response["result"]["tools"].as_array().unwrap();
        let finalize = tools
            .iter()
            .find(|tool| tool["name"].as_str() == Some("agent_doc_finalize"))
            .unwrap();
        assert!(
            finalize["description"]
                .as_str()
                .unwrap()
                .contains("without a follow-up session-check")
        );
        let session_check = tools
            .iter()
            .find(|tool| tool["name"].as_str() == Some("agent_doc_session_check"))
            .unwrap();
        assert!(
            session_check["description"]
                .as_str()
                .unwrap()
                .contains("Do not call this after a successful agent_doc_finalize")
        );
    }

    #[test]
    fn inline_effect_tool_reserves_and_settles_the_exact_operation() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("session.md");
        std::fs::write(&file, "# Session\n").unwrap();
        agent_doc_cycle_state_io::start_preflight(&file, Some("# Session\n"), Some("# Session\n"))
            .unwrap();
        agent_doc_cycle_state_io::record_turn_checkpoint(
            &file,
            &["publish the release".to_string()],
            None,
            None,
        )
        .unwrap();

        let reserved = response_for(json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "tools/call",
            "params": {
                "name": "agent_doc_inline_effect",
                "arguments": {
                    "file": file.display().to_string(),
                    "operation_id": "publish-main",
                    "adapter": "git-ref",
                    "contract": { "ref": "refs/heads/main", "before": "abc" }
                }
            }
        }));
        assert_eq!(reserved["result"]["isError"], false, "{reserved:#}");
        let receipt_id =
            reserved["result"]["structuredContent"]["inline_effect_receipts"][0]["receipt_id"]
                .as_str()
                .unwrap();
        assert!(
            agent_doc_cycle_state_io::inline_effect::ensure_open_cycle_terminal(&file).is_err()
        );

        let settled = response_for(json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "tools/call",
            "params": {
                "name": "agent_doc_inline_effect",
                "arguments": {
                    "file": file.display().to_string(),
                    "receipt_id": receipt_id,
                    "outcome": "applied",
                    "observation": { "ref": "refs/heads/main", "after": "def" }
                }
            }
        }));
        assert_eq!(settled["result"]["isError"], false, "{settled:#}");
        agent_doc_cycle_state_io::inline_effect::ensure_open_cycle_terminal(&file).unwrap();

        let conflicting = response_for(json!({
            "jsonrpc": "2.0",
            "id": 23,
            "method": "tools/call",
            "params": {
                "name": "agent_doc_inline_effect",
                "arguments": {
                    "file": file.display().to_string(),
                    "receipt_id": receipt_id,
                    "outcome": "failed",
                    "reason": "late contradictory result"
                }
            }
        }));
        assert_eq!(conflicting["result"]["isError"], true);
        assert!(
            conflicting["result"]["structuredContent"]["error"]
                .as_str()
                .unwrap()
                .contains("different result")
        );
    }

    #[test]
    fn finalize_queue_continuation_fields_are_self_contained() {
        let continuation = agent_doc_queue::queue_continuation::QueueContinuation {
            head_prompt: "do [#next]".to_string(),
            head_id: Some("next".to_string()),
            reason: "queue_auto_continuation".to_string(),
        };
        let mut result = Map::new();
        add_queue_continuation_fields(
            &mut result,
            QueueContinuationProjection::Known(Some(&continuation)),
        );

        assert_eq!(result["queue_continuation_known"], true);
        assert_eq!(result["queue_continuation_required"], true);
        assert_eq!(result["next_queue_prompt"], "do [#next]");
        assert_eq!(result["next_queue_head_id"], "next");
        assert_eq!(
            result["queue_continuation_reason"],
            "queue_auto_continuation"
        );

        add_queue_continuation_fields(&mut result, QueueContinuationProjection::Known(None));
        assert_eq!(result["queue_continuation_known"], true);
        assert_eq!(result["queue_continuation_required"], false);
        assert!(result["next_queue_prompt"].is_null());
        assert!(result["next_queue_head_id"].is_null());
        assert!(result["queue_continuation_reason"].is_null());
        assert!(result["queue_continuation_unsettled_reason"].is_null());
    }

    #[test]
    fn auto_clear_yield_reports_the_next_head_without_requiring_continuation() {
        let continuation = agent_doc_queue::queue_continuation::QueueContinuation {
            head_prompt: "do [#next]".to_string(),
            head_id: Some("next".to_string()),
            reason: "queue_auto_continuation".to_string(),
        };
        let mut result = Map::new();
        add_queue_continuation_fields(
            &mut result,
            QueueContinuationProjection::AutoClearYield(&continuation),
        );
        assert_eq!(result["queue_continuation_known"], true);
        assert_eq!(result["queue_continuation_required"], false);
        assert_eq!(result["queue_auto_clear_yield"], true);
        assert_eq!(result["next_queue_prompt"], "do [#next]");
        assert!(
            result["queue_continuation_guidance"]
                .as_str()
                .is_some_and(|guidance| guidance.contains("END THIS TURN"))
        );
        assert!(
            result["queue_continuation_guidance"]
                .as_str()
                .is_some_and(|guidance| guidance.contains("#effectbeforecloseout")
                    && guidance.contains("never preempts, defers, or cancels"))
        );
    }

    /// `#reportedcloseoutstall` (sdk-dev 2026-11-04): every queue head was
    /// claimed or reported, so finalize answered `queue_continuation_required:
    /// false` with no next prompt and the coordinator ended its turn while
    /// three reported closeouts were blocked. An owed closeout now keeps
    /// continuation required and names its next move.
    #[test]
    fn owed_reported_closeout_keeps_finalize_continuation_required() {
        use agent_doc_queue::queue_claim::{QueueClaim, QueueClaimState, claim_identity};
        use agent_doc_queue::reported_closeout::{
            ReportedCloseoutObligation, ReportedRepoEvidence, pending_reported_closeout,
            reported_claim_closeout,
        };
        let item = "Convert *.ts files to *.js + *.d.ts [#q-0d0f4fa99c3f]";
        let claim = QueueClaim {
            identity: claim_identity(item),
            item_text: item.to_string(),
            owner: "subagent:c631tsjs".to_string(),
            generation: 1,
            state: QueueClaimState::Reported,
            lost_from: None,
            completion_recovered_after_loss: false,
            publication_state: None,
            native_spawn_pending: Some(false),
            worker: None,
            dispatch_policy: None,
            tracked_item_aliases: Vec::new(),
            claimed_at_secs: 1,
            expires_at_secs: 2,
            owner_session: None,
            anchor: None,
            followed_from: Vec::new(),
            followed_generation: 0,
            claim_time_row: None,
            stage: None,
            reported_at_secs: None,
            heartbeat_at_secs: None,
            frozen: None,
            parked: None,
            quota_block: None,
            lost_continue: None,
        };
        let closeout =
            reported_claim_closeout("doc.md", &claim, &ReportedRepoEvidence::Undeclared).unwrap();
        let request_id = closeout.operator_request_id.clone();
        let obligations = [ReportedCloseoutObligation::new(
            &claim,
            closeout,
            &Default::default(),
        )];
        let resolved = ToolQueueContinuation {
            continuation: None,
            auto_clear_yield: false,
            reported_closeout: pending_reported_closeout(&obligations, &Default::default()),
        };
        let mut result = Map::new();
        add_queue_continuation_fields(
            &mut result,
            QueueContinuationProjection::from_tool(Some(&resolved)),
        );
        add_reported_closeout_fields(&mut result, Some(&resolved)).unwrap();
        assert_eq!(result["queue_continuation_known"], true);
        assert_eq!(result["queue_continuation_required"], true, "{result:#?}");
        assert!(result["next_queue_prompt"].is_null());
        assert!(
            result["queue_continuation_reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("missing_facts closeout")),
            "{result:#?}"
        );
        assert!(
            result["queue_continuation_guidance"]
                .as_str()
                .is_some_and(|guidance| guidance.starts_with("Continuation is required")
                    && guidance.contains(&request_id)),
            "{result:#?}"
        );
        assert_eq!(result["reported_closeout_required"], true);
        assert_eq!(
            result["next_reported_closeout"]["operator_request_id"],
            request_id.as_str()
        );
        assert!(
            result["next_reported_closeout"]["operator_request_packet"]
                .as_str()
                .is_some_and(|packet| packet.contains("subagent operator request"))
        );

        // Once the operator request is open in agent:todo, the wait is the
        // explicit operator item and the turn may end.
        let waiting = ToolQueueContinuation {
            continuation: None,
            auto_clear_yield: false,
            reported_closeout: pending_reported_closeout(
                &obligations,
                &std::collections::HashSet::from([request_id]),
            ),
        };
        let mut result = Map::new();
        add_queue_continuation_fields(
            &mut result,
            QueueContinuationProjection::from_tool(Some(&waiting)),
        );
        add_reported_closeout_fields(&mut result, Some(&waiting)).unwrap();
        assert_eq!(result["queue_continuation_required"], false);
        assert_eq!(result["reported_closeout_required"], false);
    }

    #[test]
    fn interrupted_closeout_keeps_queue_projection_unknown() {
        let mut result = Map::new();
        add_queue_continuation_fields(
            &mut result,
            QueueContinuationProjection::Unsettled("closeout_unsettled"),
        );

        assert_eq!(result["queue_continuation_known"], false);
        assert!(result["queue_continuation_required"].is_null());
        assert!(result["next_queue_prompt"].is_null());
        assert!(result["next_queue_head_id"].is_null());
        assert_eq!(
            result["queue_continuation_unsettled_reason"],
            "closeout_unsettled"
        );
    }

    #[test]
    fn finalize_schema_advertises_supported_closeout_options() {
        let response = response_for(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list"
        }));
        let tools = response["result"]["tools"].as_array().unwrap();
        let finalize = tools
            .iter()
            .find(|tool| tool["name"].as_str() == Some("agent_doc_finalize"))
            .unwrap();
        let props = finalize["inputSchema"]["properties"].as_object().unwrap();
        for key in [
            "done",
            "backlog_add",
            "backlog_add_to",
            "backlog_add_gated",
            "backlog_add_after",
            "backlog_add_before",
            "backlog_add_back",
            "pending_add",
            "pending_add_to",
            "pending_add_gated",
            "pending_add_after",
            "pending_add_before",
            "pending_add_back",
            "icebox_add",
            "icebox_add_after",
            "icebox_add_before",
            "icebox_add_back",
            "icebox_edit",
            "icebox_clear",
            "icebox_reorder",
            "backlog_edit",
            "backlog_clear",
            "backlog_reorder",
            "backlog_gate",
            "backlog_ungate",
            "backlog_resolve_gate",
            "backlog_set_gate_type",
            "backlog_set_verify",
            "backlog_upsert",
            "pending_edit",
            "pending_clear",
            "pending_reorder",
            "pending_gate",
            "pending_ungate",
            "pending_resolve_gate",
            "pending_set_gate_type",
            "pending_set_verify",
            "review_add",
            "review_edit",
            "review_remove",
            "review_resolve",
            "todo_add",
            "todo_done",
            "todo_edit",
            "todo_reopen",
            "todo_remove",
            "commit_sibling",
            "commit_sibling_message",
            "force_disk_operator_override",
            "no_followups",
            "no_pending_capture",
            "recap",
        ] {
            assert!(props.contains_key(key), "missing finalize schema key {key}");
        }
        assert!(
            props["force_disk_operator_override"]["description"]
                .as_str()
                .unwrap()
                .contains("operator's explicit decision"),
            "force-disk override schema must describe the operator authority boundary"
        );
        let recap_description = props["recap"]["description"].as_str().unwrap();
        assert!(
            recap_description.contains("refused before capture")
                && recap_description.contains("both `response` and this field"),
            "{recap_description}"
        );
        assert!(
            !finalize["inputSchema"]["required"]
                .as_array()
                .unwrap()
                .iter()
                .any(|key| key.as_str() == Some("recap")),
            "recap stays optional in the JSON schema"
        );
    }

    #[test]
    fn finalize_recap_argument_fills_a_missing_patch_and_does_not_duplicate() {
        let exchange = "<!-- patch:exchange -->\n### Re: x — gpt-5\nok\n<!-- /patch:exchange -->";
        let filled = finalize_response_with_recap(exchange.to_string(), Some("Committed.\n"));
        assert!(filled.contains("<!-- patch:recap -->\nCommitted.\n<!-- /patch:recap -->"));
        let again = finalize_response_with_recap(filled.clone(), Some("Second."));
        assert_eq!(again, filled);
        assert_eq!(
            finalize_response_with_recap(exchange.to_string(), Some("  \n")),
            exchange
        );
    }

    #[test]
    fn finalize_rejects_force_disk_without_operator_override() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let response = response_for(json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "agent_doc_finalize",
                "arguments": {
                    "file": file.path(),
                    "response": "<!-- patch:exchange -->\n### Re: blocked — gpt-5\nbody\n<!-- /patch:exchange -->\n",
                    "force_disk": true
                }
            }
        }));
        assert_eq!(response["result"]["isError"], true);
        let text = response["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("force_disk_operator_override")
                && text.contains("operator explicitly chose"),
            "MCP force-disk must require an explicit operator override note, got: {text}"
        );
    }

    #[test]
    fn read_tool_returns_named_component() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            file.path(),
            "<!-- agent:exchange -->\nbody text\n<!-- /agent:exchange -->\n",
        )
        .unwrap();
        let response = response_for(json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "agent_doc_read",
                "arguments": {
                    "file": file.path(),
                    "component": "exchange"
                }
            }
        }));
        assert_eq!(response["result"]["isError"], false);
        assert_eq!(
            response["result"]["structuredContent"]["content"],
            "body text\n"
        );
    }

    #[test]
    fn steering_tool_resolves_the_same_one_shot_reference_as_the_cli() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        let file = root.join("session.md");
        let baseline = "# Session\n\n<!-- agent:queue -->\n- current task\n<!-- /agent:queue -->\n";
        std::fs::write(&file, baseline).unwrap();
        agent_doc_session_check_io::midturn_steering::seed_for_cycle(
            &file,
            "mcp-cycle",
            baseline,
            Some("current task"),
            Vec::new(),
        )
        .unwrap();
        agent_doc_session_check_io::midturn_steering::record_explicit_send(&file).unwrap();
        std::fs::write(
            &file,
            baseline.replace("- current task\n", "- current task\n- retrieve over mcp\n"),
        )
        .unwrap();
        let reference =
            agent_doc_session_check_io::midturn_steering::prepare_route_sync_steering(&file)
                .unwrap()
                .expect("edited document produces compact steering")
                .instructions;
        let token = reference
            .split("--token '")
            .nth(1)
            .and_then(|tail| tail.split('\'').next())
            .expect("reference carries token");

        let call = || {
            response_for(json!({
                "jsonrpc": "2.0",
                "id": 31,
                "method": "tools/call",
                "params": {
                    "name": "agent_doc_steering",
                    "arguments": {
                        "file": file.display().to_string(),
                        "token": token,
                    }
                }
            }))
        };
        let response = call();
        assert_eq!(response["result"]["isError"], false, "{response}");
        assert!(
            response["result"]["structuredContent"]["steering"]
                .as_str()
                .unwrap()
                .contains("retrieve over mcp")
        );
        let replay = call();
        assert_eq!(replay["result"]["isError"], true, "{replay}");
        assert!(
            replay["result"]["structuredContent"]["error"]
                .as_str()
                .unwrap()
                .contains("already consumed")
        );
    }

    #[test]
    fn admit_tool_opens_lightweight_cycle() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        let file = root.join("session.md");
        let content = "---\nagent_doc_session: sid-1\n---\n\n# Session\n\n❯ Please inspect\n";
        std::fs::write(&file, content).unwrap();

        let response = response_for(json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "agent_doc_admit",
                "arguments": { "file": file.display().to_string() }
            }
        }));

        assert_eq!(response["result"]["isError"], false);
        let admission = &response["result"]["structuredContent"]["admission"];
        assert_eq!(admission["admitted"], true);
        assert_eq!(admission["source"], "admit");
        assert_eq!(admission["maintenance_required"], false);
        assert_eq!(admission["preflight_required"], false);
        assert_eq!(admission["cycle_phase"], "preflight_started");

        let state = agent_doc_cycle_state_io::load(&file).unwrap().unwrap();
        assert_eq!(state.phase, agent_doc_turn::CyclePhase::PreflightStarted);
    }

    /// `#subagentworkpool` on the Grok connected path: `agent_doc_plan`
    /// hands out every free pool slot at once (never one head per turn), lists
    /// the claimed-without-worker head's spawn + start first, reports the pool,
    /// and a worker report frees a slot that the next plan refills.
    #[test]
    fn connected_plan_dispatches_every_free_pool_slot_and_refills_after_a_report() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".agent-doc/snapshots")).unwrap();
        let file = root.join("session.md");
        let rows = (1..=7)
            .map(|n| format!("- Grok task {n}.\n"))
            .collect::<String>();
        let content = format!(
            "---\nagent_doc_session: sid-1\nagent_doc_format: template\nagent_doc_write: crdt\n---\n\n## Exchange\n\n<!-- agent:exchange patch=append -->\n### Re: prior\n\nDone.\n<!-- /agent:exchange -->\n\n## Queue\n\n<!-- agent:queue subagents=4 go -->\n{rows}<!-- /agent:queue -->\n"
        );
        std::fs::write(&file, &content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &file,
            &content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let clock = agent_doc_queue_io::queue_claim::claim_clock_now_secs();
        let _pin = agent_doc_queue_io::queue_claim::pin_claim_clock_for_current_thread(clock);
        // The Grok miss: a head claimed, never spawned.
        agent_doc_queue_io::queue_claim::claim(&file, "Grok task 1.", "subagent:g1", 7200).unwrap();
        let admit = response_for(json!({
            "jsonrpc": "2.0",
            "id": 50,
            "method": "tools/call",
            "params": {
                "name": "agent_doc_admit",
                "arguments": { "file": file.display().to_string() }
            }
        }));
        assert_eq!(admit["result"]["isError"], false);
        let _later =
            agent_doc_queue_io::queue_claim::pin_claim_clock_for_current_thread(clock + 60);
        let plan_call = |id: u64| {
            let plan = response_for(json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {
                    "name": "agent_doc_plan",
                    "arguments": { "file": file.display().to_string() }
                }
            }));
            assert_eq!(plan["result"]["isError"], false, "{plan}");
            plan["result"]["structuredContent"]["plan"].clone()
        };
        let items = |contract: &serde_json::Value| {
            // An empty list is omitted from the serialized plan.
            contract["queue_subagent_dispatch"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .map(|entry| entry["item"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };

        let contract = plan_call(51);
        assert_eq!(
            items(&contract),
            ["Grok task 2.", "Grok task 3.", "Grok task 4."],
            "every free slot (4 - 1 dispatching) is handed out at once"
        );
        assert_eq!(contract["queue_subagent_pool"][0]["occupancy"]["free"], 3);
        assert_eq!(
            contract["queue_subagent_pool"][0]["occupancy"]["dispatching"],
            1
        );
        let first = contract["required_commands"][0].as_str().unwrap();
        assert!(first.starts_with("URGENT"), "{first}");
        assert!(first.contains("Grok task 1."), "{first}");

        // Spawn + start the unstarted claim and the three new heads, then
        // one worker reports: its slot refills with the next head.
        for (n, item) in [
            "Grok task 1.",
            "Grok task 2.",
            "Grok task 3.",
            "Grok task 4.",
        ]
        .iter()
        .enumerate()
        {
            let owner = format!("subagent:g{}", n + 1);
            let generation = if n == 0 {
                1
            } else {
                agent_doc_queue_io::queue_claim::claim(&file, item, &owner, 7200)
                    .unwrap()
                    .1
                    .generation
            };
            agent_doc_queue_io::queue_claim::start_attempt(
                &file,
                item,
                &owner,
                &format!("grok-subagent-{}", n + 1),
                7200,
                generation,
            )
            .unwrap();
        }
        assert!(items(&plan_call(52)).is_empty(), "the pool is full");
        agent_doc_queue_io::queue_claim::report_attempt(&file, "Grok task 2.", Some(1)).unwrap();
        let refill = plan_call(53);
        assert_eq!(
            items(&refill),
            ["Grok task 5."],
            "the report freed one slot"
        );
        assert_eq!(refill["queue_subagent_pool"][0]["occupancy"]["running"], 3);
    }

    #[test]
    fn connected_plan_includes_live_editor_queue_rows_while_disk_is_stale() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".agent-doc/snapshots")).unwrap();
        let file = root.join("session.md");
        let content = r#"---
agent_doc_session: sid-1
agent_doc_format: template
agent_doc_write: crdt
---

## Exchange

<!-- agent:exchange patch=append -->
### Re: prior — gpt-5

Done.
<!-- /agent:exchange -->

## Queue

<!-- agent:queue priority subagents go -->
- Fix the claim button.
- Align the Close button.
<!-- /agent:queue -->
"#;
        std::fs::write(&file, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &file,
            content,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();

        let admit = response_for(json!({
            "jsonrpc": "2.0",
            "id": 40,
            "method": "tools/call",
            "params": {
                "name": "agent_doc_admit",
                "arguments": { "file": file.display().to_string() }
            }
        }));
        assert_eq!(admit["result"]["isError"], false);

        let live_content = content.replace(
            "- Align the Close button.\n",
            "- Align the Close button.\n- Wire the live refresh.\n",
        );
        let _editor = LiveEditorFixture::new(&file, "grok-live-plan", &live_content);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            content,
            "the regression requires the disk copy to remain stale"
        );

        let plan = response_for(json!({
            "jsonrpc": "2.0",
            "id": 41,
            "method": "tools/call",
            "params": {
                "name": "agent_doc_plan",
                "arguments": { "file": file.display().to_string() }
            }
        }));

        assert_eq!(plan["result"]["isError"], false);
        let contract = &plan["result"]["structuredContent"]["plan"];
        assert_eq!(contract["task_class"], "queue_subagent_dispatch");
        assert_eq!(
            contract["queue_subagent_dispatch"]
                .as_array()
                .expect("dispatch list")
                .len(),
            3
        );
        assert_eq!(
            contract["queue_subagent_dispatch"][0]["item"],
            "Fix the claim button."
        );
        assert!(
            contract["queue_subagent_dispatch"][0]["claim_command"]
                .as_str()
                .unwrap()
                .contains("queue claim")
        );
        assert!(
            contract["queue_subagent_dispatch"][0]["start_command"]
                .as_str()
                .unwrap()
                .contains("queue start")
        );
        assert_eq!(
            contract["queue_subagent_dispatch"][2]["item"], "Wire the live refresh.",
            "the next plan must project the newly runnable live-editor row"
        );
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            content,
            "planning must not require the editor replica to save to disk"
        );
    }

    #[test]
    fn stale_mcp_binary_blocks_mutating_tools_before_cycle_start() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".agent-doc/logs")).unwrap();
        let file = root.join("session.md");
        std::fs::write(
            &file,
            "---\nagent_doc_session: sid-1\n---\n\n# Session\n\n❯ Please inspect\n",
        )
        .unwrap();

        set_mcp_binary_stale_for_test(true);
        let response = response_for(json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "agent_doc_admit",
                "arguments": { "file": file.display().to_string() }
            }
        }));
        set_mcp_binary_stale_for_test(false);

        assert_eq!(response["result"]["isError"], true);
        let error = response["result"]["structuredContent"]["error"]
            .as_str()
            .unwrap();
        assert!(error.contains("stale agent-doc MCP server"));
        assert!(error.to_ascii_lowercase().contains("restart"));
        assert!(
            agent_doc_cycle_state_io::load(&file).unwrap().is_none(),
            "stale MCP mutation guard must fire before opening a response cycle"
        );
    }

    #[test]
    fn stale_handoff_classifies_every_stateful_session_tool() {
        for name in [
            "agent_doc_admit",
            "agent_doc_preflight",
            "agent_doc_finalize",
            "agent_doc_inline_effect",
            "agent_doc_queue_action",
            "agent_doc_session_check",
            "agent_doc_steering",
        ] {
            let line = json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": { "name": name, "arguments": {} }
            })
            .to_string();
            assert!(message_calls_mutating_tool(&line), "{name}");
        }
        for name in ["agent_doc_read", "agent_doc_plan"] {
            let line = json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "tools/call",
                "params": { "name": name, "arguments": {} }
            })
            .to_string();
            assert!(!message_calls_mutating_tool(&line), "{name}");
        }
        assert!(!message_calls_mutating_tool("not json"));
    }

    #[test]
    fn inode_identity_detects_replaced_running_binary() {
        assert!(binary_identity_is_stale(Some(10), Some(11), true));
        assert!(!binary_identity_is_stale(Some(10), Some(10), true));
        assert!(
            !binary_identity_is_stale(None, Some(11), true),
            "platforms without a running-inode probe stay fail-open"
        );
        assert!(binary_identity_is_stale(Some(10), Some(10), false));
    }

    #[test]
    fn tool_errors_are_tool_results() {
        let response = response_for(json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "agent_doc_read",
                "arguments": { "file": "/tmp/agent-doc-missing-mcp-test.md" }
            }
        }));
        assert_eq!(response["result"]["isError"], true);
        assert!(
            response["result"]["structuredContent"]["error"]
                .as_str()
                .unwrap()
                .contains("failed to read")
        );
    }

    #[test]
    fn tool_errors_preserve_the_complete_anyhow_chain() {
        let error = anyhow::anyhow!("duplicate tracked-work id")
            .context("failed to apply tracked-work mutations");
        let message = format_tool_error(&error);
        assert!(message.contains("failed to apply tracked-work mutations"));
        assert!(message.contains("duplicate tracked-work id"));
    }

    /// A project whose pane `%7` claims `tasks/plan.md`.
    fn pane_claim_project() -> tempfile::TempDir {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".agent-doc")).unwrap();
        std::fs::create_dir_all(root.join("tasks")).unwrap();
        std::fs::write(root.join("tasks/plan.md"), "# Session\n").unwrap();
        let mut registry = tmux_router::Registry::new();
        agent_doc_session_registry::insert_registry_entry(
            root,
            &mut registry,
            agent_doc_session_registry::RegistryEntryFields {
                session_id: "session-0",
                pane_id: "%7",
                file: "tasks/plan.md",
                pid: 1,
                cwd: &root.display().to_string(),
                started: "2026-10-26T00:00:00Z",
                window: "@1",
                supervisor_instance_id: "",
            },
        );
        agent_doc_session_registry_io::save_in(root, &registry).unwrap();
        dir
    }

    #[test]
    fn admit_without_a_file_admits_the_pane_claim_and_an_explicit_file_wins() {
        let dir = pane_claim_project();
        let claimed = dir.path().join("tasks/plan.md");
        for args in [json!({}), json!({ "file": null }), json!({ "file": "  " })] {
            let args = args.as_object().unwrap().clone();
            let (file, pane) = admit_target(&args, dir.path(), Some("%7")).unwrap();
            assert_eq!(
                std::fs::canonicalize(&file).unwrap(),
                std::fs::canonicalize(&claimed).unwrap(),
                "{args:?}"
            );
            assert_eq!(pane.as_deref(), Some("%7"));
        }

        let args = json!({ "file": "other.md" }).as_object().unwrap().clone();
        let (file, pane) = admit_target(&args, dir.path(), Some("%7")).unwrap();
        assert_eq!(
            file,
            PathBuf::from("other.md"),
            "an explicit FILE is never replaced"
        );
        assert_eq!(pane, None);
    }

    #[test]
    fn admit_without_a_file_refuses_by_name_when_the_pane_does_not_resolve() {
        let dir = pane_claim_project();
        let args = Map::new();
        for (pane, kind) in [(None, "not_in_tmux"), (Some("%3"), "unclaimed")] {
            let message = format_tool_error(&admit_target(&args, dir.path(), pane).unwrap_err());
            assert!(message.contains("no FILE argument"), "{message}");
            assert!(message.contains(kind), "{pane:?}: {message}");
            assert!(message.contains("Do not guess a document"), "{message}");
        }
    }

    #[test]
    fn admit_schema_does_not_require_a_file() {
        let tools = tools_list_result();
        let admit = tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "agent_doc_admit")
            .unwrap();
        assert_eq!(admit["inputSchema"]["required"], json!([]));
        assert!(
            admit["description"]
                .as_str()
                .unwrap()
                .contains("this tmux pane claims")
        );
    }
}
