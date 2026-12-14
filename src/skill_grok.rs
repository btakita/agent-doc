//! Grok's adapter uses the shared template. agent-kit has no Grok Environment
//! yet, so this additional target remains in the existing product installer.
use super::*;

const REL_PATH: &str = ".grok/skills/agent-doc";

fn content() -> String {
    let rendered = render_skill(
        agent_kit::detect::Environment::Generic,
        "Interactive markdown session. TRIGGER: agent-doc <file>, or a bare `/agent-doc` / `agent-doc` (the file this tmux pane claims). Requires binary admission and committed closeout.",
        "## Invocation\n\nSubmit `agent-doc <FILE>` in Grok Build. With no FILE (`/agent-doc` or `agent-doc` alone), call connected `agent_doc_admit` without `file`: the binary admits the document this tmux pane claims and returns it as `file`; use that path as FILE for the whole cycle. If it refuses (not in tmux, no claim, several claims), report its reason and stop; never guess a document. Read this skill, call connected `agent_doc_admit` for FILE, then read the document and run `agent-doc plan <FILE>`. Never recursively launch `agent-doc <FILE>` from a shell.\n\nGrok lifecycle hooks are notifications: stdout cannot inject admission context or continue the turn. Successful MCP admission is the required checkpoint. Use connected `agent_doc_finalize` for closeout. Pass `recap`, or a non-blank `<!-- patch:recap -->` block inside `response`; a template closeout with neither is refused before capture. Format nits stay advisory. See runbooks/recap.md. If MCP tools are absent, install with `agent-doc skill install --harness grok`, then enable/trust the project MCP server in Grok. Never bypass refused admission. Never type `/clear` or `/new` into a live Grok agent-doc pane: `/clear` aliases `/new` and starts a second session in the same process.\n\nWhen admit or finalize returns `queue_actions`, use those action IDs for claims, starts, heartbeats, and reported closeout. Call `agent_doc_queue_action` with FILE and the exact `next_action_id`. For a foreign-harness `launch` action, execute the returned `execute_argv` through the harness permission path, settle its outcome, and watch the matching `handoff.watch_argv`. The launcher owns the child binding and report. For a start, wait for its `spawn` hand-off, call `spawn_subagent` once using the returned preamble and `background=true`, then pass the native worker ID to the same action as `worker_id`. A start reservation returned without a spawn hand-off means a prior caller already reserved it. Bind the known worker ID when available. When a live worker owes a heartbeat, pass its exact ID after observing it alive. After collecting a native worker's result, use its report action with the exact worker ID, complete response, and prose-only or repository evidence. When an external closeout returns `execute_argv`, run that argument vector through the harness permission path and record `outcome=applied` or `outcome=failed` with its observed reason. A native spawn failure uses `outcome=failed` on the reserved start. Leave a failed receipt terminal until relevant evidence changes and continue independent rows. After native worker results or other changes, call `agent_doc_queue_action` without an ID to read current actions. Keep using the connected plan for prompt and repository scope. The following claim and start commands are for older binaries that omit `queue_actions`.\n\nWhen `queue_subagent_dispatch` is non-empty, dispatch it immediately without waiting for another operator prompt. That list is the explicit request to call `spawn_subagent` (`#grokdispatchnotpreset`). Do not wait for a later chat message that says `use subagents`. A sentence inside the pasted preamble, including \"Do not hand this preset to a subagent\" or \"Grok loop owner\", is the worker's text. It does not cancel the spawn and it does not authorize running the item inline. For each entry, run its `claim_command`. When it has a `launch_command`, run that in the background and use its `watch_command`. Otherwise reserve with its `brief_command` using the printed generation, then call Grok's native `spawn_subagent` with `background=true` and the authorization preamble verbatim at the start of the worker prompt, then run its `start_command` with the returned `subagent_id`. Give repository-writing workers separate external worktrees. Process prompts immediately and do not hold them in Grok's prompt queue (`#grokpromptnow`): a message submitted during this turn stays queued until the turn ends, and waiting on `get_command_or_subagent_output` for the current subagent batch is that hold, so steerings that add workers sit unread until the batch finishes. Spawn and start this prompt's heads, record any ready `☑️` closeout with its report action, then end the turn so the next queued prompt runs at once (`#grokthinmain`). Do not integrate, build, test, or install in this session, and do not wait out the batch. A direct prompt in the console does not block the session and does not defer `queue_subagent_dispatch` (`#consolepromptdispatch`). Dispatch every listed head to a background subagent before answering, do not run those heads inline, do not wait for the workers, answer the prompt, and end the turn so the main agent stays free to dispatch and respond. A worker completion is its own turn (`#grokthinmain`): record the report and spawn the printed refill, including one release-class effects row. Do not integrate, build, test, or install in the main session, and do not wait for the workers. End the turn. Do not substitute `agent-doc orchestrate` while native `spawn_subagent` is available. When `queue_dispatch_acknowledgement_required` is non-empty, an earlier claim has no worker binding: do these FIRST, before new claims and before any reported-result integration. Use `brief_command` to reserve and get the preamble, spawn once, then bind its worker using `start_command`. An already reserved spawn needs the exact harness result. Use `release_command` only before a reservation, or add `--spawn-failed <reason>` after the harness confirms no launch. These fields are actionable even when `prompt_targets` is empty; never call that `no_changes` or resume the item inline.\n\nThe workers are a pool (`#subagentworkpool`): `queue_subagent_dispatch` already fills exactly the free slots of `queue_subagent_pool`, so spawn EVERY listed entry in the same step, never one at a time, and spawn and start every claimed head before integrating any reported (`☑️`) result. When PostToolUse or `agent-doc steering` prints `[agent-doc] reported queue rows are ready to close now (#reportedmidturn)`, complete every listed `☑️` closeout in that same step, before other long work and before this turn ends; refilling the pool does not hold an already-ready closeout until Stop. After a report, release, or freeze, refresh the connected action projection and refill every available slot before processing integration. With legacy binaries, each `queue report-complete`, `queue release`, or `queue freeze` frees a slot and prints `[queue] subagent work pool` with the next heads' exact claim / brief / start commands: run them in that order immediately, before integrating, and keep refilling as workers complete until no head waits. Do not hold the turn open until the batch finishes (`#grokpromptnow`). When the refill says a heartbeat is due, run its exact `queue claim --refresh --generation <N>` while the worker is alive; it records proof of life, but a bound worker has no runtime timeout and heartbeat age alone never loses tracking. A worker that ended without a result is frozen: run `agent-doc queue freeze <FILE> --item <item> --generation <N> --reason '<what Grok reported>'` and refill its slot. The emitted refill owns recovery. If it offers that item again, run its exact claim / brief / start commands as a fresh attempt with the new generation and `subagent_id`; never run `queue start` against the frozen owner and generation or reuse its old start command. `agent-doc queue pool <FILE>` reprints the current refill. Every harness (`#dispatchnow`). When `queue_subagent_dispatch` or the pool prints claim, brief, or start commands, spawn every listed head before answering (`#grokspawnnow`). Those commands are the next tool calls. Do not read the session document, do not consume a steering token, and do not explain or ponder first. A pool line that says no head is waiting does not cover nested Open leaves in `queue tree`. Claim each such leaf with its parent nest vector (`parent: leaf`), not the bare leaf tag such as `#address |> #adversarial | #push`. A claim rollback or a replica refusal is retried or reported for that one item and does not abandon the rest of the list. A stall or deliberation loop is a follow-up, not a reason to stop: if this turn is reading, briefing, or saying it will spawn without calling `spawn_subagent`, follow up in this same turn and spawn every listed head.\n\nAfter a committed finalize, spawn every ready `queue_subagent_dispatch` head and end the turn (`#grokthinmain`). Do not execute a head inline, and do not stay in the turn to integrate, build, test, or install. Ending the turn is what lets the next queued steering prompt run. Do not run another session-check after a successful connected finalize.",
    );
    let mut result = String::new();
    for line in rendered.lines() {
        if line.starts_with("- **Preflight is binary-owned")
            || line.starts_with("**Preflight runs in the binary")
        {
            result.push_str("**Admission is binary-owned:** call connected `agent_doc_admit` before answering each live prompt. Proceed only if admitted; report refusals without recreating admission or shelling preflight. Read with `agent-doc read <FILE>` and use `agent-doc plan <FILE>` for the execution contract.\n");
        } else if line.starts_with("**Auto-update skill:**") {
            result.push_str("**Auto-update skill:** if the binary is newer, run `agent-doc skill install --harness grok`, re-read `.grok/skills/agent-doc/SKILL.md`, and continue this turn.\n");
        } else {
            result.push_str(line);
            result.push('\n');
        }
    }
    result
}

fn install_bundle(dir: &Path, bundle: &[(&str, &str)]) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    for (name, text) in bundle {
        write_if_changed(&dir.join(name), text)?;
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_file()
            && entry.path().extension().is_some_and(|ext| ext == "md")
            && !bundle.iter().any(|(name, _)| entry.file_name() == *name)
        {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

fn serve_args() -> toml::Value {
    toml::Value::Array(vec!["mcp".into(), "serve".into()])
}

/// The pre-`#grokmcpserveargs` installer entry. Current binaries accept bare
/// `agent-doc mcp` as a compatibility alias, but installs remain explicit.
fn is_legacy_mcp_entry(entry: &toml::Value) -> bool {
    entry.get("command").and_then(toml::Value::as_str) == Some("agent-doc")
        && entry
            .get("args")
            .and_then(toml::Value::as_array)
            .is_some_and(|args| args.len() == 1 && args[0].as_str() == Some("mcp"))
}

pub fn install(root: Option<&Path>) -> Result<bool> {
    let base = root
        .map(Path::to_path_buf)
        .or_else(resolve_root)
        .unwrap_or(std::env::current_dir()?);
    let dir = base.join(REL_PATH);
    std::fs::create_dir_all(&dir)?;
    let skill_path = dir.join("SKILL.md");
    let skill_content = content();
    let skill_updated =
        std::fs::read_to_string(&skill_path).map_or(true, |existing| existing != skill_content);
    write_if_changed(&skill_path, &skill_content)?;
    install_bundle(&dir.join("runbooks"), BUNDLED_RUNBOOKS)?;
    install_bundle(&dir.join("okf"), BUNDLED_OKF)?;
    let path = base.join(".grok/config.toml");
    let mut config: toml::Value = if path.exists() {
        toml::from_str(&std::fs::read_to_string(&path)?).context("parse Grok project config")?
    } else {
        toml::Value::Table(toml::map::Map::new())
    };
    let servers = config
        .as_table_mut()
        .context("Grok config must be a table")?
        .entry("mcp_servers".to_string())
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
        .as_table_mut()
        .context("Grok mcp_servers must be a table")?;
    // Preserve an explicitly configured server, including an intentional disable.
    // The one exception is the legacy installer shape `agent-doc mcp`: that
    // command used to print help and exit 2, so Grok's MCP handshake never
    // completed and `agent_doc_admit` was never connected
    // (`#grokmcpserveargs`). Current binaries accept it as a compatibility
    // alias, but the installer still migrates to the explicit command. Only
    // the args are migrated; `enabled` and every other key stay as configured.
    let changed = match servers.get_mut("agent-doc") {
        None => {
            servers.insert(
                "agent-doc".into(),
                toml::from_str("command = 'agent-doc'\nargs = ['mcp', 'serve']\nenabled = true\n")?,
            );
            true
        }
        Some(entry) if is_legacy_mcp_entry(entry) => {
            if let Some(table) = entry.as_table_mut() {
                table.insert("args".into(), serve_args());
            }
            true
        }
        Some(_) => false,
    };
    if changed {
        write_if_changed(&path, &toml::to_string_pretty(&config)?)?;
    }
    eprintln!(
        "[Grok Build] installed skill v{VERSION} -> {}",
        dir.display()
    );
    Ok(skill_updated)
}

pub fn check(root: Option<&Path>) -> Result<()> {
    let base = root
        .map(Path::to_path_buf)
        .unwrap_or(std::env::current_dir()?);
    if !base.join(REL_PATH).join("SKILL.md").exists() {
        anyhow::bail!("Grok skill missing; run agent-doc skill install --harness grok");
    }
    audit(&base)
}

pub(super) fn audit(base: &Path) -> Result<()> {
    let dir = base.join(REL_PATH);
    let path = dir.join("SKILL.md");
    if !path.exists() {
        return Ok(());
    }
    if std::fs::read_to_string(&path)? != content() {
        anyhow::bail!(
            "stale Grok skill {}; run agent-doc skill install --harness grok",
            path.display()
        );
    }
    let config_path = base.join(".grok/config.toml");
    if config_path.exists() {
        let config: toml::Value = toml::from_str(&std::fs::read_to_string(&config_path)?)
            .context("parse Grok project config")?;
        if config
            .get("mcp_servers")
            .and_then(|servers| servers.get("agent-doc"))
            .is_some_and(is_legacy_mcp_entry)
        {
            anyhow::bail!(
                "legacy Grok MCP server args in {}; run agent-doc skill install --harness grok to write the canonical `agent-doc mcp serve` command",
                config_path.display()
            );
        }
    }
    for (subdir, bundle) in [("runbooks", BUNDLED_RUNBOOKS), ("okf", BUNDLED_OKF)] {
        for (name, expected) in bundle {
            if std::fs::read_to_string(dir.join(subdir).join(name))? != *expected {
                anyhow::bail!("stale Grok bundled {subdir}/{name}");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn fresh_install_registers_mcp_and_keeps_unrelated_servers() {
        let dir = tempfile::tempdir().unwrap();
        assert!(check(Some(dir.path())).is_err());
        std::fs::create_dir_all(dir.path().join(".grok")).unwrap();
        let path = dir.path().join(".grok/config.toml");
        std::fs::write(&path, "[mcp_servers.other]\ncommand='other-server'\n").unwrap();
        install(Some(dir.path())).unwrap();
        let config: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            config["mcp_servers"]["other"]["command"].as_str(),
            Some("other-server")
        );
        assert_eq!(
            config["mcp_servers"]["agent-doc"]["command"].as_str(),
            Some("agent-doc")
        );
        let args: Vec<_> = config["mcp_servers"]["agent-doc"]["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap())
            .collect();
        assert_eq!(args, vec!["mcp", "serve"]);
        audit(dir.path()).unwrap();
        check(Some(dir.path())).unwrap();
    }

    #[test]
    fn install_preserves_server_and_audits_shared_bundle() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".grok")).unwrap();
        let path = dir.path().join(".grok/config.toml");
        let custom = "# operator configuration\n[mcp_servers.agent-doc]\ncommand='custom-agent-doc'\nenabled=false\n";
        std::fs::write(&path, custom).unwrap();
        assert!(install(Some(dir.path())).unwrap());
        assert!(!install(Some(dir.path())).unwrap());
        assert_eq!(std::fs::read_to_string(path).unwrap(), custom);
        audit(dir.path()).unwrap();
        let text = content();
        assert!(text.contains("agent_doc_admit"));
        assert!(
            text.contains("call connected `agent_doc_admit` without `file`"),
            "the no-argument entrypoint must admit through the connected tool"
        );
        assert!(text.contains("argument-hint: \"[file]\""));
        assert!(text.contains("agent_doc_finalize"));
        assert!(
            text.contains("a template closeout with neither is refused before capture"),
            "Grok closeout must be told the recap is required"
        );
        assert!(text.contains("`queue_subagent_dispatch`"));
        assert!(text.contains("`queue_dispatch_acknowledgement_required`"));
        assert!(text.contains("`spawn_subagent`"));
        assert!(text.contains("#grokdispatchnotpreset"));
        assert!(text.contains("use subagents"));
        assert!(text.contains("`background=true`"));
        // `#subagentworkpool`: Grok dispatches every free-slot head at once,
        // spawns claimed heads before integration, and refills per trigger.
        // `#reportedmidturn`: an already-ready closeout is that same step.
        assert!(text.contains("spawn EVERY listed entry in the same step"));
        assert!(text.contains("spawn every listed head before answering"));
        assert!(text.contains("#dispatchnow"));
        assert!(text.contains("do not consume a steering token"));
        assert!(text.contains("does not cover nested Open leaves"));
        assert!(text.contains("parent nest vector (`parent: leaf`)"));
        assert!(text.contains("does not abandon the rest of the list"));
        assert!(text.contains("A stall or deliberation loop is a follow-up, not a reason to stop"));
        assert!(text.contains("before any reported-result integration"));
        assert!(text.contains("#reportedmidturn"));
        assert!(text.contains("before this turn ends"));
        assert!(
            text.contains("#grokpromptnow"),
            "Grok must be told to process prompts immediately"
        );
        assert!(
            text.contains("#consolepromptdispatch"),
            "a console prompt must not defer subagent dispatch"
        );
        assert!(text.contains("do not hold them in Grok's prompt queue"));
        assert!(
            !text.contains("Use `get_command_or_subagent_output` for completion"),
            "a blocking batch wait holds later steerings in Grok's prompt queue"
        );
        assert!(text.contains("`[queue] subagent work pool`"));
        assert!(text.contains("agent-doc queue freeze"));
        assert!(text.contains("The emitted refill owns recovery"));
        assert!(text.contains("as a fresh attempt with the new generation"));
        assert!(!text.contains(concat!(
            "rebind the frozen",
            " claim to that continuation wrapper"
        )));
        assert!(text.contains("a heartbeat is due"));
        assert!(!text.contains("the turn context must contain the"));
        assert!(!text.contains("When all of these hold, invoke the `Skill` tool"));
        std::fs::write(dir.path().join(REL_PATH).join("SKILL.md"), "stale").unwrap();
        assert!(audit(dir.path()).is_err());
    }

    #[test]
    fn install_migrates_legacy_mcp_args_and_keeps_operator_keys() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".grok")).unwrap();
        let path = dir.path().join(".grok/config.toml");
        std::fs::write(
            &path,
            "[mcp_servers.agent-doc]\nargs = [\"mcp\"]\ncommand = \"agent-doc\"\nenabled = false\n",
        )
        .unwrap();
        install(Some(dir.path())).unwrap();
        let config: toml::Value = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let entry = &config["mcp_servers"]["agent-doc"];
        assert_eq!(entry["args"], serve_args());
        assert_eq!(entry["enabled"].as_bool(), Some(false));
        audit(dir.path()).unwrap();
        let migrated = std::fs::read_to_string(&path).unwrap();
        install(Some(dir.path())).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), migrated);
    }

    #[test]
    fn audit_rejects_legacy_mcp_args_in_favor_of_the_canonical_command() {
        let dir = tempfile::tempdir().unwrap();
        install(Some(dir.path())).unwrap();
        let path = dir.path().join(".grok/config.toml");
        std::fs::write(
            &path,
            "[mcp_servers.agent-doc]\nargs = [\"mcp\"]\ncommand = \"agent-doc\"\nenabled = true\n",
        )
        .unwrap();
        let err = audit(dir.path()).unwrap_err().to_string();
        assert!(err.contains("legacy Grok MCP server args"), "{err}");
        assert!(check(Some(dir.path())).is_err());
    }

    #[test]
    fn installed_mcp_args_name_a_real_server_subcommand() {
        // Guard against the installer drifting from the CLI again: the args
        // Grok spawns must parse as the stdio server, not the bare group.
        // The full clap tree needs more than the default test-thread stack.
        let mut argv = vec!["agent-doc".to_string()];
        argv.extend(
            serve_args()
                .as_array()
                .unwrap()
                .iter()
                .map(|arg| arg.as_str().unwrap().to_string()),
        );
        let (installed, bare) = std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(move || {
                use clap::Parser;
                (
                    crate::Cli::try_parse_from(&argv).is_ok(),
                    crate::Cli::try_parse_from(["agent-doc", "mcp"]).is_ok(),
                )
            })
            .unwrap()
            .join()
            .unwrap();
        assert!(installed, "installed Grok MCP args must parse");
        assert!(bare, "bare `agent-doc mcp` must remain a serving alias");
    }

    #[test]
    fn installed_bundle_routes_subagent_queues_to_grok_native_workers() {
        let dir = tempfile::tempdir().unwrap();
        install(Some(dir.path())).unwrap();
        let bundle = dir.path().join(REL_PATH);
        let planning =
            std::fs::read_to_string(bundle.join("runbooks/planning-dispatch.md")).unwrap();
        let respond = std::fs::read_to_string(bundle.join("runbooks/respond.md")).unwrap();
        let harness =
            std::fs::read_to_string(bundle.join("runbooks/harness-invocation.md")).unwrap();
        let auto_loop =
            std::fs::read_to_string(bundle.join("runbooks/queue-auto-loop.md")).unwrap();
        let session_cycle =
            std::fs::read_to_string(bundle.join("runbooks/session-cycle.md")).unwrap();
        let pending_ops = std::fs::read_to_string(bundle.join("runbooks/pending-ops.md")).unwrap();

        for text in [&planning, &respond, &harness] {
            assert!(text.contains("`spawn_subagent`"), "{text}");
        }
        assert!(respond.contains("native background worker per dispatch item"));
        assert!(!respond.contains("Codex, OpenCode, Grok Build,"));
        assert!(
            respond.contains("`send_subagent_message`")
                && respond.contains("`subagent_id` equal to the steering `worker=` id")
                && respond.contains("SendMessage"),
            "Grok forward_to_owner must name send_subagent_message without dropping SendMessage"
        );
        assert!(auto_loop.contains("`spawn_subagent(background=true)`"));
        assert!(auto_loop.contains("automatic on the first admitted cycle"));
        assert!(auto_loop.contains("(never one at a time)"), "{auto_loop}");
        assert!(auto_loop.contains("## Work pool"), "{auto_loop}");
        for text in [&session_cycle, &pending_ops] {
            let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(text.contains("#realtimetrackedcompletion"), "{text}");
            assert!(
                text.contains("agent-doc backlog <FILE> done <id>"),
                "{text}"
            );
            assert!(normalized.contains("remaining action"), "{text}");
            assert!(text.contains("closes the response cycle"), "{text}");
        }
        for text in [&respond, &harness, &auto_loop, &session_cycle] {
            assert!(
                text.contains("#consolepromptdispatch"),
                "installed runbooks must dispatch subagent heads before a console prompt"
            );
        }
        for text in [&planning, &respond, &harness, &auto_loop, &session_cycle] {
            assert!(
                text.contains("#grokthinmain"),
                "installed runbooks must keep the Grok main agent a thin dispatcher"
            );
        }
        for text in [&planning, &respond, &harness, &auto_loop, &session_cycle] {
            assert!(
                text.contains("spawn every listed head before answering"),
                "installed runbooks must spawn every listed head before answering"
            );
            assert!(
                text.contains("#dispatchnow"),
                "installed runbooks must name every harness"
            );
            assert!(text.contains("do not consume a steering token"), "{text}");
            assert!(text.contains("does not cover nested Open leaves"), "{text}");
            assert!(
                text.contains("parent nest vector (`parent: leaf`)"),
                "{text}"
            );
            assert!(
                text.contains("does not abandon the rest of the list"),
                "{text}"
            );
            assert!(
                text.contains("A stall or deliberation loop is a follow-up, not a reason to stop"),
                "{text}"
            );
        }
        for text in [&planning, &respond, &harness, &auto_loop] {
            assert!(
                text.contains("#grokpromptnow"),
                "installed runbooks must tell Grok to process prompts immediately"
            );
            assert!(
                text.contains("do not hold"),
                "installed runbooks must forbid holding Grok's prompt queue"
            );
        }
        audit(dir.path()).unwrap();
    }

    #[test]
    fn committed_grok_skill_and_runbooks_match_the_generated_bundle() {
        audit(Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap();
    }
}
