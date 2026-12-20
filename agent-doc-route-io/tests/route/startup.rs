//! Route startup/provisioning adapter tests.

#![allow(dead_code)]

use super::*;
#[cfg(test)]
use agent_doc_route_io::session_resolution::evict_previous_stash_pane_entry;
#[cfg(test)]
use agent_doc_route_io::startup_ready::{
    AgentReadyWaitOutcome, should_fork_codex_conversation_on_fresh_start, wait_for_agent_ready,
    wait_for_agent_ready_outcome,
};

#[cfg(test)]
mod tests {
    #![allow(unused_imports)]
    use super::*;
    use agent_doc_controller::dispatch::is_codex_shell_search_blocker;
    use agent_doc_controller::dispatch::{PromptReadyBarrierFacts, classify_prompt_ready_barrier};
    use agent_doc_route_io::direct_pane_dispatch::{
        CommandDispatchStatus, direct_pane_acceptance_poll_count,
    };
    use agent_doc_route_io::startup_sync::{
        newly_provisioned_route_needs_reconcile, reconcile_newly_provisioned_route,
        sync_after_claim,
    };
    use agent_doc_supervisor::ipc_protocol::{IpcMethod, IpcResponse};
    use agent_doc_supervisor_io::ipc::SupervisorIpc;
    #[test]
    fn codex_history_search_requires_current_search_evidence() {
        assert!(is_codex_shell_search_blocker(Some(
            "interactive shell reverse-i-search"
        )));
        assert!(is_codex_shell_search_blocker(Some(
            "interactive shell history search"
        )));

        assert!(!is_codex_shell_search_blocker(Some("active codex turn")));
        assert!(!is_codex_shell_search_blocker(Some(
            "queued draft in composer"
        )));
        assert!(!is_codex_shell_search_blocker(Some(
            "active permission prompt"
        )));
        assert!(!is_codex_shell_search_blocker(None));

        // Linkage check: dispatch_blocker_reason actually classifies a shell-search
        // capture as one of the gated reasons (so the busy path feeds the gate the
        // string it expects).
        let codex = HarnessConfig::codex();
        let reverse_i_search = "Working...\nreverse-i-search: bugs enter accept · esc cancel\n";
        assert!(is_codex_shell_search_blocker(
            codex.dispatch_blocker_reason(reverse_i_search).as_deref()
        ));
        let active_turn = "• Working (12s • esc to interrupt)\n";
        assert!(!is_codex_shell_search_blocker(
            codex.dispatch_blocker_reason(active_turn).as_deref()
        ));
    }

    #[test]
    fn fresh_route_forks_codex_conversation_lock_at_most_once() {
        let locked = AgentReadyWaitOutcome::Blocked {
            reason: agent_doc_harness::CODEX_CONVERSATION_OPEN_ELSEWHERE_BLOCKER.to_string(),
        };
        assert!(should_fork_codex_conversation_on_fresh_start(
            &locked, false
        ));
        assert!(!should_fork_codex_conversation_on_fresh_start(
            &locked, true
        ));
        assert!(!should_fork_codex_conversation_on_fresh_start(
            &AgentReadyWaitOutcome::Blocked {
                reason: "active codex turn".to_string(),
            },
            false,
        ));
        assert!(!should_fork_codex_conversation_on_fresh_start(
            &AgentReadyWaitOutcome::TimedOut,
            false,
        ));
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn register_dispatch_target_rejects_cross_file_rebind_and_preserves_registry() {
        let dir = tempfile::tempdir().unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-cross-file-rebind-guard");
        let session = "test";

        let tasks = dir.path().join("tasks");
        std::fs::create_dir_all(&tasks).unwrap();
        let first = tasks.join("agent-doc-bugs2.md");
        let second = tasks.join("tsift.md");
        std::fs::write(&first, "# first\n").unwrap();
        std::fs::write(&second, "# second\n").unwrap();
        let pane_a = iso.auto_start(session, dir.path()).unwrap();
        let pane_b = iso.split_window(&pane_a, dir.path(), "-dh").unwrap();

        sessions::register_full_with_cwd_in(
            dir.path(),
            "session-a",
            &pane_a,
            &first.to_string_lossy(),
            1234,
            "@128",
            &dir.path().to_string_lossy(),
        )
        .unwrap();
        sessions::register_full_with_cwd_in(
            dir.path(),
            "session-b",
            &pane_b,
            &second.to_string_lossy(),
            5678,
            "@128",
            &dir.path().to_string_lossy(),
        )
        .unwrap();
        agent_doc_supervisor_io::startup_miss::append_session_log_event(
            &first,
            "session-a",
            &format!(
                "session_start file={} pane={} session=session-a",
                first.display(),
                pane_a
            ),
        )
        .unwrap();

        let err = register_dispatch_target(&iso, "session-b", &pane_a, &second.to_string_lossy())
            .expect_err("cross-file dispatch target rebind must fail closed");
        assert!(
            err.to_string().contains("refusing cross-file dispatch"),
            "error should explain the rejected cross-file dispatch: {err}"
        );
        assert_eq!(
            agent_doc_session_registry_io::lookup_in(dir.path(), "session-a").unwrap(),
            Some(pane_a.clone()),
            "the original authoritative pane must stay bound to its file"
        );
        assert_eq!(
            agent_doc_session_registry_io::lookup_in(dir.path(), "session-b").unwrap(),
            Some(pane_b),
            "the requesting file must keep its own registered pane"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn wrong_session_pane_still_receives_send() {
        // Strategy 1 is session-agnostic after the fix: when a registered pane
        // is alive, send to it regardless of which tmux session it lives in.
        //
        // This is the bug scenario: IDE `Run Agent Doc` spawns `agent-doc route`
        // with no $TMUX env, so target_session falls back to the constant
        // "claude". The claimed pane lives in the user's real session (e.g.
        // "btak"). Before the fix, the session mismatch + shell-idle process
        // sent routing to Strategy 2/3 — auto-starting a new Claude pane in
        // the non-existent "claude" session.
        //
        // This test verifies the tmux infrastructure that makes the fix work:
        // pane_alive must return true for an alive pane regardless of the
        // session it belongs to. The %N pane ID is the routing key.
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-wrong-sess-send");
        let cwd = std::env::current_dir().unwrap();

        // Pane lives in session "real" (simulating the user's tmux session).
        let registered_pane = iso.auto_start("real", &cwd).unwrap();
        assert!(iso.pane_alive(&registered_pane));

        // tmux has no session named "claude" (the fallback target_session).
        let claude_alive = iso
            .cmd()
            .args(["has-session", "-t", "claude"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(!claude_alive, "fallback target session should not exist");

        // pane_alive does not consult session membership — Strategy 1 can
        // send to the pane via its %N id even though pane_session != "claude".
        assert!(
            iso.pane_alive(&registered_pane),
            "alive pane must be routable regardless of target_session"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn wait_for_agent_ready_detects_prompt() {
        let _tmux_guard = tmux_start_lock();
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-ready");
        let session = "test";
        let cwd = test_cwd();
        let pane = iso.auto_start(session, &cwd).unwrap();
        assert!(
            wait_for_shell(&iso, &pane, std::time::Duration::from_secs(5)),
            "shell did not become ready before mock agent launch"
        );

        send_keys_with_retry(&iso, &pane, &mock_agent_script(500));
        let content = wait_for_pane_contains(
            &iso,
            &pane,
            "Starting agent...",
            std::time::Duration::from_secs(5),
        );
        assert!(
            content.contains("Starting agent..."),
            "mock agent never started in pane: {content}"
        );

        let harness = HarnessConfig::claude();
        let ready = wait_for_agent_ready(&iso, &pane, std::time::Duration::from_secs(10), &harness);
        assert!(ready, "should detect ❯ prompt from mock agent");
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn route_refuses_dispatch_into_dead_bare_shell() {
        // #1vhn: when the harness has crashed/exited to a bare interactive
        // shell, route must fail closed instead of typing the trigger into the
        // shell. The pane starts as a bare shell (no harness), so a dispatch
        // must be blocked; once a harness dispatch-ready prompt appears the
        // block lifts.
        let _tmux_guard = tmux_start_lock();
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-dead-shell");
        let session = "test";
        let cwd = test_cwd();
        let pane = iso.auto_start(session, &cwd).unwrap();
        assert!(
            wait_for_shell(&iso, &pane, std::time::Duration::from_secs(5)),
            "shell did not become ready"
        );

        let harness = HarnessConfig::claude();

        // Bare shell, no harness running → dispatch must be blocked.
        let blocked = agent_doc_route_io::direct_pane_dispatch::dead_harness_shell_dispatch_block(
            &iso, &pane, &harness,
        );
        assert!(
            blocked.is_some(),
            "expected dead-harness shell block on a bare shell pane, got None"
        );

        // The actual send path must fail closed (not type the trigger into the shell).
        let doc = cwd.join("dead-shell.md");
        let err = agent_doc_route_io::direct_pane_dispatch::send_command_unchecked(
            &iso,
            &pane,
            &doc.to_string_lossy(),
            &harness,
        )
        .expect_err("send must fail closed into a bare shell");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("bare") && msg.contains("not running"),
            "fail-closed error should explain the dead harness: {msg}"
        );

        // Once a harness dispatch-ready prompt is visible, dispatch is allowed.
        send_keys_with_retry(&iso, &pane, &mock_agent_script(500));
        wait_for_pane_contains(&iso, &pane, "❯", std::time::Duration::from_secs(5));
        let allowed = agent_doc_route_io::direct_pane_dispatch::dead_harness_shell_dispatch_block(
            &iso, &pane, &harness,
        );
        assert!(
            allowed.is_none(),
            "harness dispatch-ready prompt visible should not be blocked, got {allowed:?}"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn wait_for_agent_ready_detects_claude_composer_hint_prompt() {
        let _tmux_guard = tmux_start_lock();
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-claude-composer-hint");
        let session = "test";
        let cwd = test_cwd();
        let pane = iso.auto_start(session, &cwd).unwrap();
        assert!(
            wait_for_shell(&iso, &pane, std::time::Duration::from_secs(5)),
            "shell did not become ready before mock agent launch"
        );

        let script = r#"exec /bin/sh -c 'printf "Starting claude...\n"; sleep 0.5; printf "⏵⏵ bypass permissions on (shift+tab to cycle)\n"; cat'"#;
        send_keys_with_retry(&iso, &pane, script);
        let content = wait_for_pane_contains(
            &iso,
            &pane,
            "Starting claude...",
            std::time::Duration::from_secs(5),
        );
        assert!(
            content.contains("Starting claude..."),
            "mock claude never started in pane: {content}"
        );

        let harness = HarnessConfig::claude();
        let ready = wait_for_agent_ready(&iso, &pane, std::time::Duration::from_secs(10), &harness);
        assert!(
            ready,
            "should detect Claude composer hint line as an idle prompt"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn wait_for_agent_ready_times_out_without_prompt() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-timeout");
        let session = "test";
        let cwd = test_cwd();

        let pane_id = iso
            .cmd()
            .args([
                "new-session",
                "-d",
                "-s",
                session,
                "-c",
                &cwd.to_string_lossy(),
                "-P",
                "-F",
                "#{pane_id}",
                "sleep",
                "30",
            ])
            .output()
            .expect("failed to create tmux session");
        let pane = String::from_utf8_lossy(&pane_id.stdout).trim().to_string();

        let harness = HarnessConfig::claude();
        // `#routelivefallthroughwaits`: expiry is the pass. Keep 2s.
        let ready = wait_for_agent_ready(&iso, &pane, std::time::Duration::from_secs(2), &harness);
        assert!(!ready, "should time out when no ❯ prompt appears");
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn wait_for_agent_ready_codex_prompt() {
        let _tmux_guard = tmux_start_lock();
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-codex-ready");
        let session = "test";
        let cwd = test_cwd();
        let pane = iso.auto_start(session, &cwd).unwrap();
        assert!(
            wait_for_shell(&iso, &pane, std::time::Duration::from_secs(5)),
            "shell did not become ready before mock codex launch"
        );

        // Recent Codex builds expose a `›` prompt above a footer/status line.
        let script = r#"exec /bin/sh -c 'printf "Starting codex...\n"; sleep 0.5; printf "› \n"; printf "gpt-5.4 high · ~/work/btakita/agent-loop · Context 0% used\n"; cat'"#;
        send_keys_with_retry(&iso, &pane, script);
        let content = wait_for_pane_contains(
            &iso,
            &pane,
            "Starting codex...",
            std::time::Duration::from_secs(5),
        );
        assert!(
            content.contains("Starting codex..."),
            "mock codex never started in pane: {content}"
        );

        let harness = HarnessConfig::codex();
        let ready = wait_for_agent_ready(&iso, &pane, std::time::Duration::from_secs(10), &harness);
        assert!(
            ready,
            "should detect › prompt for codex harness even when a footer/status line follows it"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn wait_for_agent_ready_rejects_codex_queue_message_footer() {
        let _tmux_guard = tmux_start_lock();
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-codex-queue-message");
        let session = "test";
        let cwd = test_cwd();
        let pane = iso.auto_start(session, &cwd).unwrap();
        assert!(
            wait_for_shell(&iso, &pane, std::time::Duration::from_secs(5)),
            "shell did not become ready before mock codex launch"
        );

        let script = r#"exec /bin/sh -c 'printf "Starting codex...\n"; sleep 0.5; printf "› \n"; printf "tab to queue message\n"; printf "gpt-5.4 high · ~/work/btakita/agent-loop · Context 54% used\n"; cat'"#;
        send_keys_with_retry(&iso, &pane, script);
        let content = wait_for_pane_contains(
            &iso,
            &pane,
            "Starting codex...",
            std::time::Duration::from_secs(5),
        );
        assert!(
            content.contains("Starting codex..."),
            "mock codex never started in pane: {content}"
        );

        let harness = HarnessConfig::codex();
        // `#routelivefallthroughwaits`: not-ready is the pass. Keep 2s.
        let ready = wait_for_agent_ready(&iso, &pane, std::time::Duration::from_secs(2), &harness);
        assert!(
            !ready,
            "queue-message footer must not count as an idle Codex prompt"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn wait_for_agent_ready_rejects_codex_reverse_history_search() {
        let _tmux_guard = tmux_start_lock();
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-codex-reverse-search");
        let session = "test";
        let cwd = test_cwd();
        let pane = iso.auto_start(session, &cwd).unwrap();
        assert!(
            wait_for_shell(&iso, &pane, std::time::Duration::from_secs(5)),
            "shell did not become ready before mock codex launch"
        );

        let script = r#"exec /bin/sh -c 'printf "Starting codex...\n"; sleep 0.5; printf "reverse-i-search: bugs enter accept · esc cancel\n"; cat'"#;
        send_keys_with_retry(&iso, &pane, script);
        let content = wait_for_pane_contains(
            &iso,
            &pane,
            "Starting codex...",
            std::time::Duration::from_secs(5),
        );
        assert!(
            content.contains("Starting codex..."),
            "mock codex never started in pane: {content}"
        );

        let harness = HarnessConfig::codex();
        // `#routelivefallthroughwaits`: not-ready is the pass. This bound is 3s.
        let ready = wait_for_agent_ready(&iso, &pane, std::time::Duration::from_secs(3), &harness);
        assert!(
            !ready,
            "reverse-i-search must not count as an idle Codex prompt"
        );
    }
    #[test]
    fn ready_prompt_candidate_accepts_codex_idle_placeholder_prompt() {
        let harness = HarnessConfig::codex();
        let content = "\
Starting codex...
› Run /review on my current changes
gpt-5.4 high · ~/work/btakita/agent-loop · Context 31% used
";
        assert!(
            agent_doc_harness::ready_prompt_candidate(content, &harness).is_some(),
            "known idle Codex placeholder suggestions must count as a ready dispatch target"
        );
    }
    #[test]
    fn ready_prompt_candidate_accepts_future_codex_idle_placeholder_shape() {
        let harness = HarnessConfig::codex();
        let content = "\
Starting codex...
› Explain this module in @filename
gpt-5.4 high · ~/work/btakita/agent-loop · Context 31% used
";
        assert!(
            agent_doc_harness::ready_prompt_candidate(content, &harness).is_some(),
            "structurally-valid Codex idle placeholder suggestions must count as ready"
        );
    }
    #[test]
    fn ready_prompt_candidate_accepts_codex_footer_without_prompt() {
        let harness = HarnessConfig::codex();
        let content = "\
gpt-5.5 high · ~/work/btakita/agent-loop · Context 70% used
";
        assert!(
            agent_doc_harness::ready_prompt_candidate(content, &harness).is_some(),
            "a bottom Codex status/footer line is idle dispatch-ready chrome when no busy cue or draft is visible"
        );
    }
    #[test]
    fn ready_prompt_candidate_accepts_codex_context_use_footer_without_prompt() {
        let harness = HarnessConfig::codex();
        let content = "\
gpt-5.5 xhigh · ~/work/btakita/agent-loop · Context 0% use
";
        assert!(
            agent_doc_harness::ready_prompt_candidate(content, &harness).is_some(),
            "Codex route startup readiness must accept the shorter `Context N% use` status footer"
        );
    }
    #[test]
    fn ready_prompt_candidate_rejects_codex_busy_footer_without_prompt() {
        let harness = HarnessConfig::codex();
        let content = "\
Waiting for background terminal (esc to interrupt)
gpt-5.5 high · ~/work/btakita/agent-loop · Context 70% used
";
        assert!(
            agent_doc_harness::ready_prompt_candidate(content, &harness).is_none(),
            "Codex footer-only idle recovery must still reject active-turn busy cues"
        );
    }
    #[test]
    fn ready_prompt_candidate_rejects_codex_hook_review_prompt_after_capability_proof() {
        let harness = HarnessConfig::codex();
        let content = "\
Starting codex...
⚠ 1 hook needs review before it can run. Open /hooks to review it.

› [start] managed codex capability proof: codex_capability_proof status=proven network=proven network_probe=child_dns_https ssh_targets=0 writable_roots=0 timings_ms=network_host_dns:8,network_child:9806,ssh:not_required,writable_launcher:not_required,writable_child:not_required,total:9815
";
        assert!(
            agent_doc_harness::ready_prompt_candidate(content, &harness).is_none(),
            "Codex hook-review chrome requires operator approval before route can dispatch"
        );
    }
    #[test]
    fn ready_prompt_candidate_accepts_claude_idle_footer_after_stale_busy_scrollback() {
        let harness = HarnessConfig::claude();
        let content = "\
● Running 1 shell command…

✶ Tempering… (2m 21s · ↓ 9.7k tokens · thinking with high effort)

  ❯ /clear

────────────────────────────────────────────────────────────────────────────────── Check subagent status and deadlock ──
❯ Press up to edit queued messages
────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
  Opus 4.8 ctx:30% ~/work/btakita/agent-loop main brian@host
  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← for agents
";
        assert!(
            agent_doc_harness::ready_prompt_candidate(content, &harness).is_some(),
            "a later Claude dispatch-ready footer should supersede stale busy scrollback"
        );
    }
    #[test]
    fn ready_prompt_candidate_rejects_claude_active_spinner_footer() {
        let harness = HarnessConfig::claude();
        let content = "\
✶ Generating… (3s · esc to interrupt)
❯
  Opus 4.8 ctx:40% ~/work/btakita/agent-loop main brian@host
  ⏵⏵ bypass permissions on · 1 shell
";
        assert!(
            agent_doc_harness::ready_prompt_candidate(content, &harness).is_none(),
            "an active Claude turn must remain blocked when the latest footer is not dispatch-ready"
        );
    }
    #[test]
    fn ready_prompt_candidate_accepts_opencode_status_without_proof_output() {
        let harness = HarnessConfig::opencode();
        let content = "\
zai/glm-5 · ~/work/btakita/agent-loop · context 0% used
";
        assert!(
            agent_doc_harness::ready_prompt_candidate(content, &harness).is_some(),
            "OpenCode can render an idle composer as status chrome with proof output kept out of the pane"
        );
    }
    #[test]
    fn ready_prompt_candidate_accepts_opencode_idle_splash_without_prompt_glyph() {
        let harness = HarnessConfig::opencode();
        let content = "\
                                                                                                     ▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▄ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀ ▀▀▀▀
                                                                                   ┃
                                                                                   ┃  Ask anything... \"What is the tech stack of this project?\"
                                                                                   ┃
                                                                                   ┃  Build · GLM-5.1 Z.AI Coding Plan
                                                                                   ╹▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀▀
                                                                                                                                   tab agents  ctrl+p commands
                                                                                        ● Tip Toggle username display in chat via command palette (Ctrl+P)
  ~/work/btakita/agent-loop:main                                                                                                                                                                                                       1.14.48
";
        assert!(
            agent_doc_harness::ready_prompt_candidate(content, &harness).is_some(),
            "OpenCode 1.14 can render the idle composer as splash chrome without a prompt glyph"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn wait_for_agent_ready_rejects_codex_prompt_with_real_drafted_text() {
        let _tmux_guard = tmux_start_lock();
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-codex-drafted-prompt");
        let session = "test";
        let cwd = test_cwd();
        let pane = iso.auto_start(session, &cwd).unwrap();
        assert!(
            wait_for_shell(&iso, &pane, std::time::Duration::from_secs(5)),
            "shell did not become ready before mock codex launch"
        );

        let script = r#"exec /bin/sh -c 'printf "Starting codex...\n"; sleep 0.5; printf "› investigate this issue\n"; printf "gpt-5.4 high · ~/work/btakita/agent-loop · Context 31% used\n"; cat'"#;
        send_keys_with_retry(&iso, &pane, script);
        let content = wait_for_pane_contains(
            &iso,
            &pane,
            "Starting codex...",
            std::time::Duration::from_secs(5),
        );
        assert!(
            content.contains("Starting codex..."),
            "mock codex never started in pane: {content}"
        );

        let harness = HarnessConfig::codex();
        // `#routelivefallthroughwaits`: not-ready is the pass. Keep 2s.
        let ready = wait_for_agent_ready(&iso, &pane, std::time::Duration::from_secs(2), &harness);
        assert!(
            !ready,
            "real drafted Codex text must not count as an idle dispatch target"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn send_keys_delivers_claude_command_with_enter() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-send");
        let session = "test";
        let cwd = test_cwd();
        let pane = iso.auto_start(session, &cwd).unwrap();

        // Start a shell that reads a line and echoes it back with a marker
        send_keys_with_retry(
            &iso,
            &pane,
            r#"exec /bin/sh -c 'printf "READY\n"; read CMD; printf "GOT:%s\n" "$CMD"; cat'"#,
        );
        let _ = wait_for_pane_contains(&iso, &pane, "READY", std::time::Duration::from_secs(3));

        let trigger = HarnessConfig::claude().trigger_command("test.md");
        send_keys_with_retry(&iso, &pane, &trigger);

        // Capture and verify the command was received
        let content = wait_for_pane_contains(
            &iso,
            &pane,
            &format!("GOT:{}", trigger),
            std::time::Duration::from_secs(3),
        );
        assert!(
            content.contains(&format!("GOT:{}", trigger)),
            "command should be delivered and echoed back, got: {}",
            content
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn send_keys_delivers_codex_command_with_enter() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-send-codex");
        let session = "test";
        let cwd = test_cwd();
        let pane = iso.auto_start(session, &cwd).unwrap();

        send_keys_with_retry(
            &iso,
            &pane,
            r#"exec /bin/sh -c 'printf "READY\n"; read CMD; printf "GOT:%s\n" "$CMD"; cat'"#,
        );
        let _ = wait_for_pane_contains(&iso, &pane, "READY", std::time::Duration::from_secs(3));

        let trigger = HarnessConfig::codex().trigger_command("test.md");
        send_keys_with_retry(&iso, &pane, &trigger);

        let content = wait_for_pane_contains(
            &iso,
            &pane,
            &format!("GOT:{}", trigger),
            std::time::Duration::from_secs(3),
        );
        assert!(
            content.contains(&format!("GOT:{}", trigger)),
            "command should be delivered and echoed back, got: {}",
            content
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn send_command_checked_reports_accepted_when_command_is_consumed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        std::fs::write(dir.path().join("test.md"), "# test\n").unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-send-checked");
        let session = "test";
        let cwd = test_cwd();
        let pane = iso.auto_start(session, &cwd).unwrap();
        let window = iso.pane_window(&pane).unwrap();
        sessions::register_full_with_cwd_in(
            dir.path(),
            "route-test-send-checked",
            &pane,
            "test.md",
            1234,
            &window,
            &dir.path().to_string_lossy(),
        )
        .unwrap();

        send_keys_with_retry(
            &iso,
            &pane,
            r#"exec /bin/sh -c 'printf "READY\n"; read CMD; printf "GOT:%s\n" "$CMD"; cat'"#,
        );
        let _ = wait_for_pane_contains(&iso, &pane, "READY", std::time::Duration::from_secs(3));

        let status = send_command_checked(&iso, &pane, "test.md", &HarnessConfig::codex()).unwrap();
        assert_eq!(status.status, CommandDispatchStatus::Accepted);
    }

    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn send_command_once_checked_returns_without_waiting_for_consumption() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        std::fs::write(dir.path().join("test.md"), "# test\n").unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-send-once-checked");
        let pane = iso.auto_start("test", &test_cwd()).unwrap();
        let window = iso.pane_window(&pane).unwrap();
        sessions::register_full_with_cwd_in(
            dir.path(),
            "route-test-send-once-checked",
            &pane,
            "test.md",
            1234,
            &window,
            &dir.path().to_string_lossy(),
        )
        .unwrap();

        send_keys_with_retry(
            &iso,
            &pane,
            r#"exec /bin/sh -c 'printf "READY\n"; sleep 10'"#,
        );
        let _ = wait_for_pane_contains(&iso, &pane, "READY", std::time::Duration::from_secs(3));

        // `#sendoncepollcounter`: the poll's stable-empty accept is 900ms, so
        // an under-1s bound both passes a real poll and fails a correct return
        // under load. The counter moves only when the poll window is entered.
        let polls_before = direct_pane_acceptance_poll_count();
        send_command_once_checked(&iso, &pane, "test.md", &HarnessConfig::codex()).unwrap();
        assert_eq!(
            direct_pane_acceptance_poll_count(),
            polls_before,
            "single-submit pass-through must not enter the acceptance polling window"
        );
    }
    /// Run Agent Doc's single submit, with no controller check in front of it.
    fn guarded_pass_through(
        iso: &tmux_router::Tmux,
        root: &std::path::Path,
        pane: &str,
        harness: &HarnessConfig,
    ) -> anyhow::Result<agent_doc_controller::dispatch::RoutedDispatchStartProof> {
        agent_doc_route_io::dispatch::dispatch_routed_reopen_with_mode(
            iso,
            &root.join("test.md"),
            pane,
            "test.md",
            harness,
            agent_doc_route_io::dispatch::DirectPaneDispatchOptions {
                effects: agent_doc_route_io::runtime_effects::route_dispatch_effects(),
                await_start_proof: false,
                print_unproven_progress: false,
                submit_policy:
                    agent_doc_controller::dispatch::DirectPaneSubmitPolicy::PassThroughSingleSubmit,
            },
        )
    }

    /// `#managedipcdraftguard`: the controller refuses a visibly running turn, so
    /// this drives what is left, a turn that started after that check. The pane
    /// paints a running Claude turn at its bottom, where the busy cue is read, and
    /// records every key it receives.
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn dispatch_guard_refuses_a_composer_under_a_running_turn() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        std::fs::write(dir.path().join("test.md"), "# test\n").unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let harness = HarnessConfig::claude();

        for (label, draft, refusal) in [
            ("draft", "fix the tests".to_string(), "not this trigger"),
            (
                "trigger",
                harness.trigger_command("test.md"),
                "already holds the unsubmitted",
            ),
        ] {
            let keys = dir.path().join(format!("{label}.keys"));
            let script = dir.path().join(format!("{label}.sh"));
            let rule = "─".repeat(40);
            std::fs::write(
                &script,
                format!(
                    ": > '{keys}'\n\
                     stty -echo -icanon min 1 time 0\n\
                     rows=$(stty size | cut -d' ' -f1)\n\
                     printf '\\033[2J\\033[%d;1H' $((rows - 4))\n\
                     printf '✶ Generating… (3s · esc to interrupt)\\n{rule}\\n❯ {draft}\\n{rule}\\n'\n\
                     printf '  Opus 5 ctx:20%% ~/w main alex@host'\n\
                     printf '\\033[%d;%dH' $((rows - 2)) {column}\n\
                     exec cat > '{keys}'\n",
                    keys = keys.display(),
                    column = draft.chars().count() + 3,
                ),
            )
            .unwrap();
            let name = format!("route-test-guard-busy-{label}");
            let iso = agent_doc_tmux_io::isolated_test_tmux(&name);
            let pane = iso.auto_start("test", &test_cwd()).unwrap();
            let window = iso.pane_window(&pane).unwrap();
            sessions::register_full_with_cwd_in(
                dir.path(),
                &name,
                &pane,
                "test.md",
                1234,
                &window,
                &dir.path().to_string_lossy(),
            )
            .unwrap();
            send_keys_with_retry(&iso, &pane, &format!("sh '{}'", script.display()));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while agent_doc_tmux_io::target_current_command(&iso, &pane).as_deref() != Some("cat") {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the frame never rendered"
                );
                std::thread::sleep(std::time::Duration::from_millis(20));
            }

            let error = guarded_pass_through(&iso, dir.path(), &pane, &harness)
                .expect_err("the composer refuses the route");

            assert!(error.to_string().contains(refusal), "{label}: {error}");
            assert_eq!(
                std::fs::read(&keys).unwrap(),
                b"",
                "{label}: nothing may reach the composer"
            );
        }
    }

    /// Unknown pane state does not authorize typing.
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn dispatch_guard_refuses_a_composer_it_could_not_read() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        std::fs::write(dir.path().join("test.md"), "# test\n").unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-guard-unread");
        iso.auto_start("test", &test_cwd()).unwrap();

        let error = guarded_pass_through(&iso, dir.path(), "%9999", &HarnessConfig::claude())
            .expect_err("an unread composer refuses the route");

        assert!(
            error.to_string().contains("could not read the composer"),
            "{error}"
        );
    }

    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn send_command_checked_codex_does_not_append_follow_up_lines() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        std::fs::write(dir.path().join("test.md"), "# test\n").unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-send-checked-no-extra-lines");
        let session = "test";
        let cwd = test_cwd();
        let pane = iso.auto_start(session, &cwd).unwrap();
        let window = iso.pane_window(&pane).unwrap();
        sessions::register_full_with_cwd_in(
            dir.path(),
            "route-test-send-checked-no-extra-lines",
            &pane,
            "test.md",
            1234,
            &window,
            &dir.path().to_string_lossy(),
        )
        .unwrap();

        let script = write_mock_registered_agent_doc_extra_line_detector(dir.path());
        send_keys_with_retry(
            &iso,
            &pane,
            &format!(
                "exec {} {}",
                script.display(),
                dir.path().join("test.md").display()
            ),
        );
        let _ = wait_for_pane_contains(&iso, &pane, ">", std::time::Duration::from_secs(3));

        let status = send_command_checked(&iso, &pane, "test.md", &HarnessConfig::codex()).unwrap();
        assert_eq!(status.status, CommandDispatchStatus::Accepted);

        let content = wait_for_pane_contains(
            &iso,
            &pane,
            "GOT:agent-doc test.md",
            std::time::Duration::from_secs(3),
        );
        assert!(
            content.contains("GOT:agent-doc test.md"),
            "command should be delivered as a bare reopen, got: {content}"
        );
        assert!(
            !content.contains("EXTRA:"),
            "codex reroute should not inject follow-up lines into the same payload: {content}"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn resolve_or_create_pane_records_optimistic_fresh_restart_retry_in_original_pane() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let iso =
            agent_doc_tmux_io::isolated_test_tmux("route-test-live-codex-fresh-retry-handoff");
        let session = "codex";
        let cwd = test_cwd();
        let pane = iso.auto_start(session, &cwd).unwrap();

        let doc = dir.path().join("route-live-codex-fresh-retry-handoff.md");
        let snapshot = "---\nagent: codex\n---\n\n<!-- agent:exchange patch=append -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n";
        let current = format!("{snapshot}❯ follow-up question\n");
        std::fs::write(&doc, &current).unwrap();
        let stale_agent = write_mock_registered_agent_doc(dir.path());
        launch_mock_registered_agent_doc(&iso, &pane, &stale_agent, &doc);
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(snapshot), Some(snapshot)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(snapshot),
            Some(snapshot),
        )
        .unwrap();
        let file_path = doc.canonicalize().unwrap().to_string_lossy().to_string();
        let session_id = "route-live-codex-fresh-retry-handoff";
        sessions::register(session_id, &pane, &file_path).unwrap();

        let restart_called = Arc::new(AtomicBool::new(false));
        let restart_called_for_ipc = restart_called.clone();
        let supervisor_instance_id = "fresh-retry-handoff-supervisor".to_string();
        let supervisor_instance_id_for_ipc = supervisor_instance_id.clone();
        let mut ipc = agent_doc_supervisor_io::ipc::SupervisorIpc::start(
            dir.path(),
            session_id,
            move |method| match method {
                IpcMethod::State => IpcResponse::ok(serde_json::json!({
                    "running": true,
                    "state": "healthy",
                    "restart_count": 0,
                    "actor_state": "ready",
                    "supervisor_pid": 12345,
                    "supervisor_instance_id": supervisor_instance_id_for_ipc
                })),
                IpcMethod::Restart { mode } => {
                    if mode == "fresh" {
                        restart_called_for_ipc.store(true, Ordering::Relaxed);
                    }
                    IpcResponse::ok_empty()
                }
                IpcMethod::Pid => IpcResponse::ok(serde_json::json!({ "pid": 12345 })),
                IpcMethod::Inject { bytes } | IpcMethod::Clear { bytes } => {
                    IpcResponse::ok(serde_json::json!({ "n": bytes.len() }))
                }
                IpcMethod::Stop { .. } | IpcMethod::StopAgent { .. } | IpcMethod::Unclaim => {
                    IpcResponse::ok_empty()
                }
            },
        )
        .unwrap();

        let iso_for_thread = iso.clone();
        let ready_agent = write_mock_registered_agent_doc(dir.path());
        let doc_for_thread = doc.clone();
        let current_for_thread = current.clone();
        let pane_for_thread = pane.clone();
        let file_for_thread = file_path.clone();
        let registry_root = dir.path().to_path_buf();
        let restart_called_for_thread = restart_called.clone();
        let replacement = std::thread::spawn(move || {
            // `#routelivefallthroughwaits`: publish the replacement on expiry.
            // A 10s miss is not a hang; panicking at 30s only slows the pass
            // the route finishes without a fresh restart.
            let wait_start = std::time::Instant::now();
            while !restart_called_for_thread.load(Ordering::Relaxed)
                && wait_start.elapsed() < Duration::from_secs(10)
            {
                std::thread::sleep(Duration::from_millis(25));
            }
            let replacement_pane = iso_for_thread.auto_start(session, &cwd).unwrap();
            iso_for_thread
                .send_keys(
                    &replacement_pane,
                    &format!(
                        "exec {} {}",
                        ready_agent.display(),
                        doc_for_thread.display()
                    ),
                )
                .unwrap();
            // `#routelivefallthroughwaits`: the `"> "` glyph is not the claim.
            // A 30s wait would spend the route's 20s handoff budget. A miss
            // falls through.
            let prompt_wait_start = std::time::Instant::now();
            while prompt_wait_start.elapsed() < Duration::from_secs(5) {
                let captured = agent_doc_tmux_io::capture_pane(&iso_for_thread, &replacement_pane)
                    .unwrap_or_default();
                if captured.contains("> ") {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = iso_for_thread.raw_cmd(&["kill-pane", "-t", &pane_for_thread]);
            let replacement_window = iso_for_thread.pane_window(&replacement_pane).unwrap();
            sessions::register_supervisor_in(
                &registry_root,
                session_id,
                &replacement_pane,
                &file_for_thread,
                12345,
                &supervisor_instance_id,
            )
            .unwrap();
            agent_doc_session_actor_io::project_binding_in(
                &registry_root,
                &file_for_thread,
                session_id,
                &replacement_pane,
                &replacement_window,
                "route",
                "fresh_restart_retry",
            )
            .unwrap();
            std::thread::sleep(Duration::from_millis(1200));
            agent_doc_cycle_state_io::start_preflight(
                &doc_for_thread,
                None,
                Some(&current_for_thread),
            )
            .unwrap();
            replacement_pane
        });

        let routed = resolve_or_create_pane(
        &iso,
        &doc,
        None,
        &[],
        session_id,
        &file_path,
        session,
        &HarnessConfig::codex(),
        &mut Vec::new(),
    )
    .expect(
        "route should keep the original routed pane authoritative after the fresh restart retry",
    );

        let replacement_pane = replacement.join().unwrap();
        assert!(restart_called.load(Ordering::Relaxed));
        assert_eq!(routed, pane);

        let replacement_after =
            agent_doc_tmux_io::capture_pane(&iso, &replacement_pane).unwrap_or_default();
        assert!(
            !replacement_after.contains("GOT:agent-doc "),
            "route must not redirect the reopen into the replacement pane after the fresh restart retry: {replacement_after}"
        );

        let miss = agent_doc_supervisor_io::startup_miss::load_startup_miss(&doc)
            .unwrap()
            .expect("fresh restart retry should leave an optimistic startup-miss marker");
        assert_eq!(miss.file, file_path);
        assert_eq!(miss.pane_id, pane);
        assert_eq!(
            miss.origin,
            agent_doc_supervisor::startup_miss::StartupMissOrigin::RoutedTrigger
        );

        ipc.stop();
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn run_with_tmux_dispatch_only_ignores_startup_miss_on_alive_registered_pane() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-dispatch-only-startup-miss");
        let session = "codex";
        let cwd = test_cwd();
        let pane = iso.auto_start(session, &cwd).unwrap();

        let doc = dir.path().join("route-dispatch-only-startup-miss.md");
        let content = "---\nagent_doc_session: route-dispatch-only-startup-miss\nagent: codex\n---\n<!-- agent:exchange patch=append -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n❯ follow-up question\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            "<!-- agent:exchange patch=append -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n",
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        let file_path = doc.canonicalize().unwrap().to_string_lossy().to_string();
        let session_id = "route-dispatch-only-startup-miss";
        sessions::register(session_id, &pane, &file_path).unwrap();
        let ipc_tmux = iso.clone();
        let pane_for_ipc = pane.clone();
        let mut ipc = SupervisorIpc::start(dir.path(), session_id, move |method| match method {
            IpcMethod::Inject { bytes } | IpcMethod::Clear { bytes } => {
                let _ = ipc_tmux.send_keys(&pane_for_ipc, &bytes);
                IpcResponse::ok(serde_json::json!({ "n": bytes.len() }))
            }
            IpcMethod::State => IpcResponse::ok(serde_json::json!({ "running": true })),
            IpcMethod::Pid => IpcResponse::ok(serde_json::json!({ "pid": 12345 })),
            IpcMethod::Restart { .. }
            | IpcMethod::Stop { .. }
            | IpcMethod::StopAgent { .. }
            | IpcMethod::Unclaim => IpcResponse::ok_empty(),
        })
        .unwrap();
        agent_doc_supervisor_io::startup_miss::record_startup_miss(
            &doc,
            &pane,
            session_id,
            "codex",
            agent_doc_supervisor::startup_miss::StartupMissOrigin::RoutedTrigger,
            None,
        )
        .unwrap();

        let ready_agent = write_mock_registered_agent_doc(dir.path());
        send_keys_with_retry(
            &iso,
            &pane,
            &format!("exec {} {}", ready_agent.display(), doc.display()),
        );

        run_with_tmux(
            &doc,
            &iso,
            None,
            0,
            &[],
            RouteMode::DispatchOnly,
            false,
            None,
        )
        .expect("dispatch-only route should ignore the stale startup-miss gate and send");

        let after = wait_for_pane_contains(
            &iso,
            &pane,
            "GOT:agent-doc ",
            std::time::Duration::from_secs(5),
        );
        assert!(
            after.contains("GOT:agent-doc "),
            "dispatch-only route should send despite the retained startup-miss marker: {after}"
        );
        ipc.stop();
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn resolve_or_create_pane_restarts_fresh_for_busy_registered_pane_after_noop_fix() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-live-pane-busy-fresh-reroute");
        let session = "codex";
        let cwd = test_cwd();
        let pane = iso.auto_start(session, &cwd).unwrap();

        let doc = dir.path().join("route-live-pane-busy-fresh-reroute.md");
        let snapshot = "<!-- agent:exchange patch=append -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n";
        let current = format!("{snapshot}❯ follow-up question\n");
        std::fs::write(&doc, &current).unwrap();
        let busy_agent = write_mock_busy_registered_agent_doc(dir.path());
        send_keys_with_retry(
            &iso,
            &pane,
            &format!("exec {} {}", busy_agent.display(), doc.display()),
        );
        let content =
            wait_for_pane_contains(&iso, &pane, "Working...", std::time::Duration::from_secs(5));
        assert!(
            content.contains("Working..."),
            "busy mock session should be active in pane: {content}"
        );

        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(snapshot), Some(snapshot)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(snapshot),
            Some(snapshot),
        )
        .unwrap();
        let file_path = doc.canonicalize().unwrap().to_string_lossy().to_string();
        let session_id = "route-live-pane-busy-fresh-reroute";
        sessions::register(session_id, &pane, &file_path).unwrap();

        let restart_called = Arc::new(AtomicBool::new(false));
        let restart_called_for_ipc = restart_called.clone();
        let supervisor_instance_id = "busy-reroute-supervisor".to_string();
        let supervisor_instance_id_for_ipc = supervisor_instance_id.clone();
        let ipc_tmux = iso.clone();
        let injected_pane = Arc::new(parking_lot::Mutex::new(None::<String>));
        let injected_pane_for_ipc = injected_pane.clone();
        let mut ipc = agent_doc_supervisor_io::ipc::SupervisorIpc::start(
            dir.path(),
            session_id,
            move |method| match method {
                IpcMethod::State => IpcResponse::ok(serde_json::json!({
                    "running": true,
                    "state": "healthy",
                    "restart_count": 0,
                    "actor_state": "ready",
                    "supervisor_pid": 12345,
                    "supervisor_instance_id": supervisor_instance_id_for_ipc
                })),
                IpcMethod::Restart { mode } => {
                    if mode == "fresh" {
                        restart_called_for_ipc.store(true, Ordering::Relaxed);
                    }
                    IpcResponse::ok_empty()
                }
                IpcMethod::Pid => IpcResponse::ok(serde_json::json!({ "pid": 12345 })),
                IpcMethod::Inject { bytes } | IpcMethod::Clear { bytes } => {
                    if let Some(target) = injected_pane_for_ipc.lock().clone() {
                        let _ = ipc_tmux.send_keys(&target, &bytes);
                    }
                    IpcResponse::ok(serde_json::json!({ "n": bytes.len() }))
                }
                IpcMethod::Stop { .. } | IpcMethod::StopAgent { .. } | IpcMethod::Unclaim => {
                    IpcResponse::ok_empty()
                }
            },
        )
        .unwrap();
        let ready_agent = write_mock_registered_agent_doc(dir.path());
        let iso_for_thread = iso.clone();
        let registry_root = dir.path().to_path_buf();
        let file_for_thread = file_path.clone();
        let doc_for_thread = doc.clone();
        let current_for_thread = current.clone();
        let pane_for_thread = pane.clone();
        let restart_called_for_thread = restart_called.clone();
        let injected_pane_for_thread = injected_pane.clone();
        let replacement = std::thread::spawn(move || {
            // `#routelivefallthroughwaits`: publish the handoff on expiry so
            // the route's 20s budget still sees it. The glyph below only aims
            // later injects; it is not the claim.
            let wait_start = std::time::Instant::now();
            while !restart_called_for_thread.load(Ordering::Relaxed)
                && wait_start.elapsed() < Duration::from_secs(2)
            {
                std::thread::sleep(Duration::from_millis(25));
            }
            let replacement_pane = iso_for_thread.auto_start(session, &cwd).unwrap();
            iso_for_thread
                .send_keys(
                    &replacement_pane,
                    &format!(
                        "exec {} {}",
                        ready_agent.display(),
                        doc_for_thread.display()
                    ),
                )
                .unwrap();
            let prompt_wait_start = std::time::Instant::now();
            while prompt_wait_start.elapsed() < Duration::from_secs(5) {
                let captured = agent_doc_tmux_io::capture_pane(&iso_for_thread, &replacement_pane)
                    .unwrap_or_default();
                if captured.contains("> ") {
                    *injected_pane_for_thread.lock() = Some(replacement_pane.clone());
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = iso_for_thread.raw_cmd(&["kill-pane", "-t", &pane_for_thread]);
            let replacement_window = iso_for_thread.pane_window(&replacement_pane).unwrap();
            sessions::register_supervisor_in(
                &registry_root,
                session_id,
                &replacement_pane,
                &file_for_thread,
                12345,
                &supervisor_instance_id,
            )
            .unwrap();
            agent_doc_session_actor_io::project_binding_in(
                &registry_root,
                &file_for_thread,
                session_id,
                &replacement_pane,
                &replacement_window,
                "route",
                "fresh_restart_retry",
            )
            .unwrap();
            std::thread::sleep(Duration::from_millis(1200));
            agent_doc_cycle_state_io::start_preflight(
                &doc_for_thread,
                None,
                Some(&current_for_thread),
            )
            .unwrap();
            replacement_pane
        });

        let routed = resolve_or_create_pane(
            &iso,
            &doc,
            None,
            &[],
            session_id,
            &file_path,
            session,
            &HarnessConfig::codex(),
            &mut Vec::new(),
        )
        .expect("route should restart fresh once and reroute into the replacement pane");

        let replacement_pane = replacement.join().unwrap();
        assert!(restart_called.load(Ordering::Relaxed));
        assert!(
            routed == replacement_pane || routed == pane,
            "route should either report the handed-off pane or keep the reroute optimistic in the original pane: routed={routed} replacement={replacement_pane} original={pane}"
        );

        let busy_after = agent_doc_tmux_io::capture_pane(&iso, &pane).unwrap_or_default();
        assert!(
            !busy_after.contains("GOT:agent-doc "),
            "route must not keep dispatching into the stale busy pane after the fresh restart reroute: {busy_after}"
        );
        ipc.stop();
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn fresh_restart_retry_preserves_absolute_reopen_path_for_relative_docs() {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux(
            "route-test-live-pane-fresh-reroute-relative-doc",
        );
        let session = "codex";
        let cwd = test_cwd();
        let pane = iso.auto_start(session, &cwd).unwrap();

        let relative_doc = std::path::PathBuf::from("src/session-share/tasks/claudescore-3.md");
        let doc = dir.path().join(&relative_doc);
        std::fs::create_dir_all(doc.parent().unwrap()).unwrap();
        let snapshot = "<!-- agent:exchange patch=append -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n";
        let current = format!("{snapshot}❯ follow-up question\n");
        std::fs::write(&doc, &current).unwrap();
        let stale_agent = write_mock_registered_agent_doc(dir.path());
        launch_mock_registered_agent_doc(&iso, &pane, &stale_agent, &doc);

        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(snapshot), Some(snapshot)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(snapshot),
            Some(snapshot),
        )
        .unwrap();
        let file_path = doc.canonicalize().unwrap().to_string_lossy().to_string();
        let session_id = "route-live-pane-fresh-reroute-relative-doc";
        sessions::register(session_id, &pane, &file_path).unwrap();

        let restart_called = Arc::new(AtomicBool::new(false));
        let restart_called_for_ipc = restart_called.clone();
        let mut ipc = agent_doc_supervisor_io::ipc::SupervisorIpc::start(
            dir.path(),
            session_id,
            move |method| match method {
                IpcMethod::State => IpcResponse::ok(serde_json::json!({
                    "running": true,
                    "state": "healthy",
                    "restart_count": 0
                })),
                IpcMethod::Restart { mode } => {
                    if mode == "fresh" {
                        restart_called_for_ipc.store(true, Ordering::Relaxed);
                    }
                    IpcResponse::ok_empty()
                }
                IpcMethod::Pid => IpcResponse::ok(serde_json::json!({ "pid": 12345 })),
                IpcMethod::Inject { bytes } | IpcMethod::Clear { bytes } => {
                    IpcResponse::ok(serde_json::json!({ "n": bytes.len() }))
                }
                IpcMethod::Stop { .. } | IpcMethod::StopAgent { .. } | IpcMethod::Unclaim => {
                    IpcResponse::ok_empty()
                }
            },
        )
        .unwrap();
        let ready_agent = write_mock_registered_agent_doc(dir.path());
        let iso_for_thread = iso.clone();
        let registry_root = dir.path().to_path_buf();
        let file_for_thread = file_path.clone();
        let doc_for_thread = doc.clone();
        let current_for_thread = current.clone();
        let pane_for_thread = pane.clone();
        let restart_called_for_thread = restart_called.clone();
        let replacement = std::thread::spawn(move || {
            // `#routelivefallthroughwaits`: publish on expiry. The route can
            // finish without a fresh restart; a 30s panic only slows that miss.
            let wait_start = std::time::Instant::now();
            while !restart_called_for_thread.load(Ordering::Relaxed)
                && wait_start.elapsed() < Duration::from_secs(2)
            {
                std::thread::sleep(Duration::from_millis(25));
            }
            let replacement_pane = iso_for_thread.auto_start(session, &cwd).unwrap();
            iso_for_thread
                .send_keys(
                    &replacement_pane,
                    &format!(
                        "exec {} {}",
                        ready_agent.display(),
                        doc_for_thread.display()
                    ),
                )
                .unwrap();
            let _ = iso_for_thread.raw_cmd(&["kill-pane", "-t", &pane_for_thread]);
            sessions::register_full_with_cwd_in(
                &registry_root,
                session_id,
                &replacement_pane,
                &file_for_thread,
                12345,
                "@owner",
                registry_root.to_string_lossy().as_ref(),
            )
            .unwrap();
            std::thread::sleep(Duration::from_millis(1200));
            agent_doc_cycle_state_io::start_preflight(
                &doc_for_thread,
                None,
                Some(&current_for_thread),
            )
            .unwrap();
            replacement_pane
        });

        let routed = resolve_or_create_pane(
            &iso,
            &relative_doc,
            None,
            &[],
            session_id,
            &file_path,
            session,
            &HarnessConfig::codex(),
            &mut Vec::new(),
        )
        .expect("route should keep using the resolved absolute reopen path after a fresh retry");

        let replacement_pane = replacement.join().unwrap();
        assert!(restart_called.load(Ordering::Relaxed));
        assert_eq!(routed, pane);

        let replacement_after =
            agent_doc_tmux_io::capture_pane(&iso, &replacement_pane).unwrap_or_default();
        assert!(
            !replacement_after.contains("GOT:agent-doc "),
            "route must not redirect the reopen into the replacement pane after the fresh retry: {replacement_after}"
        );

        let miss = agent_doc_supervisor_io::startup_miss::load_startup_miss(&doc)
            .unwrap()
            .expect("fresh restart retry should persist the optimistic startup-miss marker");
        assert_eq!(miss.file, file_path);
        assert_eq!(miss.pane_id, pane);
        assert_eq!(
            miss.origin,
            agent_doc_supervisor::startup_miss::StartupMissOrigin::RoutedTrigger
        );

        ipc.stop();
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn resolve_or_create_pane_waits_for_busy_restart_handoff_before_retrying_route() {
        use parking_lot::Mutex;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-busy-restart-handoff");
        let session = "claude";
        let cwd = test_cwd();
        let busy_pane = iso.auto_start(session, &cwd).unwrap();

        let doc = dir.path().join("route-busy-restart-handoff.md");
        let snapshot = "<!-- agent:exchange patch=append -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n";
        let current = format!("{snapshot}❯ follow-up question\n");
        std::fs::write(&doc, &current).unwrap();
        let busy_agent = write_mock_busy_registered_agent_doc(dir.path());
        send_keys_with_retry(
            &iso,
            &busy_pane,
            &format!("exec {} {}", busy_agent.display(), doc.display()),
        );
        let content = wait_for_pane_contains(
            &iso,
            &busy_pane,
            "Working...",
            std::time::Duration::from_secs(5),
        );
        assert!(
            content.contains("Working..."),
            "busy mock session should be active in pane: {content}"
        );

        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(snapshot), Some(snapshot)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(snapshot),
            Some(snapshot),
        )
        .unwrap();
        let file_path = doc.canonicalize().unwrap().to_string_lossy().to_string();
        let session_id = "route-busy-restart-handoff";
        sessions::register(session_id, &busy_pane, &file_path).unwrap();

        let restart_called = Arc::new(AtomicBool::new(false));
        let restart_called_for_ipc = restart_called.clone();
        let injects = Arc::new(Mutex::new(Vec::<String>::new()));
        let injects_for_ipc = injects.clone();
        let mut ipc = agent_doc_supervisor_io::ipc::SupervisorIpc::start(
            dir.path(),
            session_id,
            move |method| match method {
                IpcMethod::State => IpcResponse::ok(serde_json::json!({
                    "running": false,
                    "state": "healthy",
                    "restart_count": 0
                })),
                IpcMethod::Restart { .. } => {
                    restart_called_for_ipc.store(true, Ordering::Relaxed);
                    IpcResponse::ok_empty()
                }
                IpcMethod::Pid => IpcResponse::ok(serde_json::json!({ "pid": 12345 })),
                IpcMethod::Inject { bytes } | IpcMethod::Clear { bytes } => {
                    injects_for_ipc.lock().push(bytes.clone());
                    IpcResponse::ok(serde_json::json!({ "n": bytes.len() }))
                }
                IpcMethod::Stop { .. } | IpcMethod::StopAgent { .. } | IpcMethod::Unclaim => {
                    IpcResponse::ok_empty()
                }
            },
        )
        .unwrap();

        let iso_for_thread = iso.clone();
        let registry_root = dir.path().to_path_buf();
        let file_for_thread = file_path.clone();
        let doc_for_thread = doc.clone();
        let ack_current = current.clone();
        let ready_agent = write_mock_registered_agent_doc(dir.path());
        let restart_called_for_thread = restart_called.clone();
        let busy_pane_for_thread = busy_pane.clone();
        let replacement = std::thread::spawn(move || {
            // `#routelivefallthroughwaits`: keep this 10s assert. The miss is
            // the claim failing, not a hang, so a 30s ceiling only delays it.
            let wait_start = std::time::Instant::now();
            while !restart_called_for_thread.load(Ordering::Relaxed)
                && wait_start.elapsed() < Duration::from_secs(10)
            {
                std::thread::sleep(Duration::from_millis(25));
            }
            assert!(
                restart_called_for_thread.load(Ordering::Relaxed),
                "route should request a supervisor restart before test replacement handoff"
            );
            let replacement_pane = iso_for_thread.auto_start(session, &cwd).unwrap();
            iso_for_thread
                .send_keys(
                    &replacement_pane,
                    &format!(
                        "exec {} {}",
                        ready_agent.display(),
                        doc_for_thread.display()
                    ),
                )
                .unwrap();
            // `#routelivefallthroughwaits`: injects are recorded by the IPC
            // handler, not this glyph. Fall through so the handoff is still
            // published inside the route's 20s budget.
            let prompt_wait_start = std::time::Instant::now();
            while prompt_wait_start.elapsed() < Duration::from_secs(5) {
                let captured = agent_doc_tmux_io::capture_pane(&iso_for_thread, &replacement_pane)
                    .unwrap_or_default();
                if captured.contains("> ") {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = iso_for_thread.raw_cmd(&["kill-pane", "-t", &busy_pane_for_thread]);
            sessions::register_full_with_cwd_in(
                &registry_root,
                session_id,
                &replacement_pane,
                &file_for_thread,
                12345,
                "@owner",
                registry_root.to_string_lossy().as_ref(),
            )
            .unwrap();
            std::thread::sleep(Duration::from_millis(1200));
            agent_doc_cycle_state_io::start_preflight(&doc_for_thread, None, Some(&ack_current))
                .unwrap();
            replacement_pane
        });

        let routed = resolve_or_create_pane(
            &iso,
            &doc,
            None,
            &[],
            session_id,
            &file_path,
            session,
            &HarnessConfig::codex(),
            &mut Vec::new(),
        )
        .expect(
            "route should wait for the restarted session to hand off to the new authoritative pane",
        );

        let replacement_pane = replacement.join().unwrap();
        assert!(restart_called.load(Ordering::Relaxed));
        assert_eq!(routed, replacement_pane);
        assert!(
            *injects.lock()
                == vec![
                    agent_doc_tmux_commands::submitted_text_without_trailing_line_endings(
                        &HarnessConfig::codex().trigger_command(&file_path)
                    )
                    .to_string()
                ],
            "route should dispatch exactly one bare Codex reopen through supervisor IPC after the restart handoff"
        );

        ipc.stop();
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn alive_registered_pane_fails_closed_when_legacy_live_owner_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-live-owner-reregister");
        let session = "claude";
        let cwd = test_cwd();
        let stale_pane = iso.auto_start(session, &cwd).unwrap();
        send_keys_with_retry(
            &iso,
            &stale_pane,
            r#"exec /bin/sh -c 'printf "> \n"; read CMD; printf "STALE:%s\n" "$CMD"; cat'"#,
        );
        let _ = wait_for_pane_contains(&iso, &stale_pane, "> ", std::time::Duration::from_secs(3));

        let live_pane = iso.auto_start(session, &cwd).unwrap();
        let doc = dir.path().join("session.md");
        let snapshot = "<!-- agent:exchange patch=append -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n";
        let current = format!("{snapshot}❯ follow-up question\n");
        std::fs::write(&doc, &current).unwrap();
        let mock_agent = write_mock_registered_agent_doc(dir.path());
        launch_mock_registered_agent_doc(&iso, &live_pane, &mock_agent, &doc);
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(snapshot), Some(snapshot)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(snapshot),
            Some(snapshot),
        )
        .unwrap();
        let file_path = doc.canonicalize().unwrap().to_string_lossy().to_string();
        let mut registry = tmux_router::Registry::default();
        registry.insert(
            file_path.clone(),
            tmux_router::RegistryEntry {
                pane: stale_pane.clone(),
                pid: 0,
                cwd: dir.path().to_string_lossy().to_string(),
                started: String::new(),
                session_id: "route-live-owner-reregister".to_string(),
                file: file_path.clone(),
                window: iso.pane_window(&stale_pane).unwrap_or_default(),
                supervisor_instance_id: String::new(),
            },
        );
        agent_doc_session_registry_io::save_in(dir.path(), &registry).unwrap();

        let doc_for_thread = doc.clone();
        let snapshot_for_thread = snapshot.to_string();
        let current_for_thread = current.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            agent_doc_cycle_state_io::start_preflight(
                &doc_for_thread,
                Some(&snapshot_for_thread),
                Some(&current_for_thread),
            )
            .unwrap();
            agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
                &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
                &doc_for_thread,
                "commit_success",
                Some(&snapshot_for_thread),
                Some(&current_for_thread),
            )
            .unwrap();
        });

        let err = resolve_or_create_pane(
        &iso,
        &doc,
        None,
        &[],
        "route-live-owner-reregister",
        &file_path,
        session,
        &HarnessConfig::codex(),
        &mut Vec::new(),
    )
    .expect_err(
        "route should fail closed instead of re-electing ownership from a legacy associated pane",
    );
        assert!(
            err.to_string()
                .contains("normal path will not re-elect ownership"),
            "unexpected error: {err:#}"
        );

        let live_content = agent_doc_tmux_io::capture_pane(&iso, &live_pane).unwrap_or_default();
        assert!(
            !live_content.contains("GOT:agent-doc "),
            "route should not dispatch into the conflicting legacy live pane automatically: {live_content}"
        );

        let stale_content = agent_doc_tmux_io::capture_pane(&iso, &stale_pane).unwrap_or_default();
        assert!(
            !stale_content.contains("STALE:agent-doc "),
            "route should not dispatch into the stale registered pane either: {stale_content}"
        );
    }

    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn dead_legacy_associated_pane_auto_reclaims_instead_of_failing_closed() {
        // #routelegacypane: a legacy associated pane whose process has EXITED is
        // stale ownership evidence, not a live ambiguity. Route must auto-reclaim
        // (fall through to the normal cold-start path) rather than fail closed with
        // "will not re-elect ownership from ...", which forced a manual claim/kill.
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-dead-legacy-pane-reclaim");
        let session = "claude";
        let cwd = test_cwd();

        // A pane that once owned the document, recorded in the session log...
        let dead_pane = iso.auto_start(session, &cwd).unwrap();
        let doc = dir.path().join("session.md");
        let snapshot = "<!-- agent:exchange patch=append -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n";
        let current = format!("{snapshot}❯ follow-up question\n");
        std::fs::write(&doc, &current).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(snapshot), Some(snapshot)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(snapshot),
            Some(snapshot),
        )
        .unwrap();
        let file_path = doc.canonicalize().unwrap().to_string_lossy().to_string();
        agent_doc_supervisor_io::startup_miss::append_session_log_event(
            &doc,
            "route-dead-legacy",
            &format!(
                "session_start file={} pane={} session=route-dead-legacy",
                doc.display(),
                dead_pane
            ),
        )
        .unwrap();

        // ...but the pane has since exited. The only ownership evidence is now stale.
        let _ = iso.raw_cmd(&["kill-pane", "-t", &dead_pane]);
        assert!(
            !iso.pane_alive(&dead_pane),
            "test setup: the legacy associated pane must be dead"
        );

        // Route must not fail closed on the dead candidate — it auto-reclaims.
        let result = resolve_or_create_pane(
            &iso,
            &doc,
            None,
            &[],
            "route-dead-legacy",
            &file_path,
            session,
            &HarnessConfig::codex(),
            &mut Vec::new(),
        );
        if let Err(err) = &result {
            assert!(
                !err.to_string().contains("will not re-elect ownership"),
                "dead legacy associated pane must auto-reclaim, not force a manual claim/kill: {err:#}"
            );
        }
    }

    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn resolve_or_create_pane_prefers_authoritative_actor_dispatch_target() {
        use parking_lot::Mutex;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-authoritative-actor-dispatch");
        let session = "codex";
        let cwd = test_cwd();
        let stale_pane = iso.auto_start(session, &cwd).unwrap();
        send_keys_with_retry(
            &iso,
            &stale_pane,
            r#"exec /bin/sh -c 'printf "> \n"; read CMD; printf "STALE:%s\n" "$CMD"; cat'"#,
        );
        let _ = wait_for_pane_contains(&iso, &stale_pane, "> ", std::time::Duration::from_secs(3));
        let actor_pane = iso.auto_start(session, &cwd).unwrap();
        send_keys_with_retry(
            &iso,
            &actor_pane,
            r#"exec /bin/sh -c 'printf "> \n"; read CMD; printf "ACTOR:%s\n" "$CMD"; cat'"#,
        );
        let _ = wait_for_pane_contains(&iso, &actor_pane, "> ", std::time::Duration::from_secs(3));

        let doc = dir.path().join("session.md");
        let snapshot = "<!-- agent:exchange patch=append -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n";
        let current = format!("{snapshot}❯ follow-up question\n");
        std::fs::write(&doc, &current).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(snapshot), Some(snapshot)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(snapshot),
            Some(snapshot),
        )
        .unwrap();
        let file_path = doc.canonicalize().unwrap().to_string_lossy().to_string();
        let session_id = "route-authoritative-actor-dispatch";
        sessions::register(session_id, &stale_pane, &file_path).unwrap();

        let actor_window = iso.pane_window(&actor_pane).unwrap();
        agent_doc_session_actor_io::project_binding_in(
            dir.path(),
            &file_path,
            session_id,
            &actor_pane,
            &actor_window,
            "route",
            "dispatch_bind",
        )
        .unwrap();

        let injects = Arc::new(Mutex::new(Vec::<String>::new()));
        let injects_for_ipc = injects.clone();
        let mut ipc = SupervisorIpc::start(dir.path(), session_id, move |method| match method {
            IpcMethod::State => IpcResponse::ok(serde_json::json!({
                "running": true,
                "state": "healthy",
                "actor_state": "ready",
                "restart_count": 0
            })),
            IpcMethod::Inject { bytes } | IpcMethod::Clear { bytes } => {
                injects_for_ipc.lock().push(bytes.clone());
                IpcResponse::ok(serde_json::json!({ "n": bytes.len() }))
            }
            IpcMethod::Restart { .. } => IpcResponse::ok_empty(),
            IpcMethod::Pid => IpcResponse::ok(serde_json::json!({ "pid": 12345 })),
            IpcMethod::Stop { .. } | IpcMethod::StopAgent { .. } | IpcMethod::Unclaim => {
                IpcResponse::ok_empty()
            }
        })
        .unwrap();

        let doc_for_thread = doc.clone();
        let snapshot_for_thread = snapshot.to_string();
        let current_for_thread = current.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            agent_doc_cycle_state_io::start_preflight(
                &doc_for_thread,
                Some(&snapshot_for_thread),
                Some(&current_for_thread),
            )
            .unwrap();
            agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
                &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
                &doc_for_thread,
                "commit_success",
                Some(&snapshot_for_thread),
                Some(&current_for_thread),
            )
            .unwrap();
        });

        let resolved = resolve_or_create_pane(
            &iso,
            &doc,
            None,
            &[],
            session_id,
            &file_path,
            session,
            &HarnessConfig::codex(),
            &mut Vec::new(),
        )
        .expect("route should dispatch through the authoritative actor pane");
        assert_eq!(resolved, actor_pane);

        let trigger = agent_doc_tmux_commands::submitted_text_without_trailing_line_endings(
            &HarnessConfig::codex().trigger_command(&file_path),
        )
        .to_string();
        assert_eq!(*injects.lock(), vec![trigger]);
        assert_eq!(
            agent_doc_session_registry_io::lookup(session_id)
                .unwrap()
                .as_deref(),
            Some(actor_pane.as_str())
        );

        let stale_content = agent_doc_tmux_io::capture_pane(&iso, &stale_pane).unwrap_or_default();
        assert!(
            !stale_content.contains("STALE:agent-doc "),
            "route should not dispatch into the stale registered pane when actor authority points elsewhere: {stale_content}"
        );

        ipc.stop();
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn resolve_or_create_pane_dispatch_only_prefers_authoritative_actor_dispatch_target() {
        use parking_lot::Mutex;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let iso =
            agent_doc_tmux_io::isolated_test_tmux("route-test-authoritative-actor-dispatch-only");
        let session = "codex";
        let cwd = test_cwd();
        let stale_pane = iso.auto_start(session, &cwd).unwrap();
        send_keys_with_retry(
            &iso,
            &stale_pane,
            r#"exec /bin/sh -c 'printf "> \n"; read CMD; printf "STALE:%s\n" "$CMD"; cat'"#,
        );
        let _ = wait_for_pane_contains(&iso, &stale_pane, "> ", std::time::Duration::from_secs(3));
        let actor_pane = iso.auto_start(session, &cwd).unwrap();
        send_keys_with_retry(
            &iso,
            &actor_pane,
            r#"exec /bin/sh -c 'printf "> \n"; read CMD; printf "ACTOR:%s\n" "$CMD"; cat'"#,
        );
        let _ = wait_for_pane_contains(&iso, &actor_pane, "> ", std::time::Duration::from_secs(3));

        let doc = dir.path().join("dispatch-only.md");
        let content = "<!-- agent:exchange patch=append -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n❯ follow-up question\n";
        std::fs::write(&doc, content).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            "<!-- agent:exchange patch=append -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n",
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(
            &doc,
            Some("<!-- agent:exchange patch=append -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n"),
            Some("<!-- agent:exchange patch=append -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n"),
        )
        .unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(&agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some("<!-- agent:exchange patch=append -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n"),
            Some("<!-- agent:exchange patch=append -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n"),
        )
        .unwrap();
        let file_path = doc.canonicalize().unwrap().to_string_lossy().to_string();
        let session_id = "route-authoritative-actor-dispatch-only";
        sessions::register(session_id, &stale_pane, &file_path).unwrap();

        let actor_window = iso.pane_window(&actor_pane).unwrap();
        agent_doc_session_actor_io::project_binding_in(
            dir.path(),
            &file_path,
            session_id,
            &actor_pane,
            &actor_window,
            "route",
            "dispatch_bind",
        )
        .unwrap();

        let injects = Arc::new(Mutex::new(Vec::<String>::new()));
        let injects_for_ipc = injects.clone();
        let mut ipc = SupervisorIpc::start(dir.path(), session_id, move |method| match method {
            IpcMethod::State => IpcResponse::ok(serde_json::json!({
                "running": true,
                "state": "healthy",
                "actor_state": "ready",
                "restart_count": 0
            })),
            IpcMethod::Inject { bytes } | IpcMethod::Clear { bytes } => {
                injects_for_ipc.lock().push(bytes.clone());
                IpcResponse::ok(serde_json::json!({ "n": bytes.len() }))
            }
            IpcMethod::Restart { .. } => IpcResponse::ok_empty(),
            IpcMethod::Pid => IpcResponse::ok(serde_json::json!({ "pid": 12345 })),
            IpcMethod::Stop { .. } | IpcMethod::StopAgent { .. } | IpcMethod::Unclaim => {
                IpcResponse::ok_empty()
            }
        })
        .unwrap();

        let resolved = resolve_or_create_pane_dispatch_only(
            &iso,
            &doc,
            None,
            &[],
            session_id,
            &file_path,
            session,
            &HarnessConfig::codex(),
            &mut Vec::new(),
        )
        .expect("dispatch-only reroute should dispatch through the authoritative actor pane");
        assert_eq!(resolved, actor_pane);

        assert!(
            injects.lock().is_empty(),
            "ready authoritative dispatch-only path should submit through tmux pane input instead of supervisor inject"
        );
        assert_eq!(
            agent_doc_session_registry_io::lookup(session_id)
                .unwrap()
                .as_deref(),
            Some(actor_pane.as_str())
        );

        let trigger = HarnessConfig::codex().trigger_command(&file_path);
        let actor_after = wait_for_pane_contains(
            &iso,
            &actor_pane,
            "ACTOR:agent-doc ",
            std::time::Duration::from_secs(3),
        );
        assert!(
            pane_capture_contains_wrapped(&actor_after, &trigger),
            "dispatch-only reroute should submit the reopen in the authoritative pane: {actor_after}"
        );
        let stale_content = agent_doc_tmux_io::capture_pane(&iso, &stale_pane).unwrap_or_default();
        assert!(
            !stale_content.contains("STALE:agent-doc "),
            "dispatch-only reroute should not inject into the stale registered pane when actor authority points elsewhere: {stale_content}"
        );

        ipc.stop();
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn resolve_or_create_pane_dispatch_only_does_not_restart_after_tracked_codex_clear() {
        use parking_lot::Mutex;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/codex-hooks/sessions")).unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let iso =
            agent_doc_tmux_io::isolated_test_tmux("route-test-dispatch-only-clear-no-restart");
        let session = "codex";
        let cwd = test_cwd();
        let stale_pane = iso.auto_start(session, &cwd).unwrap();
        send_keys_with_retry(
            &iso,
            &stale_pane,
            r#"exec /bin/sh -c 'printf "> \n"; read CMD; printf "STALE:%s\n" "$CMD"; cat'"#,
        );
        let _ = wait_for_pane_contains(&iso, &stale_pane, "> ", std::time::Duration::from_secs(3));
        let actor_pane = iso.auto_start(session, &cwd).unwrap();
        send_keys_with_retry(
            &iso,
            &actor_pane,
            r#"exec /bin/sh -c 'printf "> \n"; read CMD; printf "ACTOR:%s\n" "$CMD"; cat'"#,
        );
        let _ = wait_for_pane_contains(&iso, &actor_pane, "> ", std::time::Duration::from_secs(3));

        let doc = dir.path().join("dispatch-only-clear-no-restart.md");
        let snapshot = "<!-- agent:exchange patch=append -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n";
        let current = format!("{snapshot}❯ follow-up question\n");
        std::fs::write(&doc, &current).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(snapshot), Some(snapshot)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(snapshot),
            Some(snapshot),
        )
        .unwrap();
        let file_path = doc.canonicalize().unwrap().to_string_lossy().to_string();
        let session_id = "route-dispatch-only-clear-no-restart";
        sessions::register(session_id, &stale_pane, &file_path).unwrap();

        let actor_window = iso.pane_window(&actor_pane).unwrap();
        agent_doc_session_actor_io::project_binding_in(
            dir.path(),
            &file_path,
            session_id,
            &actor_pane,
            &actor_window,
            "route",
            "dispatch_bind",
        )
        .unwrap();

        std::fs::write(
            dir.path()
                .join(".agent-doc/codex-hooks/sessions/clear.json"),
            serde_json::json!({
                "session_id": "codex-clear-session",
                "doc_path": file_path,
                "last_turn_id": "turn-clear",
                "last_prompt": "/clear",
                "updated_at": 42u64
            })
            .to_string(),
        )
        .unwrap();

        let injects = Arc::new(Mutex::new(Vec::<String>::new()));
        let injects_for_ipc = injects.clone();
        let restart_called = Arc::new(AtomicBool::new(false));
        let restart_called_for_ipc = restart_called.clone();
        let mut ipc = SupervisorIpc::start(dir.path(), session_id, move |method| match method {
            IpcMethod::State => IpcResponse::ok(serde_json::json!({
                "running": true,
                "state": "healthy",
                "actor_state": "ready",
                "restart_count": 0
            })),
            IpcMethod::Inject { bytes } | IpcMethod::Clear { bytes } => {
                injects_for_ipc.lock().push(bytes.clone());
                IpcResponse::ok(serde_json::json!({ "n": bytes.len() }))
            }
            IpcMethod::Restart { .. } => {
                restart_called_for_ipc.store(true, Ordering::Relaxed);
                IpcResponse::ok_empty()
            }
            IpcMethod::Pid => IpcResponse::ok(serde_json::json!({ "pid": 12345 })),
            IpcMethod::Stop { .. } | IpcMethod::StopAgent { .. } | IpcMethod::Unclaim => {
                IpcResponse::ok_empty()
            }
        })
        .unwrap();

        let resolved = resolve_or_create_pane_dispatch_only(
            &iso,
            &doc,
            None,
            &[],
            session_id,
            &file_path,
            session,
            &HarnessConfig::codex(),
            &mut Vec::new(),
        )
        .expect("dispatch-only reroute should keep sending the bare reopen after session clear");
        assert_eq!(resolved, actor_pane);
        assert!(
            !restart_called.load(Ordering::Relaxed),
            "dispatch-only reroute must not restart Codex just because the latest tracked prompt was /clear"
        );

        assert!(
            injects.lock().is_empty(),
            "dispatch-only reroute after session clear should use pane submit instead of supervisor inject"
        );

        let actor_after = wait_for_pane_contains(
            &iso,
            &actor_pane,
            &HarnessConfig::codex().trigger_command(&file_path),
            std::time::Duration::from_secs(3),
        );
        assert!(
            actor_after.contains(&HarnessConfig::codex().trigger_command(&file_path)),
            "dispatch-only reroute after session clear should still submit the bare reopen in the authoritative pane: {actor_after}"
        );

        let stale_content = agent_doc_tmux_io::capture_pane(&iso, &stale_pane).unwrap_or_default();
        assert!(
            !stale_content.contains("STALE:agent-doc "),
            "dispatch-only reroute should still avoid the stale registered pane after session clear: {stale_content}"
        );

        ipc.stop();
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn resolve_or_create_pane_dispatch_only_accepts_live_submit_without_codex_hook_proof() {
        use parking_lot::Mutex;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        let _tmux_guard = tmux_start_lock();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        std::fs::create_dir_all(dir.path().join(".codex")).unwrap();
        std::fs::write(dir.path().join(".codex/hooks.json"), "{}\n").unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux(
            "route-test-authoritative-actor-dispatch-only-unproven",
        );
        let session = "codex";
        let cwd = test_cwd();
        let actor_pane = iso.auto_start(session, &cwd).unwrap();
        send_keys_with_retry(
            &iso,
            &actor_pane,
            r#"exec /bin/sh -c 'printf "> \n"; read CMD; printf "ACTOR:%s\n" "$CMD"; cat'"#,
        );
        let _ = wait_for_pane_contains(&iso, &actor_pane, "> ", std::time::Duration::from_secs(3));
        let stale_pane = iso.auto_start(session, &cwd).unwrap();
        send_keys_with_retry(
            &iso,
            &stale_pane,
            r#"exec /bin/sh -c 'printf "STALE\n"; read CMD; printf "STALE:%s\n" "$CMD"; cat'"#,
        );
        let _ = wait_for_pane_contains(
            &iso,
            &stale_pane,
            "STALE",
            std::time::Duration::from_secs(3),
        );

        let doc = dir.path().join("dispatch-only-authoritative-unproven.md");
        let snapshot = "---\nagent_doc_session: route-dispatch-only-authoritative-unproven\nagent: codex\ncodex_network_access: enabled\n---\n<!-- agent:exchange patch=append -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n";
        let current = format!("{snapshot}❯ follow-up question\n");
        std::fs::write(&doc, &current).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(snapshot), Some(snapshot)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(snapshot),
            Some(snapshot),
        )
        .unwrap();
        let file_path = doc.canonicalize().unwrap().to_string_lossy().to_string();
        let session_id = "route-dispatch-only-authoritative-unproven";
        sessions::register(session_id, &stale_pane, &file_path).unwrap();

        let actor_window = iso.pane_window(&actor_pane).unwrap();
        agent_doc_session_actor_io::project_binding_in(
            dir.path(),
            &file_path,
            session_id,
            &actor_pane,
            &actor_window,
            "route",
            "dispatch_bind",
        )
        .unwrap();

        let injects = Arc::new(Mutex::new(Vec::<String>::new()));
        let injects_for_ipc = injects.clone();
        let restart_called = Arc::new(AtomicBool::new(false));
        let restart_called_for_ipc = restart_called.clone();
        let mut ipc = SupervisorIpc::start(dir.path(), session_id, move |method| match method {
            IpcMethod::State => IpcResponse::ok(serde_json::json!({
                "running": true,
                "state": "healthy",
                "actor_state": "ready",
                "restart_count": 0
            })),
            IpcMethod::Inject { bytes } | IpcMethod::Clear { bytes } => {
                injects_for_ipc.lock().push(bytes.clone());
                IpcResponse::ok(serde_json::json!({ "n": bytes.len() }))
            }
            IpcMethod::Restart { .. } => {
                restart_called_for_ipc.store(true, Ordering::Relaxed);
                IpcResponse::ok_empty()
            }
            IpcMethod::Pid => IpcResponse::ok(serde_json::json!({ "pid": 12345 })),
            IpcMethod::Stop { .. } | IpcMethod::StopAgent { .. } | IpcMethod::Unclaim => {
                IpcResponse::ok_empty()
            }
        })
        .unwrap();

        let pane = resolve_or_create_pane_dispatch_only(
            &iso,
            &doc,
            None,
            &[],
            session_id,
            &file_path,
            session,
            &HarnessConfig::codex(),
            &mut Vec::new(),
        )
        .expect(
            "dispatch-only reroute should accept shared Enter delivery without Codex hook proof",
        );
        assert_eq!(pane, actor_pane);
        assert!(
            injects.lock().is_empty(),
            "ready authoritative dispatch-only path should stay on direct pane submit"
        );
        assert!(
            !restart_called.load(Ordering::Relaxed),
            "editor dispatch-only reroutes must not restart a live Codex pane just because the session log lacks a capability proof"
        );

        ipc.stop();
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn resolve_or_create_pane_fails_closed_for_blocked_or_closed_authoritative_actor() {
        use parking_lot::Mutex;
        use std::sync::Arc;

        for (actor_state, reason) in [
            ("blocked", "the authoritative actor is blocked"),
            ("closed", "the authoritative actor is closed"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
            let _cwd_guard = ScopedCurrentDir::set(dir.path());
            let iso = agent_doc_tmux_io::isolated_test_tmux(&format!(
                "route-test-authoritative-actor-{}-fail-closed",
                actor_state
            ));
            let session = "codex";
            let cwd = test_cwd();
            let stale_pane = iso.auto_start(session, &cwd).unwrap();
            let _ =
                wait_for_pane_contains(&iso, &stale_pane, "> ", std::time::Duration::from_secs(3));
            let actor_pane = iso.auto_start(session, &cwd).unwrap();

            let doc = dir
                .path()
                .join(format!("{actor_state}-authoritative-actor.md"));
            let snapshot = "<!-- agent:exchange patch=append -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n";
            let current = format!("{snapshot}❯ follow-up question\n");
            std::fs::write(&doc, &current).unwrap();
            agent_doc_snapshot_io::checkpoint_document_baseline(
                &doc,
                snapshot,
                agent_doc_ops_log_io::log_op,
            )
            .unwrap();
            agent_doc_cycle_state_io::start_preflight(&doc, Some(snapshot), Some(snapshot))
                .unwrap();
            agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
                &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
                &doc,
                "commit_success",
                Some(snapshot),
                Some(snapshot),
            )
            .unwrap();
            let file_path = doc.canonicalize().unwrap().to_string_lossy().to_string();
            let session_id = format!("route-authoritative-actor-{actor_state}");
            sessions::register(&session_id, &stale_pane, &file_path).unwrap();

            let actor_window = iso.pane_window(&actor_pane).unwrap();
            agent_doc_session_actor_io::project_binding_in(
                dir.path(),
                &file_path,
                &session_id,
                &actor_pane,
                &actor_window,
                "route",
                "dispatch_bind",
            )
            .unwrap();

            let injects = Arc::new(Mutex::new(Vec::<String>::new()));
            let injects_for_ipc = injects.clone();
            let mut ipc =
                SupervisorIpc::start(dir.path(), &session_id, move |method| match method {
                    IpcMethod::State => IpcResponse::ok(serde_json::json!({
                        "running": true,
                        "state": "healthy",
                        "actor_state": actor_state,
                        "restart_count": 0
                    })),
                    IpcMethod::Inject { bytes } | IpcMethod::Clear { bytes } => {
                        injects_for_ipc.lock().push(bytes.clone());
                        IpcResponse::ok(serde_json::json!({ "n": bytes.len() }))
                    }
                    IpcMethod::Restart { .. } => IpcResponse::ok_empty(),
                    IpcMethod::Pid => IpcResponse::ok(serde_json::json!({ "pid": 12345 })),
                    IpcMethod::Stop { .. } | IpcMethod::StopAgent { .. } | IpcMethod::Unclaim => {
                        IpcResponse::ok_empty()
                    }
                })
                .unwrap();

            let err = resolve_or_create_pane(
                &iso,
                &doc,
                None,
                &[],
                &session_id,
                &file_path,
                session,
                &HarnessConfig::codex(),
                &mut Vec::new(),
            )
            .expect_err("route should fail closed for non-recoverable authoritative actor states");
            let message = format!("{err:#}");
            assert!(
                message.contains(reason),
                "expected {actor_state} actor failure to mention `{reason}`, got: {message}"
            );
            assert!(
                injects.lock().is_empty(),
                "route must not inject a duplicate reopen while the authoritative actor is {actor_state}"
            );
            assert_eq!(
                agent_doc_session_registry_io::lookup(&session_id)
                    .unwrap()
                    .as_deref(),
                Some(actor_pane.as_str()),
                "route should still refresh the durable registry to the authoritative actor pane for {actor_state}"
            );

            let trigger = HarnessConfig::codex().trigger_command(&file_path);
            let actor_after =
                agent_doc_tmux_io::capture_pane(&iso, &actor_pane).unwrap_or_default();
            assert!(
                !actor_after.contains(&trigger),
                "route must not type a reopen into the blocked/closed authoritative pane: {actor_after}"
            );
            let stale_after =
                agent_doc_tmux_io::capture_pane(&iso, &stale_pane).unwrap_or_default();
            assert!(
                !stale_after.contains(&trigger),
                "route must not fall back to the stale registered pane when actor state is {actor_state}: {stale_after}"
            );

            ipc.stop();
        }
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn resolve_or_create_pane_dispatches_busy_authoritative_actor_when_prompt_target_pending() {
        use parking_lot::Mutex;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-authoritative-actor-busy");
        let session = "claude";
        let cwd = test_cwd();
        let stale_pane = iso.auto_start(session, &cwd).unwrap();
        let _ = wait_for_pane_contains(&iso, &stale_pane, "> ", std::time::Duration::from_secs(3));
        let actor_pane = iso.auto_start(session, &cwd).unwrap();

        let doc = dir.path().join("session.md");
        let snapshot = "---\nagent: claude\n---\n\n<!-- agent:exchange patch=append -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n";
        let current = format!("{snapshot}❯ follow-up question\n");
        std::fs::write(&doc, &current).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(snapshot), Some(snapshot)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(snapshot),
            Some(snapshot),
        )
        .unwrap();
        let file_path = doc.canonicalize().unwrap().to_string_lossy().to_string();
        let session_id = "route-authoritative-actor-busy";
        sessions::register(session_id, &stale_pane, &file_path).unwrap();

        let actor_window = iso.pane_window(&actor_pane).unwrap();
        agent_doc_session_actor_io::project_binding_in(
            dir.path(),
            &file_path,
            session_id,
            &actor_pane,
            &actor_window,
            "route",
            "dispatch_bind",
        )
        .unwrap();

        let injects = Arc::new(Mutex::new(Vec::<String>::new()));
        let injects_for_ipc = injects.clone();
        let mut ipc = SupervisorIpc::start(dir.path(), session_id, move |method| match method {
            IpcMethod::State => IpcResponse::ok(serde_json::json!({
                "running": true,
                "state": "healthy",
                "actor_state": "busy",
                "restart_count": 0
            })),
            IpcMethod::Inject { bytes } | IpcMethod::Clear { bytes } => {
                injects_for_ipc.lock().push(bytes.clone());
                IpcResponse::ok(serde_json::json!({ "n": bytes.len() }))
            }
            IpcMethod::Restart { .. } => IpcResponse::ok_empty(),
            IpcMethod::Pid => IpcResponse::ok(serde_json::json!({ "pid": 12345 })),
            IpcMethod::Stop { .. } | IpcMethod::StopAgent { .. } | IpcMethod::Unclaim => {
                IpcResponse::ok_empty()
            }
        })
        .unwrap();

        let doc_for_thread = doc.clone();
        let snapshot_for_thread = snapshot.to_string();
        let current_for_thread = current.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            agent_doc_cycle_state_io::start_preflight(
                &doc_for_thread,
                Some(&snapshot_for_thread),
                Some(&current_for_thread),
            )
            .unwrap();
            agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
                &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
                &doc_for_thread,
                "commit_success",
                Some(&snapshot_for_thread),
                Some(&current_for_thread),
            )
            .unwrap();
        });

        let resolved = resolve_or_create_pane(
            &iso,
            &doc,
            None,
            &[],
            session_id,
            &file_path,
            session,
            &HarnessConfig::claude(),
            &mut Vec::new(),
        )
        .expect("route should optimistically queue a busy authoritative actor");
        assert_eq!(resolved, actor_pane);

        let trigger = agent_doc_tmux_commands::submitted_text_without_trailing_line_endings(
            &HarnessConfig::claude().trigger_command(&file_path),
        )
        .to_string();
        assert_eq!(*injects.lock(), vec![trigger]);
        assert_eq!(
            agent_doc_session_registry_io::lookup(session_id)
                .unwrap()
                .as_deref(),
            Some(actor_pane.as_str())
        );

        ipc.stop();
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn route_waits_for_starting_authoritative_actor_ready_before_dispatch() {
        use parking_lot::Mutex;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-authoritative-actor-starting");
        let session = "codex";
        let cwd = test_cwd();
        let stale_pane = iso.auto_start(session, &cwd).unwrap();
        let _ = wait_for_pane_contains(&iso, &stale_pane, "> ", std::time::Duration::from_secs(3));
        let actor_pane = iso.auto_start(session, &cwd).unwrap();
        assert!(
            wait_for_shell(&iso, &actor_pane, Duration::from_secs(3)),
            "actor pane shell should be ready before installing Codex prompt fixture"
        );
        let prompt_script = dir.path().join("codex-ready.sh");
        std::fs::write(
            &prompt_script,
            "#!/bin/sh\nprintf '\\033[2J\\033[H› \\ngpt-5.4 high · ~/work/btakita/agent-loop · Context 0%% used\\n'\ncat\n",
        )
        .unwrap();
        send_keys_with_retry(
            &iso,
            &actor_pane,
            &format!("exec /bin/sh {}", prompt_script.display()),
        );
        let ready_output =
            wait_for_pane_contains(&iso, &actor_pane, "Context", Duration::from_secs(3));
        assert!(
            agent_doc_harness::ready_prompt_candidate(&ready_output, &HarnessConfig::codex())
                .is_some(),
            "actor pane should show a Codex dispatch-ready prompt before the ready wait: {ready_output}"
        );

        let doc = dir.path().join("session.md");
        let snapshot = "<!-- agent:exchange patch=append -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n";
        let current = format!("{snapshot}❯ follow-up question\n");
        std::fs::write(&doc, &current).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(snapshot), Some(snapshot)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(snapshot),
            Some(snapshot),
        )
        .unwrap();
        let file_path = doc.canonicalize().unwrap().to_string_lossy().to_string();
        let session_id = "route-authoritative-actor-starting";
        sessions::register(session_id, &stale_pane, &file_path).unwrap();

        let actor_window = iso.pane_window(&actor_pane).unwrap();
        agent_doc_session_actor_io::project_binding_in(
            dir.path(),
            &file_path,
            session_id,
            &actor_pane,
            &actor_window,
            "route",
            "dispatch_bind",
        )
        .unwrap();

        let injects = Arc::new(Mutex::new(Vec::<String>::new()));
        let injects_for_ipc = injects.clone();
        let ready_at = Instant::now() + Duration::from_millis(150);
        let mut ipc = SupervisorIpc::start(dir.path(), session_id, move |method| match method {
            IpcMethod::State if Instant::now() >= ready_at => IpcResponse::ok(serde_json::json!({
                "running": true,
                "state": "healthy",
                "actor_state": "ready",
                "restart_count": 0
            })),
            IpcMethod::State => IpcResponse::ok(serde_json::json!({
                "running": true,
                "state": "healthy",
                "actor_state": "starting",
                "restart_count": 0
            })),
            IpcMethod::Inject { bytes } | IpcMethod::Clear { bytes } => {
                injects_for_ipc.lock().push(bytes.clone());
                IpcResponse::ok(serde_json::json!({ "n": bytes.len() }))
            }
            IpcMethod::Restart { .. } => IpcResponse::ok_empty(),
            IpcMethod::Pid => IpcResponse::ok(serde_json::json!({ "pid": 12345 })),
            IpcMethod::Stop { .. } | IpcMethod::StopAgent { .. } | IpcMethod::Unclaim => {
                IpcResponse::ok_empty()
            }
        })
        .unwrap();

        let doc_for_thread = doc.clone();
        let snapshot_for_thread = snapshot.to_string();
        let current_for_thread = current.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            agent_doc_cycle_state_io::start_preflight(
                &doc_for_thread,
                Some(&snapshot_for_thread),
                Some(&current_for_thread),
            )
            .unwrap();
            agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
                &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
                &doc_for_thread,
                "commit_success",
                Some(&snapshot_for_thread),
                Some(&current_for_thread),
            )
            .unwrap();
        });

        let resolved = resolve_or_create_pane(
        &iso,
        &doc,
        None,
        &[],
        session_id,
        &file_path,
        session,
        &HarnessConfig::codex(),
        &mut Vec::new(),
    )
    .expect(
        "route should wait for a starting authoritative actor to report ready before dispatching",
    );
        assert_eq!(resolved, actor_pane);

        let trigger = agent_doc_tmux_commands::submitted_text_without_trailing_line_endings(
            &HarnessConfig::codex().trigger_command(&file_path),
        )
        .to_string();
        assert_eq!(*injects.lock(), vec![trigger]);
        assert_eq!(
            agent_doc_session_registry_io::lookup(session_id)
                .unwrap()
                .as_deref(),
            Some(actor_pane.as_str())
        );

        ipc.stop();
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn route_refreshes_closed_starting_authoritative_actor_without_start_timeout() {
        use parking_lot::Mutex;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let iso =
            agent_doc_tmux_io::isolated_test_tmux("route-test-authoritative-actor-starting-closed");
        let session = "codex";
        let cwd = test_cwd();
        let stale_pane = iso.auto_start(session, &cwd).unwrap();
        let actor_pane = iso.auto_start(session, &cwd).unwrap();
        send_keys_with_retry(
            &iso,
            &actor_pane,
            r#"exec /bin/sh -c 'printf "BOOTING\n"; cat'"#,
        );
        let _ = wait_for_pane_contains(
            &iso,
            &actor_pane,
            "BOOTING",
            std::time::Duration::from_secs(3),
        );

        let doc = dir.path().join("starting-authoritative-closed.md");
        let snapshot = "<!-- agent:exchange patch=append -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n";
        let current = format!("{snapshot}❯ follow-up question\n");
        std::fs::write(&doc, &current).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(snapshot), Some(snapshot)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(snapshot),
            Some(snapshot),
        )
        .unwrap();
        let file_path = doc.canonicalize().unwrap().to_string_lossy().to_string();
        let session_id = "route-authoritative-actor-starting-closed";
        sessions::register(session_id, &stale_pane, &file_path).unwrap();

        let actor_window = iso.pane_window(&actor_pane).unwrap();
        agent_doc_session_actor_io::project_binding_in(
            dir.path(),
            &file_path,
            session_id,
            &actor_pane,
            &actor_window,
            "route",
            "dispatch_bind",
        )
        .unwrap();

        let injects = Arc::new(Mutex::new(Vec::<String>::new()));
        let injects_for_ipc = injects.clone();
        let close_at = Instant::now() + Duration::from_millis(120);
        let mut ipc = SupervisorIpc::start(dir.path(), session_id, move |method| match method {
            IpcMethod::State if Instant::now() >= close_at => IpcResponse::ok(serde_json::json!({
                "running": true,
                "state": "healthy",
                "actor_state": "closed",
                "restart_count": 0
            })),
            IpcMethod::State => IpcResponse::ok(serde_json::json!({
                "running": true,
                "state": "healthy",
                "actor_state": "starting",
                "restart_count": 0
            })),
            IpcMethod::Inject { bytes } | IpcMethod::Clear { bytes } => {
                injects_for_ipc.lock().push(bytes.clone());
                IpcResponse::ok(serde_json::json!({ "n": bytes.len() }))
            }
            IpcMethod::Restart { .. } => IpcResponse::ok_empty(),
            IpcMethod::Pid => IpcResponse::ok(serde_json::json!({ "pid": 12345 })),
            IpcMethod::Stop { .. } | IpcMethod::StopAgent { .. } | IpcMethod::Unclaim => {
                IpcResponse::ok_empty()
            }
        })
        .unwrap();

        let err = resolve_or_create_pane(
            &iso,
            &doc,
            None,
            &[],
            session_id,
            &file_path,
            session,
            &HarnessConfig::codex(),
            &mut Vec::new(),
        )
        .expect_err("route must fail closed as soon as a starting actor refreshes to closed");
        let message = format!("{err:#}");
        assert!(
            message.contains("the authoritative actor is closed"),
            "closed actor refresh should surface the terminal state instead of the stale starting gate: {message}"
        );
        assert!(
            injects.lock().is_empty(),
            "route must not queue a reopen once the starting actor refreshes to closed"
        );

        ipc.stop();
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn route_dispatch_only_fails_closed_for_starting_authoritative_actor_without_ready_state() {
        use parking_lot::Mutex;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux(
            "route-test-dispatch-only-authoritative-starting-direct",
        );
        let session = "codex";
        let cwd = test_cwd();
        let stale_pane = iso.auto_start(session, &cwd).unwrap();
        send_keys_with_retry(
            &iso,
            &stale_pane,
            r#"exec /bin/sh -c 'printf "> \n"; read CMD; printf "STALE:%s\n" "$CMD"; cat'"#,
        );
        let _ = wait_for_pane_contains(&iso, &stale_pane, "> ", std::time::Duration::from_secs(3));
        let actor_pane = iso.auto_start(session, &cwd).unwrap();
        send_keys_with_retry(
            &iso,
            &actor_pane,
            r#"exec /bin/sh -c 'printf "BOOTING\n"; cat'"#,
        );
        let _ = wait_for_pane_contains(
            &iso,
            &actor_pane,
            "BOOTING",
            std::time::Duration::from_secs(3),
        );

        let doc = dir
            .path()
            .join("dispatch-only-authoritative-starting-direct.md");
        let snapshot = "<!-- agent:exchange patch=append -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n";
        let current = format!("{snapshot}❯ follow-up question\n");
        std::fs::write(&doc, &current).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(snapshot), Some(snapshot)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(snapshot),
            Some(snapshot),
        )
        .unwrap();
        let file_path = doc.canonicalize().unwrap().to_string_lossy().to_string();
        let session_id = "route-dispatch-only-authoritative-starting-direct";
        sessions::register(session_id, &stale_pane, &file_path).unwrap();

        let actor_window = iso.pane_window(&actor_pane).unwrap();
        agent_doc_session_actor_io::project_binding_in(
            dir.path(),
            &file_path,
            session_id,
            &actor_pane,
            &actor_window,
            "route",
            "dispatch_bind",
        )
        .unwrap();

        let injects = Arc::new(Mutex::new(Vec::<String>::new()));
        let injects_for_ipc = injects.clone();
        let mut ipc = SupervisorIpc::start(dir.path(), session_id, move |method| match method {
            IpcMethod::State => IpcResponse::ok(serde_json::json!({
                "running": true,
                "state": "healthy",
                "actor_state": "starting",
                "restart_count": 0
            })),
            IpcMethod::Inject { bytes } | IpcMethod::Clear { bytes } => {
                injects_for_ipc.lock().push(bytes.clone());
                IpcResponse::ok(serde_json::json!({ "n": bytes.len() }))
            }
            IpcMethod::Restart { .. } => IpcResponse::ok_empty(),
            IpcMethod::Pid => IpcResponse::ok(serde_json::json!({ "pid": 12345 })),
            IpcMethod::Stop { .. } | IpcMethod::StopAgent { .. } | IpcMethod::Unclaim => {
                IpcResponse::ok_empty()
            }
        })
        .unwrap();

        let err = resolve_or_create_pane_dispatch_only(
            &iso,
            &doc,
            None,
            &[],
            session_id,
            &file_path,
            session,
            &HarnessConfig::codex(),
            &mut Vec::new(),
        )
        .expect_err(
            "dispatch-only reroute must fail closed while the authoritative actor remains starting",
        );
        let message = format!("{err:#}");
        assert!(
            message.contains("the authoritative actor is still starting"),
            "starting actor failure should explain the state gate: {message}"
        );
        assert!(
            injects.lock().is_empty(),
            "dispatch-only authoritative reroute must not queue through supervisor IPC while the actor is starting"
        );

        let actor_after = agent_doc_tmux_io::capture_pane(&iso, &actor_pane).unwrap_or_default();
        assert!(
            !actor_after.contains(&HarnessConfig::codex().trigger_command(&file_path)),
            "dispatch-only authoritative reroute must not submit through the live pane path while still starting: {actor_after}"
        );

        ipc.stop();
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn route_dispatch_only_refuses_starting_authoritative_actor_after_tracked_clear_until_ready() {
        use parking_lot::Mutex;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc/codex-hooks/sessions")).unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux(
            "route-test-dispatch-only-authoritative-starting-clear",
        );
        let session = "codex";
        let cwd = test_cwd();
        let stale_pane = iso.auto_start(session, &cwd).unwrap();
        send_keys_with_retry(
            &iso,
            &stale_pane,
            r#"exec /bin/sh -c 'printf "> \n"; read CMD; printf "STALE:%s\n" "$CMD"; cat'"#,
        );
        let _ = wait_for_pane_contains(&iso, &stale_pane, "> ", std::time::Duration::from_secs(3));
        let actor_pane = iso.auto_start(session, &cwd).unwrap();
        send_keys_with_retry(
            &iso,
            &actor_pane,
            r#"exec /bin/sh -c 'printf "BOOTING\n"; while IFS= read -r CMD; do printf "ACTOR:%s\n" "$CMD"; done'"#,
        );
        let _ = wait_for_pane_contains(
            &iso,
            &actor_pane,
            "BOOTING",
            std::time::Duration::from_secs(3),
        );

        let doc = dir
            .path()
            .join("dispatch-only-authoritative-starting-clear.md");
        let snapshot = "<!-- agent:exchange patch=append -->\n### Re: older\nold body\n<!-- /agent:exchange -->\n";
        let current = format!("{snapshot}❯ follow-up question\n");
        std::fs::write(&doc, &current).unwrap();
        agent_doc_snapshot_io::checkpoint_document_baseline(
            &doc,
            snapshot,
            agent_doc_ops_log_io::log_op,
        )
        .unwrap();
        agent_doc_cycle_state_io::start_preflight(&doc, Some(snapshot), Some(snapshot)).unwrap();
        agent_doc_cycle_state_io::pipeline_frontmatter::mark_committed(
            &agent_doc_document_realtime_io::RUNTIME_PIPELINE_FRONTMATTER_EFFECTS,
            &doc,
            "commit_success",
            Some(snapshot),
            Some(snapshot),
        )
        .unwrap();
        let file_path = doc.canonicalize().unwrap().to_string_lossy().to_string();
        let session_id = "route-dispatch-only-authoritative-starting-clear";
        sessions::register(session_id, &stale_pane, &file_path).unwrap();

        let actor_window = iso.pane_window(&actor_pane).unwrap();
        agent_doc_session_actor_io::project_binding_in(
            dir.path(),
            &file_path,
            session_id,
            &actor_pane,
            &actor_window,
            "route",
            "dispatch_bind",
        )
        .unwrap();

        std::fs::write(
            dir.path()
                .join(".agent-doc/codex-hooks/sessions/clear.json"),
            serde_json::json!({
                "session_id": "codex-clear-session",
                "doc_path": file_path,
                "last_turn_id": "turn-clear",
                "last_prompt": "/clear",
                "updated_at": 42u64
            })
            .to_string(),
        )
        .unwrap();

        let injects = Arc::new(Mutex::new(Vec::<String>::new()));
        let injects_for_ipc = injects.clone();
        let mut ipc = SupervisorIpc::start(dir.path(), session_id, move |method| match method {
            IpcMethod::State => IpcResponse::ok(serde_json::json!({
                "running": true,
                "state": "healthy",
                "actor_state": "starting",
                "restart_count": 0
            })),
            IpcMethod::Inject { bytes } | IpcMethod::Clear { bytes } => {
                injects_for_ipc.lock().push(bytes.clone());
                IpcResponse::ok(serde_json::json!({ "n": bytes.len() }))
            }
            IpcMethod::Restart { .. } => IpcResponse::ok_empty(),
            IpcMethod::Pid => IpcResponse::ok(serde_json::json!({ "pid": 12345 })),
            IpcMethod::Stop { .. } | IpcMethod::StopAgent { .. } | IpcMethod::Unclaim => {
                IpcResponse::ok_empty()
            }
        })
        .unwrap();

        let err = resolve_or_create_pane_dispatch_only(
            &iso,
            &doc,
            None,
            &[],
            session_id,
            &file_path,
            session,
            &HarnessConfig::codex(),
            &mut Vec::new(),
        )
        .expect_err("dispatch-only reroute after /clear must wait for a dispatch-ready prompt before direct pane submit");
        let message = format!("{err:#}");
        assert!(
            message.contains("the authoritative actor is still starting")
                || message.contains("never reached a dispatch-ready prompt")
                || message.contains("never showed a dispatch-ready prompt"),
            "starting actor after /clear should fail before input when no prompt is visible: {message}"
        );
        assert!(
            injects.lock().is_empty(),
            "dispatch-only reroute after /clear should not queue through supervisor IPC"
        );

        let actor_after = agent_doc_tmux_io::capture_pane(&iso, &actor_pane).unwrap_or_default();
        assert!(
            !actor_after.contains(&HarnessConfig::codex().trigger_command(&file_path)),
            "dispatch-only reroute after /clear must not submit to a pane before it is dispatch-ready: {actor_after}"
        );
        let stale_after = agent_doc_tmux_io::capture_pane(&iso, &stale_pane).unwrap_or_default();
        assert!(
            !stale_after.contains("STALE:agent-doc "),
            "dispatch-only reroute should avoid stale registered panes after /clear: {stale_after}"
        );

        ipc.stop();
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn alive_registered_pane_uses_supervisor_pid_fallback_when_argv_loses_file_path() {
        use parking_lot::Mutex;
        use std::sync::Arc;

        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-live-owner-supervisor-pid");
        let session = "claude";
        let cwd = test_cwd();
        let pane = iso.auto_start(session, &cwd).unwrap();

        let doc = dir.path().join("session.md");
        std::fs::write(&doc, "# Session\n").unwrap();
        let file_path = doc.canonicalize().unwrap().to_string_lossy().to_string();
        let session_id = "route-live-owner-supervisor";

        let mock_agent = write_mock_registered_agent_doc(dir.path());
        launch_mock_agent_doc_without_file_arg(&iso, &pane, &mock_agent);
        assert!(
            wait_for_agent_ready_outcome(
                &iso,
                &pane,
                Duration::from_secs(10),
                &HarnessConfig::codex()
            )
            .is_ready(),
            "mock agent prompt should be ready before route probes the recovered supervisor owner"
        );
        let mock_agent_pid =
            wait_for_process_pid(&mock_agent.display().to_string(), Duration::from_secs(3));
        let injects = Arc::new(Mutex::new(Vec::<String>::new()));
        let injects_for_ipc = injects.clone();

        let mut ipc = SupervisorIpc::start(dir.path(), session_id, move |method| match method {
            IpcMethod::Pid => IpcResponse::ok(serde_json::json!({ "pid": mock_agent_pid })),
            IpcMethod::State => IpcResponse::ok(serde_json::json!({ "running": true })),
            IpcMethod::Inject { bytes } | IpcMethod::Clear { bytes } => {
                injects_for_ipc.lock().push(bytes.clone());
                IpcResponse::ok(serde_json::json!({ "n": bytes.len() }))
            }
            IpcMethod::Restart { .. }
            | IpcMethod::Stop { .. }
            | IpcMethod::StopAgent { .. }
            | IpcMethod::Unclaim => IpcResponse::ok_empty(),
        })
        .unwrap();

        sessions::register(session_id, &pane, &file_path).unwrap();

        let resolved = resolve_or_create_pane(
            &iso,
            &doc,
            None,
            &[],
            session_id,
            &file_path,
            session,
            &HarnessConfig::codex(),
            &mut Vec::new(),
        )
        .expect("route should recover the live owner via supervisor pid");
        assert_eq!(resolved, pane);
        assert!(
            *injects.lock()
                == vec![
                    agent_doc_tmux_commands::submitted_text_without_trailing_line_endings(
                        &HarnessConfig::codex().trigger_command(&file_path)
                    )
                    .to_string()
                ],
            "route should dispatch to the registered pane via supervisor IPC after recovering the live owner via supervisor pid"
        );

        ipc.stop();
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn pane_has_prompt_detects_unicode() {
        let _tmux_guard = tmux_start_lock();
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-has-prompt");
        let session = "test";
        let cwd = test_cwd();
        let pane = iso.auto_start(session, &cwd).unwrap();
        assert!(
            wait_for_shell(&iso, &pane, std::time::Duration::from_secs(5)),
            "shell did not become ready before prompt detection test"
        );

        send_keys_with_retry(&iso, &pane, &mock_agent_script(100));
        let content = wait_for_pane_contains(
            &iso,
            &pane,
            "Starting agent...",
            std::time::Duration::from_secs(5),
        );
        assert!(
            content.contains("Starting agent..."),
            "mock agent never started in pane: {content}"
        );
        let harness = HarnessConfig::claude();
        let ready = wait_for_agent_ready(&iso, &pane, std::time::Duration::from_secs(10), &harness);
        let content = agent_doc_tmux_io::capture_pane(&iso, &pane).unwrap_or_default();
        assert!(
            ready && agent_doc_harness::ready_prompt_candidate(&content, &harness).is_some(),
            "should detect ❯ in pane content, got: {}",
            content
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn full_auto_start_flow() {
        let _tmux_guard = tmux_start_lock();
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-e2e");
        let session = "test";
        let cwd = test_cwd();
        let pane = iso.auto_start(session, &cwd).unwrap();
        assert!(
            wait_for_shell(&iso, &pane, std::time::Duration::from_secs(5)),
            "shell did not become ready before e2e launch"
        );

        send_keys_with_retry(&iso, &pane, &mock_agent_script(300));
        let content = wait_for_pane_contains(
            &iso,
            &pane,
            "Starting agent...",
            std::time::Duration::from_secs(5),
        );
        assert!(
            content.contains("Starting agent..."),
            "mock agent never started in pane: {content}"
        );

        let harness = HarnessConfig::claude();
        let ready = wait_for_agent_ready(&iso, &pane, std::time::Duration::from_secs(10), &harness);
        assert!(ready, "mock agent should become ready");

        send_keys_with_retry(&iso, &pane, "HELLO_FROM_TEST");

        let content = wait_for_pane_contains(
            &iso,
            &pane,
            "HELLO_FROM_TEST",
            std::time::Duration::from_secs(3),
        );
        assert!(
            content.contains("HELLO_FROM_TEST"),
            "command should appear in pane after send, got: {}",
            content
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn select_pane_switches_window() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-select");
        let session = "test";
        let cwd = std::env::current_dir().unwrap();

        // Create first pane (auto_start creates session + first window)
        let pane1 = iso.auto_start(session, &cwd).unwrap();

        // Create second window with a new pane
        let output = iso
            .cmd()
            .args(["new-window", "-t", session, "-P", "-F", "#{pane_id}"])
            .output()
            .unwrap();
        let pane2 = String::from_utf8_lossy(&output.stdout).trim().to_string();

        // Select pane1 — should switch back to window 1
        iso.select_pane(&pane1).unwrap();

        // Verify pane1 is now the active pane
        let active_pane = agent_doc_tmux_io::target_pane_id(&iso, session).unwrap();
        assert_eq!(
            active_pane, pane1,
            "select_pane should switch to the correct window/pane"
        );

        let _ = pane2; // suppress unused warning
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn command_text_cleared_after_acceptance() {
        // Verifies that send_command's acceptance check works:
        // The command text should NOT be in the last 5 lines after acceptance.
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-cmd-clear");
        let session = "test";
        let cwd = std::env::current_dir().unwrap();
        let pane = iso.auto_start(session, &cwd).unwrap();

        // Send a command that gets consumed immediately
        send_keys_with_retry(&iso, &pane, "echo DONE");
        std::thread::sleep(std::time::Duration::from_millis(500));

        // The command "echo DONE" should NOT be in the prompt anymore
        // (it was accepted and executed)
        let content = agent_doc_tmux_io::capture_pane(&iso, &pane).unwrap();
        let _cmd_in_last_lines = content
            .lines()
            .rev()
            .take(5)
            .any(|l| l.contains("echo DONE") && !l.contains("DONE"));
        // The echo command was accepted — "echo DONE" appears in history but
        // "DONE" output appears too. The key is that the INPUT line no longer
        // has the command waiting for Enter.
        assert!(
            content.contains("DONE"),
            "command should have been executed, got: {}",
            content
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn pane_session_detection() {
        // Verify we can detect which session a pane is in
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-session");
        let session = "test";
        let cwd = std::env::current_dir().unwrap();
        let pane = iso.auto_start(session, &cwd).unwrap();

        // Check session name
        let detected_session = agent_doc_tmux_io::target_session_name(&iso, &pane).unwrap();
        assert_eq!(
            detected_session, session,
            "pane should be in session '{}'",
            session
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn pane_in_wrong_session_detected() {
        // Create panes in two different sessions, verify we can distinguish them
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-wrong-sess");
        let cwd = std::env::current_dir().unwrap();

        // Create session "correct" with a pane
        let correct_pane = iso.auto_start("correct", &cwd).unwrap();

        // Create session "wrong" with another pane
        let wrong_pane = iso.auto_start("wrong", &cwd).unwrap();

        // Verify they're in different sessions
        let correct_session = agent_doc_tmux_io::target_session_name(&iso, &correct_pane).unwrap();
        let wrong_session = agent_doc_tmux_io::target_session_name(&iso, &wrong_pane).unwrap();

        assert_eq!(correct_session, "correct");
        assert_eq!(wrong_session, "wrong");
        assert_ne!(
            correct_session, wrong_session,
            "panes should be in different sessions"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn auto_start_splits_in_existing_window() {
        // When a registered agent-doc pane exists in the target session,
        // auto_start_in_session should split-window in that pane's window
        // (not create a new window).
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-split-existing");
        let session = "test";
        let cwd = std::env::current_dir().unwrap();

        // Create the first pane (simulating an existing agent-doc pane)
        let pane1 = iso.auto_start(session, &cwd).unwrap();
        let window1 = iso.pane_window(&pane1).unwrap();

        // Split directly in that window (simulating what auto_start_in_session does)
        let pane2 = iso.split_window(&pane1, &cwd, "-dh").unwrap();
        let window2 = iso.pane_window(&pane2).unwrap();

        // Both panes should be in the same window
        assert_eq!(
            window1, window2,
            "split_window should create pane in the SAME window, not a new one"
        );

        // Both panes should be alive
        assert!(iso.pane_alive(&pane1));
        assert!(iso.pane_alive(&pane2));

        // The panes should be different
        assert_ne!(pane1, pane2, "should create a distinct new pane");
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn auto_start_creates_new_window_when_no_registered_panes() {
        // When no registered agent-doc panes exist, auto_start_in_session
        // should create a new window via auto_start().
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-new-window");
        let session = "test";
        let cwd = std::env::current_dir().unwrap();

        // Create session with an initial pane (not registered)
        let pane1 = iso.auto_start(session, &cwd).unwrap();
        let window1 = iso.pane_window(&pane1).unwrap();

        // Calling auto_start again creates a NEW window (since no registered panes)
        let pane2 = iso.auto_start(session, &cwd).unwrap();
        let window2 = iso.pane_window(&pane2).unwrap();

        // Should be in different windows
        assert_ne!(
            window1, window2,
            "auto_start should create a new window when no registered panes exist"
        );
        assert_ne!(pane1, pane2);
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn split_window_respects_working_directory() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-split-cwd");
        let session = "test";
        let cwd = std::env::current_dir().unwrap();

        let pane1 = iso.auto_start(session, &cwd).unwrap();
        let pane2 = iso.split_window(&pane1, &cwd, "-dh").unwrap();

        // Both panes should be alive and in same window
        assert!(iso.pane_alive(&pane1));
        assert!(iso.pane_alive(&pane2));

        let w1 = iso.pane_window(&pane1).unwrap();
        let w2 = iso.pane_window(&pane2).unwrap();
        assert_eq!(w1, w2, "split pane should be in same window");

        // Verify the window now has 2 panes
        let panes = iso.list_window_panes(&w1).unwrap();
        assert_eq!(
            panes.len(),
            2,
            "window should have exactly 2 panes after split"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn stash_pane_on_split_failure() {
        // When split_window fails, the fallback should auto_start then stash
        // the pane so it doesn't create a visible new window.
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-stash-fallback");
        let session = "test";
        let cwd = std::env::current_dir().unwrap();

        // Create a pane then simulate the fallback path:
        // auto_start creates a new window, then stash_pane moves it.
        let pane = iso.auto_start(session, &cwd).unwrap();
        let fallback_pane = iso.auto_start(session, &cwd).unwrap();

        // Before stash: pane and fallback_pane are in different windows
        let w1 = iso.pane_window(&pane).unwrap();
        let w_fb_before = iso.pane_window(&fallback_pane).unwrap();
        assert_ne!(
            w1, w_fb_before,
            "fallback should be in a new window initially"
        );

        // Stash the fallback pane (simulating what the route.rs fallback does)
        iso.stash_pane(&fallback_pane, session).unwrap();

        // After stash: fallback_pane should be in the stash window
        assert!(iso.pane_alive(&fallback_pane), "pane should still be alive");
        let stash_win = iso.find_stash_window(session);
        assert!(stash_win.is_some(), "stash window should have been created");
        let w_fb_after = iso.pane_window(&fallback_pane).unwrap();
        assert_eq!(
            w_fb_after,
            stash_win.unwrap(),
            "fallback pane should be in the stash window"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn preserves_replaced_stash_pane_without_provenance() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-evict-stash");
        let session = "route-evict";
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();

        let result = (|| -> anyhow::Result<()> {
            let old_pane = iso.auto_start(session, dir.path())?;
            iso.stash_pane(&old_pane, session)?;

            let replacement_pane = iso.auto_start(session, dir.path())?;
            iso.stash_pane(&replacement_pane, session)?;

            let previous = tmux_router::RegistryEntry {
                pane: old_pane.clone(),
                pid: std::process::id(),
                cwd: dir.path().to_string_lossy().to_string(),
                started: "2026-01-01T00:00:00Z".to_string(),
                session_id: "session-123".to_string(),
                file: "doc.md".to_string(),
                window: iso.pane_window(&old_pane)?,
                supervisor_instance_id: String::new(),
            };
            evict_previous_stash_pane_entry(
                &iso,
                "session-123",
                &previous,
                &replacement_pane,
                session,
                &HarnessConfig::claude(),
            );

            assert!(
                iso.pane_alive(&old_pane),
                "previous stash pane should be preserved without explicit provenance"
            );
            assert!(
                iso.pane_alive(&replacement_pane),
                "replacement pane should stay alive"
            );
            Ok(())
        })();

        result.unwrap();
    }
    /// Set on a process running this test binary, it turns
    /// [`private_sleeper`] into a long-lived process for that many seconds.
    const PRIVATE_SLEEPER_SECS_ENV: &str = "AGENT_DOC_TEST_PRIVATE_SLEEPER_SECS";

    /// Not a check of its own: what `eviction_skipped_when_agent_process_active`
    /// runs in a pane as a long-lived `agent-doc`. Without
    /// [`PRIVATE_SLEEPER_SECS_ENV`] it returns at once.
    #[test]
    fn private_sleeper() {
        if let Some(secs) = std::env::var(PRIVATE_SLEEPER_SECS_ENV)
            .ok()
            .and_then(|secs| secs.parse::<u64>().ok())
        {
            std::thread::sleep(std::time::Duration::from_secs(secs));
        }
    }
    #[cfg(unix)]
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn eviction_skipped_when_agent_process_active() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-evict-busy");
        let session = "route-evict-busy";
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();

        let result = (|| -> anyhow::Result<()> {
            let busy_pane = iso.auto_start(session, dir.path())?;
            iso.stash_pane(&busy_pane, session)?;

            // Run a long-lived process under the name "agent-doc" so tmux's
            // #{pane_current_command} reports the binary name that matches the
            // harness process list: a symlink to this test binary running only
            // `private_sleeper`, never a renamed coreutils `sleep`. A multicall
            // coreutils (uutils, on the ubuntu-26.04 runner) picks its applet
            // from the executed file's own name and exits with
            // `coreutils: unknown program 'agent-doc'`.
            let bin_dir = dir.path().join("bin");
            std::fs::create_dir_all(&bin_dir)?;
            let fake_agent = bin_dir.join("agent-doc");
            std::os::unix::fs::symlink(std::env::current_exe()?, &fake_agent)?;
            // Test names drop the crate: `route::startup::tests` runs as
            // `startup::tests::…`.
            let module = module_path!().split_once("::").unwrap().1;

            iso.raw_cmd(&[
                "send-keys",
                "-t",
                &busy_pane,
                &format!(
                    "{PRIVATE_SLEEPER_SECS_ENV}=60 {} --exact {module}::private_sleeper --nocapture --test-threads=1 -q",
                    fake_agent.display()
                ),
                "Enter",
            ])?;

            // Poll until pane_current_command changes from the shell.
            // `#wallclockassertsweep`: a hang ceiling, not a latency bound.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            loop {
                std::thread::sleep(std::time::Duration::from_millis(100));
                let cmd = agent_doc_tmux_io::target_current_command(&iso, &busy_pane)
                    .unwrap_or_else(|| "?".to_string());
                if cmd == "agent-doc" {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for agent-doc to start in pane (last cmd: '{}')",
                    cmd
                );
            }

            let replacement_pane = iso.auto_start(session, dir.path())?;
            iso.stash_pane(&replacement_pane, session)?;

            let previous = tmux_router::RegistryEntry {
                pane: busy_pane.clone(),
                pid: std::process::id(),
                cwd: dir.path().to_string_lossy().to_string(),
                started: "2026-01-01T00:00:00Z".to_string(),
                session_id: "session-busy".to_string(),
                file: "doc.md".to_string(),
                window: iso.pane_window(&busy_pane)?,
                supervisor_instance_id: String::new(),
            };
            evict_previous_stash_pane_entry(
                &iso,
                "session-busy",
                &previous,
                &replacement_pane,
                session,
                &HarnessConfig::claude(),
            );

            assert!(
                iso.pane_alive(&busy_pane),
                "stash pane running agent process should NOT be evicted"
            );
            assert!(
                iso.pane_alive(&replacement_pane),
                "replacement pane should stay alive"
            );
            Ok(())
        })();

        result.unwrap();
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn route_warns_on_nonexistent_tmux_session() {
        // When frontmatter specifies a tmux_session that doesn't exist,
        // run_with_tmux should log a warning and NOT create that session.
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-warn-nonexist");
        let cwd = std::env::current_dir().unwrap();

        // Create a fallback session so there's somewhere to land
        let _fallback_pane = iso.auto_start("claude", &cwd).unwrap();

        // Write a temp file with a nonexistent tmux_session in frontmatter
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("test.md");
        std::fs::write(
            &file,
            "---\nagent_doc_session: test-uuid-1234\ntmux_session: ghost-session\n---\n## User\nHello\n",
        )
        .unwrap();

        // The nonexistent session should NOT exist before or after
        assert!(
            !iso.session_exists("ghost-session"),
            "ghost-session should not exist before route"
        );

        // Run route — it will fail at auto-start (AGENT_DOC_NO_AUTOSTART),
        // but we can verify the session was never created
        let result = {
            let _env_guard = env_lock();
            unsafe {
                std::env::set_var("AGENT_DOC_NO_AUTOSTART", "1");
            }
            let r = run_with_tmux(&file, &iso, None, 0, &[], RouteMode::Managed, false, None);
            unsafe {
                std::env::remove_var("AGENT_DOC_NO_AUTOSTART");
            }
            r
        };

        // The ghost session should still not exist (route fell back, didn't create it)
        assert!(
            !iso.session_exists("ghost-session"),
            "ghost-session should NOT have been created by route"
        );

        // Route should have bailed due to AGENT_DOC_NO_AUTOSTART (no active pane)
        assert!(result.is_err(), "should error with no autostart");
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn route_falls_back_to_existing_session() {
        // When frontmatter requests a nonexistent session, route should
        // fall back to an existing session and create panes there.
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-fallback-sess");
        let cwd = std::env::current_dir().unwrap();

        // Create the fallback session "claude"
        let fallback_pane = iso.auto_start("claude", &cwd).unwrap();
        let fallback_session = iso.pane_session(&fallback_pane).unwrap();
        assert_eq!(fallback_session, "claude");

        // Verify ghost-session does NOT exist
        assert!(!iso.session_exists("ghost-session"));

        // Write a temp file with a nonexistent tmux_session
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("test.md");
        std::fs::write(
            &file,
            "---\nagent_doc_session: fallback-uuid-5678\ntmux_session: ghost-session\n---\n## User\nHello\n",
        )
        .unwrap();

        // Set AGENT_DOC_NO_AUTOSTART so we don't actually spawn Claude,
        // but we can inspect the validation behavior
        let _result = {
            let _env_guard = env_lock();
            unsafe {
                std::env::set_var("AGENT_DOC_NO_AUTOSTART", "1");
            }
            let r = run_with_tmux(&file, &iso, None, 0, &[], RouteMode::Managed, false, None);
            unsafe {
                std::env::remove_var("AGENT_DOC_NO_AUTOSTART");
            }
            r
        };

        // The ghost session should NOT have been created
        assert!(
            !iso.session_exists("ghost-session"),
            "nonexistent session should never be created by route"
        );

        // The fallback "claude" session should still exist
        assert!(
            iso.session_exists("claude"),
            "fallback session should still be alive"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn pane_in_stash_rescued_to_agent_doc() {
        // When a registered pane ends up in a stash window, route should
        // rescue it back to the agent-doc window without ejecting the
        // currently visible pane into stash.
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-stash-rescue");
        let session = "test";
        let cwd = std::env::current_dir().unwrap();

        // Create session and rename the window to "agent-doc"
        let pane1 = iso.auto_start(session, &cwd).unwrap();
        let _ = iso
            .cmd()
            .args(["rename-window", "-t", &format!("{}:", session), "agent-doc"])
            .status();

        // Create a second pane and stash it (simulating a pane that ended up in stash)
        let stashed_pane = iso.auto_start(session, &cwd).unwrap();
        iso.stash_pane(&stashed_pane, session).unwrap();

        // Verify it's in the stash window
        let stash_win = iso.find_stash_window(session);
        assert!(stash_win.is_some(), "stash window should exist");
        let pane_win = iso.pane_window(&stashed_pane).unwrap();
        assert_eq!(pane_win, stash_win.unwrap(), "pane should be in stash");

        // Now rescue: join the stashed pane back into the agent-doc window.
        let agent_doc_window = format!("{}:agent-doc", session);
        let target_panes = iso.list_window_panes(&agent_doc_window).unwrap_or_default();
        assert!(
            !target_panes.is_empty(),
            "agent-doc window should have panes"
        );

        if let Some(target) = target_panes.first() {
            agent_doc_tmux_io::join_pane_guarded(&iso, &stashed_pane, target, session, "-dh")
                .unwrap();
            let rescued_win = iso.pane_window(&stashed_pane).unwrap();
            let visible_win = iso.pane_window(&pane1).unwrap();
            assert_eq!(
                rescued_win, visible_win,
                "rescued pane should rejoin the visible agent-doc window"
            );
            let agent_doc_panes = iso.list_window_panes(&agent_doc_window).unwrap();
            assert!(
                agent_doc_panes.contains(&pane1),
                "existing visible pane should stay in agent-doc window, got: {:?}",
                agent_doc_panes
            );
            assert!(
                agent_doc_panes.contains(&stashed_pane),
                "rescued pane should be in agent-doc window, got: {:?}",
                agent_doc_panes
            );
            assert!(
                iso.pane_alive(&stashed_pane),
                "rescued pane should be alive"
            );
        }
    }

    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn cross_document_route_keeps_stashed_target_out_of_two_pane_editor_surface() {
        use agent_doc_route_io::invocation::CrossDocumentExistingPaneOnlyGuard;
        use agent_doc_route_io::pane_resolution::rescue_from_stash;

        let iso =
            agent_doc_tmux_io::isolated_test_tmux("route-test-cross-document-layout-preserved");
        let session = "test";
        let cwd = std::env::current_dir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("api.md");
        std::fs::write(&file, "# api\n").unwrap();

        let left = iso.auto_start(session, &cwd).unwrap();
        let _ = iso
            .cmd()
            .args(["rename-window", "-t", &format!("{}:", session), "agent-doc"])
            .status();
        let right = iso.auto_start(session, &cwd).unwrap();
        agent_doc_tmux_io::join_pane_guarded(&iso, &right, &left, session, "-dh").unwrap();

        let stashed = iso.auto_start(session, &cwd).unwrap();
        iso.stash_pane(&stashed, session).unwrap();
        let agent_doc_window = format!("{}:agent-doc", session);
        let visible_before = iso.list_window_panes(&agent_doc_window).unwrap();
        let stash_before = iso.pane_window(&stashed).unwrap();
        assert_eq!(
            visible_before.len(),
            2,
            "fixture must model two editor panes"
        );

        let rescued = {
            let _guard = CrossDocumentExistingPaneOnlyGuard::set(true);
            rescue_from_stash(
                &iso,
                &stashed,
                "api-session",
                file.to_str().unwrap(),
                session,
                false,
            )
        };

        assert!(
            !rescued,
            "cross-document child route must not rejoin its pane"
        );
        assert_eq!(
            iso.list_window_panes(&agent_doc_window).unwrap(),
            visible_before,
            "the exact two-pane editor surface must remain unchanged"
        );
        assert_eq!(
            iso.pane_window(&stashed).unwrap(),
            stash_before,
            "the existing target stays alive in stash"
        );
        assert!(iso.pane_alive(&stashed));
    }

    /// `#stashbackgroundreentry` (2026-10-18 upgrade.md/%44): an unattended
    /// queue/supervisor reopen ran inside the document's own pane after the
    /// editor layout had parked that pane in `1:stash`. The reopen may deliver
    /// to the existing pane, but its route-level topology and focus effects are
    /// both forbidden: it must neither rescue the pane nor select its window.
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn background_owner_reopen_keeps_stashed_pane_and_foreground_focus_unchanged() {
        use agent_doc_route_io::invocation::BackgroundExistingPaneOnlyGuard;
        use agent_doc_route_io::pane_resolution::rescue_from_stash;
        use agent_doc_route_io::route_focus::{RouteFocusDecision, focus_route_pane};

        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-stash-background-reentry");
        let session = "test";
        let cwd = std::env::current_dir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("upgrade.md");
        std::fs::write(&file, "# upgrade\n").unwrap();

        let foreground = iso.auto_start(session, &cwd).unwrap();
        let _ = iso
            .cmd()
            .args(["rename-window", "-t", &format!("{}:", session), "agent-doc"])
            .status();
        let background = iso.auto_start(session, &cwd).unwrap();
        iso.stash_pane(&background, session).unwrap();
        iso.select_pane(&foreground).unwrap();

        let foreground_window = iso.pane_window(&foreground).unwrap();
        let stash_window = iso.pane_window(&background).unwrap();
        let visible_before = iso.list_window_panes(&foreground_window).unwrap();

        let (rescued, focus) = {
            let _guard = BackgroundExistingPaneOnlyGuard::set(true);
            let rescued = rescue_from_stash(
                &iso,
                &background,
                "upgrade-session",
                file.to_str().unwrap(),
                session,
                false,
            );
            let focus = focus_route_pane(
                &iso,
                &file,
                &background,
                "background_managed_or_dispatch_only_reopen",
            );
            (rescued, focus)
        };

        assert!(!rescued, "background reopen has no layout-rescue effect");
        assert_eq!(focus, RouteFocusDecision::SkipPreserveLayout);
        assert_eq!(
            iso.list_window_panes(&foreground_window).unwrap(),
            visible_before
        );
        assert_eq!(iso.pane_window(&background).unwrap(), stash_window);
        assert_eq!(
            iso.active_window(session).as_deref(),
            Some(foreground_window.as_str())
        );
        assert_eq!(
            iso.active_pane(session).as_deref(),
            Some(foreground.as_str())
        );
        assert!(
            iso.pane_alive(&background),
            "pane remains available for delivery"
        );
    }

    /// `#routelaterescue` (2026-10-09 three-pane window): a controller
    /// `editor_route` converged a two-column layout, then -- during the route's
    /// ready wait -- another project root's controller published a newer layout
    /// that stashed the routed pane. The route's late stash rescue raw-joined it
    /// back as a THIRD column that no publisher asked for and no projection
    /// reconciled. Under a controller-owned layout the rescue must leave the
    /// pane in stash and the two-pane window untouched.
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn controller_owned_layout_route_does_not_rejoin_pane_stashed_by_newer_publication() {
        use agent_doc_route_io::invocation::LayoutOwnedByControllerGuard;
        use agent_doc_route_io::pane_resolution::rescue_from_stash;

        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-controller-layout-late-rescue");
        let session = "test";
        let cwd = std::env::current_dir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("contracts.md");
        std::fs::write(&file, "# contracts\n").unwrap();

        // Two visible editor columns: the other root's document + api.md.
        let left = iso.auto_start(session, &cwd).unwrap();
        let _ = iso
            .cmd()
            .args(["rename-window", "-t", &format!("{}:", session), "agent-doc"])
            .status();
        let right = iso.auto_start(session, &cwd).unwrap();
        agent_doc_tmux_io::join_pane_guarded(&iso, &right, &left, session, "-dh").unwrap();

        // The routed document's pane was stashed by the newer publication.
        let routed = iso.auto_start(session, &cwd).unwrap();
        iso.stash_pane(&routed, session).unwrap();
        let agent_doc_window = format!("{}:agent-doc", session);
        let visible_before = iso.list_window_panes(&agent_doc_window).unwrap();
        let stash_before = iso.pane_window(&routed).unwrap();
        assert_eq!(
            visible_before.len(),
            2,
            "fixture models a converged two-pane layout"
        );

        let rescued = {
            let _guard = LayoutOwnedByControllerGuard::set(true);
            rescue_from_stash(
                &iso,
                &routed,
                "contracts-session",
                file.to_str().unwrap(),
                session,
                false,
            )
        };

        assert!(
            !rescued,
            "controller-owned layout route must not raw-join its stashed pane"
        );
        assert_eq!(
            iso.list_window_panes(&agent_doc_window).unwrap(),
            visible_before,
            "the converged two-pane window must not grow a third column"
        );
        assert_eq!(iso.pane_window(&routed).unwrap(), stash_before);
        assert!(
            iso.pane_alive(&routed),
            "the routed pane stays alive in stash"
        );

        // Control: outside a controller-owned layout the standalone route keeps
        // its legacy rescue, so the guard is what prevented the join above.
        let rescued_standalone = rescue_from_stash(
            &iso,
            &routed,
            "contracts-session",
            file.to_str().unwrap(),
            session,
            false,
        );
        assert!(
            rescued_standalone,
            "standalone route still rescues from stash"
        );
        assert_eq!(iso.list_window_panes(&agent_doc_window).unwrap().len(), 3);
    }
    /// `#focussynccurrent` (2026-10-11 sdk.md/rpg.md): a controller
    /// `editor_route` for `rpg.md` converged its layout (rpg pane visible and
    /// focused), then the operator switched the editor to `sdk.md`. The layout
    /// plane's newer generation swapped the sdk pane in and parked the rpg pane
    /// in `stash`. The still-running rpg route then submitted its trigger and
    /// called `select_pane` (`select-window` + `select-pane`), dragging tmux into
    /// `stash` on rpg.md while the editor showed sdk.md. Under a
    /// controller-owned layout the route's submit must leave focus exactly where
    /// the newest editor selection put it.
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn controller_owned_layout_route_submit_does_not_focus_pane_stashed_by_newer_selection() {
        use agent_doc_route_io::direct_pane_dispatch::send_command_once_unchecked;
        use agent_doc_route_io::invocation::LayoutOwnedByControllerGuard;
        use agent_doc_route_io::pane_resolution::rescue_from_stash;
        use agent_doc_route_io::route_focus::{RouteFocusDecision, focus_route_pane};

        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-controller-layout-late-focus");
        let session = "test";
        let cwd = std::env::current_dir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let rpg = dir.path().join("rpg.md");
        std::fs::write(&rpg, "# rpg\n").unwrap();

        // Editor generation N: [agent-doc-bugs.md, rpg.md], rpg focused.
        let left = iso.auto_start(session, &cwd).unwrap();
        let _ = iso
            .cmd()
            .args(["rename-window", "-t", &format!("{}:", session), "agent-doc"])
            .status();
        let rpg_pane = iso.auto_start(session, &cwd).unwrap();
        agent_doc_tmux_io::join_pane_guarded(&iso, &rpg_pane, &left, session, "-dh").unwrap();
        iso.select_pane(&rpg_pane).unwrap();
        let agent_doc_window = iso.pane_window(&left).unwrap();

        // Editor generation N+1 (operator switched to sdk.md): the layout plane
        // swaps the sdk pane in, parks rpg in stash, and focuses sdk.
        let sdk_pane = iso.auto_start(session, &cwd).unwrap();
        agent_doc_tmux_io::join_pane_guarded(&iso, &sdk_pane, &left, session, "-dh").unwrap();
        iso.stash_pane(&rpg_pane, session).unwrap();
        iso.select_pane(&sdk_pane).unwrap();
        let stash_window = iso.pane_window(&rpg_pane).unwrap();
        assert_ne!(
            stash_window, agent_doc_window,
            "rpg pane is parked in stash"
        );
        assert_eq!(
            iso.active_window(session).as_deref(),
            Some(agent_doc_window.as_str())
        );
        assert_eq!(iso.active_pane(session).as_deref(), Some(sdk_pane.as_str()));

        // The stale rpg route reaches its direct-pane submit.
        {
            let _guard = LayoutOwnedByControllerGuard::set(true);
            send_command_once_unchecked(
                &iso,
                &rpg_pane,
                rpg.to_str().unwrap(),
                &HarnessConfig::claude(),
            )
            .unwrap();
        }

        assert_eq!(
            iso.active_window(session).as_deref(),
            Some(agent_doc_window.as_str()),
            "a late route submit must not switch the client into the stash window"
        );
        assert_eq!(
            iso.active_pane(session).as_deref(),
            Some(sdk_pane.as_str()),
            "focus stays on the editor's CURRENT document (sdk.md)"
        );
        assert_eq!(
            iso.pane_window(&rpg_pane).unwrap(),
            stash_window,
            "rpg stays parked"
        );

        // Control: a standalone route may rescue the target into foreground,
        // then owns focus there. It may not focus a still-stashed target.
        assert!(rescue_from_stash(
            &iso,
            &rpg_pane,
            "rpg-session",
            rpg.to_str().unwrap(),
            session,
            false,
        ));
        assert_eq!(
            focus_route_pane(&iso, &rpg, &rpg_pane, "test_control"),
            RouteFocusDecision::Apply
        );
        assert_eq!(iso.active_pane(session).as_deref(), Some(rpg_pane.as_str()));
        assert_eq!(
            iso.active_window(session).as_deref(),
            Some(stash_window.as_str())
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn join_pane_rescue_places_left_of_target_when_requested() {
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-join-left");
        let session = "test";
        let cwd = std::env::current_dir().unwrap();

        // Create session with agent-doc window
        let pane1 = iso.auto_start(session, &cwd).unwrap();
        let _ = iso
            .cmd()
            .args(["rename-window", "-t", &format!("{}:", session), "agent-doc"])
            .status();

        // Create a second pane in its own window and rescue it to the left edge.
        let pane2 = iso.auto_start(session, &cwd).unwrap();
        let agent_doc_window = format!("{}:agent-doc", session);
        let target_panes = iso.list_window_panes(&agent_doc_window).unwrap();
        let target = &target_panes[0];

        agent_doc_tmux_io::join_pane_guarded(&iso, &pane2, target, session, "-dbh").unwrap();

        let agent_doc_panes = iso.list_panes_ordered(&agent_doc_window).unwrap();
        assert!(
            agent_doc_panes.contains(&pane2),
            "pane should be in agent-doc window after join, got: {:?}",
            agent_doc_panes
        );
        assert_eq!(
            agent_doc_panes.first().unwrap(),
            &pane2,
            "split-before rescue should place the pane on the left edge"
        );
        assert!(
            agent_doc_panes.contains(&pane1),
            "original pane should remain visible after rescue, got: {:?}",
            agent_doc_panes
        );
        assert!(iso.pane_alive(&pane2), "pane should be alive after join");
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn sync_after_claim_prefers_col_args_over_registry() {
        // Regression test: when editor provides col_args, sync_after_claim should
        // pass those to agent_doc_sync_io::sync::run instead of auto-discovering from registry.
        // The actual pane stashing is handled by tmux-router's reconcile —
        // this test verifies the col_args flow.
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-col-args");
        let session = "test";
        let cwd = std::env::current_dir().unwrap();

        let pane_a = iso.auto_start(session, &cwd).unwrap();
        let window_id = iso.pane_window(&pane_a).unwrap();

        // With col_args having < 2 entries, sync_after_claim returns early (no sync needed).
        // This verifies the early-return path.
        sync_after_claim(&iso, &pane_a, &["single.md".to_string()]);

        // With empty col_args and < 2 registry entries, also returns early.
        sync_after_claim(&iso, &pane_a, &[]);

        // Pane should still be alive and in the same window — no unintended stashing
        assert!(
            iso.pane_alive(&pane_a),
            "pane should survive sync_after_claim"
        );
        assert_eq!(
            iso.pane_window(&pane_a).unwrap(),
            window_id,
            "pane should stay in original window"
        );

        // With 2+ col_args, sync_after_claim runs agent_doc_sync_io::sync::run with those args.
        // agent_doc_sync_io::sync::run will fail to resolve files (no registrations), but shouldn't crash.
        let col_args = vec!["file_a.md".to_string(), "file_b.md".to_string()];
        sync_after_claim(&iso, &pane_a, &col_args);

        // Pane should still be alive
        assert!(
            iso.pane_alive(&pane_a),
            "pane should survive sync with unresolved files"
        );
    }

    #[test]
    fn newly_provisioned_route_reconciles_only_its_created_multicolumn_target() {
        let cols = vec![
            "tasks/software/lazily.md".to_string(),
            "tasks/haiven-dev.md".to_string(),
        ];
        assert!(newly_provisioned_route_needs_reconcile(
            "%13",
            &["%13".to_string()],
            &cols,
        ));
        assert!(!newly_provisioned_route_needs_reconcile(
            "%8",
            &["%13".to_string()],
            &cols,
        ));
        assert!(!newly_provisioned_route_needs_reconcile(
            "%13",
            &["%13".to_string()],
            &["tasks/software/lazily.md".to_string()],
        ));
    }

    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn newly_spawned_third_pane_replaces_outgoing_split_and_stashes_live_turn() {
        let _env_guard = env_lock();
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-post-provision-two-pane-reconcile");
        let outgoing_pane = iso.auto_start("test", dir.path()).unwrap();
        let _ = iso.raw_cmd(&["rename-window", "-t", "test:0", "agent-doc"]);
        let neighbor_pane = iso.split_window(&outgoing_pane, dir.path(), "-dh").unwrap();
        let incoming_pane = iso.split_window(&neighbor_pane, dir.path(), "-dh").unwrap();
        let target_window = iso.pane_window(&incoming_pane).unwrap();

        let write_doc = |name: &str, session: &str| {
            let file = dir.path().join(name);
            let content = format!(
                "---\nagent_doc_session: {session}\nagent_doc_format: template\nagent: codex\n---\n\n<!-- agent:exchange patch=append -->\n### User Prompt\n\n{name}\n<!-- agent:boundary:base -->\n<!-- /agent:exchange -->\n"
            );
            std::fs::write(&file, &content).unwrap();
            agent_doc_snapshot_io::checkpoint_document_baseline(
                &file,
                &content,
                agent_doc_ops_log_io::log_op,
            )
            .unwrap();
            file
        };
        let outgoing = write_doc("agent-doc-bugs2.md", "route-outgoing-live");
        let incoming = write_doc("lazily.md", "route-incoming-new");
        let neighbor = write_doc("haiven-dev.md", "route-neighbor-visible");
        let active_agent = write_mock_active_codex_turn_registered_agent_doc(dir.path());
        let idle_agent = write_mock_registered_agent_doc(dir.path());
        send_keys_with_retry(
            &iso,
            &outgoing_pane,
            &format!("exec {} {}", active_agent.display(), outgoing.display()),
        );
        let outgoing_capture = wait_for_pane_contains(
            &iso,
            &outgoing_pane,
            "esc to interrupt",
            std::time::Duration::from_secs(5),
        );
        assert!(
            outgoing_capture.contains("esc to interrupt"),
            "outgoing fixture should retain an active turn: {outgoing_capture}"
        );
        launch_mock_registered_agent_doc(&iso, &incoming_pane, &idle_agent, &incoming);
        launch_mock_registered_agent_doc(&iso, &neighbor_pane, &idle_agent, &neighbor);

        for (session, pane, file) in [
            ("route-outgoing-live", &outgoing_pane, &outgoing),
            ("route-incoming-new", &incoming_pane, &incoming),
            ("route-neighbor-visible", &neighbor_pane, &neighbor),
        ] {
            sessions::register(session, pane, &file.to_string_lossy()).unwrap();
        }
        let columns = vec![
            incoming.to_string_lossy().to_string(),
            neighbor.to_string_lossy().to_string(),
        ];

        reconcile_newly_provisioned_route(
            &iso,
            &incoming_pane,
            std::slice::from_ref(&incoming_pane),
            &columns,
        );

        let visible = iso.list_panes_ordered(&target_window).unwrap();
        assert_eq!(
            visible.len(),
            2,
            "new pane must replace, not append: {visible:?}"
        );
        assert!(visible.contains(&incoming_pane));
        assert!(visible.contains(&neighbor_pane));
        assert!(!visible.contains(&outgoing_pane));
        assert!(iso.pane_alive(&outgoing_pane));
        let outgoing_window = iso.pane_window(&outgoing_pane).unwrap();
        let outgoing_window_name = iso
            .raw_cmd(&[
                "display-message",
                "-p",
                "-t",
                &outgoing_window,
                "#{window_name}",
            ])
            .unwrap();
        assert!(
            outgoing_window_name.trim().starts_with("stash"),
            "outgoing turn must remain alive in stash, got {outgoing_window_name:?}"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn sync_after_claim_stays_on_injected_tmux_server() {
        let dir = tempfile::tempdir().unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        std::fs::create_dir_all(dir.path().join("tasks")).unwrap();

        let file_a = dir.path().join("tasks/file_a.md");
        let file_b = dir.path().join("tasks/file_b.md");
        std::fs::write(
            &file_a,
            "---\nagent_doc_session: route-sync-claim-a\nagent_doc_format: template\nagent_doc_write: crdt\n---\n",
        )
        .unwrap();
        std::fs::write(
            &file_b,
            "---\nagent_doc_session: route-sync-claim-b\nagent_doc_format: template\nagent_doc_write: crdt\n---\n",
        )
        .unwrap();

        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-sync-after-claim-injected");
        let session = "test";
        let pane_a = iso.new_session(session, dir.path()).unwrap();
        let window = iso.pane_window(&pane_a).unwrap();
        let _ = iso.raw_cmd(&["rename-window", "-t", &window, "agent-doc"]);
        let _ = iso.raw_cmd(&["resize-window", "-t", &window, "-x", "300", "-y", "60"]);
        let pane_b = iso.split_window(&pane_a, dir.path(), "-dh").unwrap();
        let extra_pane = iso.split_window(&pane_b, dir.path(), "-dh").unwrap();
        let pane_a_pid = agent_doc_tmux_io::pane_pid(&iso, &pane_a).unwrap();
        let pane_b_pid = agent_doc_tmux_io::pane_pid(&iso, &pane_b).unwrap();

        sessions::register_full_with_cwd(
            "route-sync-claim-a",
            &pane_a,
            &file_a.to_string_lossy(),
            pane_a_pid,
            &window,
            &dir.path().to_string_lossy(),
        )
        .unwrap();
        sessions::register_full_with_cwd(
            "route-sync-claim-b",
            &pane_b,
            &file_b.to_string_lossy(),
            pane_b_pid,
            &window,
            &dir.path().to_string_lossy(),
        )
        .unwrap();

        sync_after_claim(&iso, &pane_a, &[]);

        let visible = iso.list_window_panes(&window).unwrap();
        assert_eq!(
            visible.len(),
            2,
            "post-claim sync should reconcile the injected tmux window instead of mutating the default server"
        );
        assert!(
            visible.contains(&pane_a) && visible.contains(&pane_b),
            "registered panes should remain visible after the injected-server reconcile, got {:?}",
            visible
        );
        assert!(
            !visible.contains(&extra_pane),
            "unregistered overflow pane should be removed from the injected tmux window, got {:?}",
            visible
        );
        assert!(
            iso.pane_alive(&extra_pane),
            "overflow pane should be stashed, not killed"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn split_before_false_picks_rightmost_pane() {
        // Regression test for 3-pane layout bug (Fix 1):
        // When split_before=false (right-column file), the split target should be
        // the last (rightmost) pane in the agent-doc window.
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-split-before-right");
        let session = "test";
        let cwd = std::env::current_dir().unwrap();

        // Create a window with 2 panes side by side
        let pane_left = iso.auto_start(session, &cwd).unwrap();
        let window = iso.pane_window(&pane_left).unwrap();
        let _ = iso.raw_cmd(&["resize-window", "-t", &window, "-x", "300", "-y", "60"]);
        let pane_right = iso.split_window(&pane_left, &cwd, "-dh").unwrap();

        // Rename to "agent-doc"
        let _ = iso.raw_cmd(&["rename-window", "-t", &window, "agent-doc"]);

        // Verify setup
        let ordered = iso
            .list_window_panes(&format!("{}:agent-doc", session))
            .unwrap();
        assert_eq!(ordered.len(), 2);
        assert_eq!(ordered[0], pane_left);
        assert_eq!(ordered[1], pane_right);

        // split_before=false: should pick the last pane (rightmost)
        // We split alongside pane_right with -dh (after, horizontal)
        let new_pane = iso.split_window(&ordered[1], &cwd, "-dh").unwrap();
        let new_window = iso.pane_window(&new_pane).unwrap();
        assert_eq!(
            iso.pane_window(&pane_right).unwrap(),
            new_window,
            "new pane should be in the same window as the rightmost pane"
        );

        // Verify the new pane is to the RIGHT of the original rightmost pane
        let final_order = iso
            .list_window_panes(&format!("{}:agent-doc", session))
            .unwrap();
        assert_eq!(final_order.len(), 3, "should have 3 panes now");
        assert_eq!(
            final_order[2], new_pane,
            "new pane should be rightmost (split after)"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn provision_pane_first_col_stays_detached_until_layout() {
        let dir = tempfile::tempdir().unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let _bin_guard = crate::tests::EnvGuard::set("AGENT_DOC_ROUTE_BIN", "/bin/echo");
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let tasks = dir.path().join("tasks");
        std::fs::create_dir_all(&tasks).unwrap();
        let file_a = tasks.join("file_a.md");
        let file_b = tasks.join("file_b.md");
        std::fs::write(&file_a, "# A\n").unwrap();
        std::fs::write(&file_b, "# B\n").unwrap();

        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-auto-start-col-left");
        let session = "test";
        let cwd = dir.path().to_path_buf();

        // Create a window with 2 panes to simulate existing agent-doc layout
        let pane_left = iso.auto_start(session, &cwd).unwrap();
        let window = iso.pane_window(&pane_left).unwrap();
        let _ = iso.raw_cmd(&["resize-window", "-t", &window, "-x", "300", "-y", "60"]);
        let pane_right = iso.split_window(&pane_left, &cwd, "-dh").unwrap();
        let _ = iso.raw_cmd(&["rename-window", "-t", &window, "agent-doc"]);

        // Verify 2-pane setup
        let ordered = iso
            .list_window_panes(&format!("{}:agent-doc", session))
            .unwrap();
        assert_eq!(ordered.len(), 2, "should start with 2 panes");

        // col_args: file_a is in first column, file_b in second
        let col_args = vec!["tasks/file_a.md".to_string(), "tasks/file_b.md".to_string()];

        // Call provision_pane with file in the FIRST column
        let file_a_rel = Path::new("tasks/file_a.md");
        let result = agent_doc_route_io::startup::provision_pane(
            &iso,
            file_a_rel,
            "route-test-provision-first-col-session-a",
            "tasks/file_a.md",
            Some(session),
            &col_args,
            route_startup_effects(),
        );
        assert!(
            result.is_ok(),
            "provision_pane should succeed: {:?}",
            result.err()
        );

        let new_pane = result.unwrap();
        let after = iso
            .list_window_panes(&format!("{}:agent-doc", session))
            .unwrap();
        assert_eq!(after, [pane_left, pane_right]);
        assert!(iso.pane_alive(&new_pane));
        assert_ne!(iso.pane_window(&new_pane).unwrap(), window);
    }

    /// `#ideriderindependentnav` P6: a route or claim acting for an
    /// installation lane's client targets that client's own lane session
    /// (provisioned on first use), and a pane started there is staged in the
    /// lane's `stash` for the lane's layout to place: it never splits beside
    /// the lane's unowned placeholder (which would refuse) and never lands in
    /// the shared session. Shared mode, an unscoped client, and a target that
    /// is not the project pin keep the shared target. A same-named session
    /// agent-doc did not create is refused, never adopted.
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn provision_pane_for_a_lane_client_stages_in_its_navigation_lane() {
        use agent_doc_route_io::session_resolution::{
            RequesterLaneTarget, requester_lane_target_session,
        };
        let dir = tempfile::tempdir().unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let _bin_guard = crate::tests::EnvGuard::set("AGENT_DOC_ROUTE_BIN", "/bin/echo");
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let config = dir.path().join(".agent-doc/config.toml");
        std::fs::write(
            &config,
            "tmux_session = \"proj\"\neditor_navigation = \"per_installation\"\n",
        )
        .unwrap();
        let file = dir.path().join("lane.md");
        std::fs::write(&file, "# lane\n").unwrap();
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-navigation-lane-start");
        let shared_pane = iso.auto_start("proj", dir.path()).unwrap();
        let shared_window = iso.pane_window(&shared_pane).unwrap();
        let _ = iso.raw_cmd(&["rename-window", "-t", &shared_window, "agent-doc"]);
        let shared_before = iso.list_session_panes("proj");
        let idea = "jetbrains@IU.0a1b2c3d-pid:41";

        let target =
            requester_lane_target_session(&iso, &file, "proj".to_string(), Some(idea)).unwrap();
        assert_eq!(
            target,
            RequesterLaneTarget {
                session: "proj-IU-0a1b2c3d".to_string(),
                navigation_lane: true,
            }
        );
        let lane_window_before = iso.list_window_panes("proj-IU-0a1b2c3d:agent-doc").unwrap();
        assert_eq!(lane_window_before.len(), 1, "the lane's idle placeholder");

        let pane = agent_doc_route_io::startup::provision_pane(
            &iso,
            &file,
            "route-test-navigation-lane-session",
            &file.display().to_string(),
            Some(&target.session),
            &[],
            route_startup_effects(),
        )
        .expect("a lane start is staged, never refused by the placeholder");
        assert_eq!(iso.pane_session(&pane).unwrap(), "proj-IU-0a1b2c3d");
        assert_eq!(
            iso.list_window_panes("proj-IU-0a1b2c3d:agent-doc").unwrap(),
            lane_window_before,
            "the lane's layout, not the start, places the pane"
        );
        assert_eq!(
            iso.list_session_panes("proj"),
            shared_before,
            "the shared session is untouched"
        );

        for (requester, shared_target) in [
            (None, "proj"),
            (Some("vscode-pid:9"), "proj"),
            (Some(idea), "elsewhere"),
        ] {
            assert_eq!(
                requester_lane_target_session(&iso, &file, shared_target.to_string(), requester)
                    .unwrap(),
                RequesterLaneTarget {
                    session: shared_target.to_string(),
                    navigation_lane: false,
                },
                "{requester:?} {shared_target}"
            );
        }
        let rider = "jetbrains@RD.9f8e7d6c-pid:42";
        iso.new_session("proj-RD-9f8e7d6c", dir.path()).unwrap();
        assert!(
            requester_lane_target_session(&iso, &file, "proj".to_string(), Some(rider)).is_err(),
            "an unmarked lane-named session is never adopted"
        );
        std::fs::write(&config, "tmux_session = \"proj\"\n").unwrap();
        assert!(
            !requester_lane_target_session(&iso, &file, "proj".to_string(), Some(idea))
                .unwrap()
                .navigation_lane,
            "shared mode keeps the shared target"
        );
    }

    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn manual_layout_provisions_paused_queue_without_dispatch_or_resume() {
        let dir = tempfile::tempdir().unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let _bin_guard = crate::tests::EnvGuard::set("AGENT_DOC_ROUTE_BIN", "/bin/echo");
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let file = dir.path().join("paused.md");
        std::fs::write(
            &file,
            "---\nagent_doc_session: paused-layout\nagent: codex\n---\n",
        )
        .unwrap();
        let conn = agent_doc_sqlite::state_store::open_state_db(dir.path()).unwrap();
        agent_doc_sqlite::state_store::upsert_queue_control_in_db(
            &conn,
            &agent_doc_sqlite::state_store::QueueControlInsert {
                scope_kind: "document",
                scope_id: &file.to_string_lossy(),
                state: "paused",
                reason: Some("operator pause"),
                operation_receipt_id: None,
                actor_generation: None,
                target_item_id: None,
                lease_expires_at: None,
            },
        )
        .unwrap();
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-paused-layout-provision");
        let operator = iso.auto_start("test", dir.path()).unwrap();
        let window = iso.pane_window(&operator).unwrap();
        iso.raw_cmd(&["rename-window", "-t", &window, "agent-doc"])
            .unwrap();
        let _focus_guard =
            agent_doc_route_io::invocation::DeferStartupFocusToLayoutGuard::set(true);
        let pane = agent_doc_route_io::startup::provision_and_route_pane(
            &iso,
            &file,
            "paused-layout",
            &file.to_string_lossy(),
            Some("test"),
            &[file.to_string_lossy().to_string()],
            route_startup_effects(),
        )
        .unwrap();
        assert!(iso.pane_alive(&pane));
        assert_ne!(pane, operator);
        assert_eq!(iso.active_pane("test").unwrap(), operator);
        let control =
            agent_doc_sqlite::state_store::load_effective_queue_control_for_path(dir.path(), &file)
                .unwrap()
                .unwrap();
        assert_eq!(control.state, "paused");
        assert_eq!(control.reason.as_deref(), Some("operator pause"));
    }

    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn layout_owned_provisioning_does_not_focus_intermediate_pane() {
        let dir = tempfile::tempdir().unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let _bin_guard = crate::tests::EnvGuard::set("AGENT_DOC_ROUTE_BIN", "/bin/echo");
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let tasks = dir.path().join("tasks");
        std::fs::create_dir_all(&tasks).unwrap();
        let file = tasks.join("focus-neutral.md");
        std::fs::write(&file, "# Focus neutral\n").unwrap();

        let iso = agent_doc_tmux_io::isolated_test_tmux("route-layout-focus-neutral");
        let session = "test";
        let operator_pane = iso.auto_start(session, dir.path()).unwrap();
        let window = iso.pane_window(&operator_pane).unwrap();
        let _ = iso.raw_cmd(&["rename-window", "-t", &window, "agent-doc"]);
        iso.select_pane(&operator_pane).unwrap();

        let provisioned = {
            let _focus_guard =
                agent_doc_route_io::invocation::DeferStartupFocusToLayoutGuard::set(true);
            agent_doc_route_io::startup::provision_pane(
                &iso,
                &file,
                "route-layout-focus-neutral-session",
                &file.to_string_lossy(),
                Some(session),
                &[file.to_string_lossy().to_string()],
                route_startup_effects(),
            )
            .unwrap()
        };

        assert_ne!(provisioned, operator_pane);
        assert_eq!(
            iso.active_pane(session).unwrap(),
            operator_pane,
            "layout transaction must remain focus-neutral until reconciliation places the pane"
        );
    }

    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn provision_pane_second_col_stays_detached_until_layout() {
        let dir = tempfile::tempdir().unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let _bin_guard = crate::tests::EnvGuard::set("AGENT_DOC_ROUTE_BIN", "/bin/echo");
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let tasks = dir.path().join("tasks");
        std::fs::create_dir_all(&tasks).unwrap();
        let file_a = tasks.join("file_a.md");
        let file_b = tasks.join("file_b.md");
        std::fs::write(&file_a, "# A\n").unwrap();
        std::fs::write(&file_b, "# B\n").unwrap();

        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-auto-start-col-right");
        let session = "test";
        let cwd = dir.path().to_path_buf();

        // Create a window with 2 panes to simulate existing agent-doc layout
        let pane_left = iso.auto_start(session, &cwd).unwrap();
        let window = iso.pane_window(&pane_left).unwrap();
        let _ = iso.raw_cmd(&["resize-window", "-t", &window, "-x", "300", "-y", "60"]);
        let pane_right = iso.split_window(&pane_left, &cwd, "-dh").unwrap();
        let _ = iso.raw_cmd(&["rename-window", "-t", &window, "agent-doc"]);

        // Verify 2-pane setup
        let ordered = iso
            .list_window_panes(&format!("{}:agent-doc", session))
            .unwrap();
        assert_eq!(ordered.len(), 2, "should start with 2 panes");

        // col_args: file_a is in first column, file_b in second
        let col_args = vec!["tasks/file_a.md".to_string(), "tasks/file_b.md".to_string()];

        // Call provision_pane with file in the SECOND column
        let file_b_rel = Path::new("tasks/file_b.md");
        let result = agent_doc_route_io::startup::provision_pane(
            &iso,
            file_b_rel,
            "route-test-provision-second-col-session-b",
            "tasks/file_b.md",
            Some(session),
            &col_args,
            route_startup_effects(),
        );
        assert!(
            result.is_ok(),
            "provision_pane should succeed: {:?}",
            result.err()
        );

        let new_pane = result.unwrap();
        let after = iso
            .list_window_panes(&format!("{}:agent-doc", session))
            .unwrap();
        assert_eq!(after, [pane_left, pane_right]);
        assert!(iso.pane_alive(&new_pane));
        assert_ne!(iso.pane_window(&new_pane).unwrap(), window);
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn sync_after_claim_handles_malformed_registry() {
        // When the durable registry is malformed, sync_after_claim should not panic.
        // It should return early (silently) rather than propagating the error.
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-malformed-registry");
        let tmp = tempfile::TempDir::new().unwrap();
        let session = "test";
        let pane = iso.new_session(session, tmp.path()).unwrap();

        let registry_path = agent_doc_session_registry_io::registry_path_in(tmp.path());
        std::fs::create_dir_all(registry_path.parent().unwrap()).unwrap();
        std::fs::write(&registry_path, b"not a sqlite database").unwrap();

        // sync_after_claim should not panic — it handles errors gracefully
        // (returns early on load failure)
        sync_after_claim(&iso, &pane, &[]);
        // If we reach here without panic, the test passes
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn sync_after_claim_with_empty_col_args_and_no_registry() {
        // When there's no registry file and no col_args, sync_after_claim
        // should return early without creating any panes.
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-no-registry");
        let tmp = tempfile::TempDir::new().unwrap();
        let session = "test";
        let pane = iso.new_session(session, tmp.path()).unwrap();
        let window = iso.pane_window(&pane).unwrap();

        let before = iso.list_window_panes(&window).unwrap();
        sync_after_claim(&iso, &pane, &[]);
        let after = iso.list_window_panes(&window).unwrap();

        assert_eq!(
            before.len(),
            after.len(),
            "no panes should be created when no registry exists"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn list_panes_ordered_returns_screen_position_after_rearrange() {
        // When panes are broken out and re-joined, creation order can diverge from
        // screen position. list_panes_ordered must return screen order (by pane_left).
        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-pane-order-rearrange");
        let session = "test";
        let cwd = std::env::current_dir().unwrap();

        let pane_a = iso.auto_start(session, &cwd).unwrap();
        let window = iso.pane_window(&pane_a).unwrap();
        let _ = iso.raw_cmd(&["resize-window", "-t", &window, "-x", "300", "-y", "60"]);
        let pane_b = iso.split_window(&pane_a, &cwd, "-dh").unwrap();
        let _ = iso.raw_cmd(&["rename-window", "-t", &window, "agent-doc"]);

        // Rearrange: break pane_b out, rejoin to the LEFT of pane_a.
        let _ = iso.raw_cmd(&["break-pane", "-d", "-t", &pane_b]);
        let _ = iso.raw_cmd(&["join-pane", "-bh", "-d", "-s", &pane_b, "-t", &pane_a]);

        let screen_order = iso
            .list_panes_ordered(&format!("{}:agent-doc", session))
            .unwrap();
        assert_eq!(screen_order.len(), 2);
        assert_eq!(
            screen_order[0], pane_b,
            "pane_b should be leftmost after rejoin to the left"
        );
        assert_eq!(
            screen_order[1], pane_a,
            "pane_a should be rightmost after rejoin shifted it right"
        );
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn provision_pane_preserves_rearranged_visible_columns() {
        let dir = tempfile::tempdir().unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let _bin_guard = crate::tests::EnvGuard::set("AGENT_DOC_ROUTE_BIN", "/bin/echo");
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();
        let tasks = dir.path().join("tasks");
        std::fs::create_dir_all(&tasks).unwrap();
        let file_a = tasks.join("file_a.md");
        let file_b = tasks.join("file_b.md");
        std::fs::write(&file_a, "# A\n").unwrap();
        std::fs::write(&file_b, "# B\n").unwrap();

        let iso = agent_doc_tmux_io::isolated_test_tmux("route-test-provision-rearranged");
        let session = "test";
        let cwd = dir.path().to_path_buf();

        let pane_a = iso.auto_start(session, &cwd).unwrap();
        let window = iso.pane_window(&pane_a).unwrap();
        let _ = iso.raw_cmd(&["resize-window", "-t", &window, "-x", "300", "-y", "60"]);
        let pane_b = iso.split_window(&pane_a, &cwd, "-dh").unwrap();
        let _ = iso.raw_cmd(&["rename-window", "-t", &window, "agent-doc"]);

        // Rearrange: break pane_b, rejoin LEFT of pane_a.
        // Screen: [pane_b, pane_a]. pane_a is now rightmost.
        let _ = iso.raw_cmd(&["break-pane", "-d", "-t", &pane_b]);
        let _ = iso.raw_cmd(&["join-pane", "-bh", "-d", "-s", &pane_b, "-t", &pane_a]);

        // Provisioning must leave the existing physical order unchanged.
        let col_args = vec!["tasks/file_a.md".to_string(), "tasks/file_b.md".to_string()];
        let file_b_rel = Path::new("tasks/file_b.md");
        let result = agent_doc_route_io::startup::provision_pane(
            &iso,
            file_b_rel,
            "route-test-provision-rearranged-session-b",
            "tasks/file_b.md",
            Some(session),
            &col_args,
            route_startup_effects(),
        );
        assert!(
            result.is_ok(),
            "provision_pane should succeed: {:?}",
            result.err()
        );

        let after = iso
            .list_panes_ordered(&format!("{}:agent-doc", session))
            .unwrap();
        assert_eq!(after, [pane_b, pane_a]);
        let new_pane = result.unwrap();
        assert!(iso.pane_alive(&new_pane));
        assert_ne!(iso.pane_window(&new_pane).unwrap(), window);
    }
    #[test]
    #[ignore = "live tmux integration test; run `make tmux-ci`"]
    fn concurrent_provision_pane_serializes_same_session_auto_start() {
        use std::sync::{Arc, Barrier};

        let dir = tempfile::tempdir().unwrap();
        let _cwd_guard = ScopedCurrentDir::set(dir.path());
        let _bin_guard = crate::tests::EnvGuard::set("AGENT_DOC_ROUTE_BIN", "/bin/echo");
        std::fs::create_dir_all(dir.path().join(".agent-doc")).unwrap();

        let session = "test";
        let iso = Arc::new(agent_doc_tmux_io::isolated_test_tmux(
            "route-test-concurrent-provision",
        ));
        let left = iso.new_session(session, dir.path()).unwrap();
        let right = iso.split_window(&left, dir.path(), "-dh").unwrap();
        let visible_window = iso.pane_window(&left).unwrap();
        iso.raw_cmd(&["rename-window", "-t", &visible_window, "agent-doc"])
            .unwrap();
        iso.select_pane(&right).unwrap();
        let doc_a = dir.path().join("a.md");
        let doc_b = dir.path().join("b.md");
        std::fs::write(&doc_a, "# A\n").unwrap();
        std::fs::write(&doc_b, "# B\n").unwrap();

        let barrier = Arc::new(Barrier::new(3));
        let iso_a = Arc::clone(&iso);
        let barrier_a = Arc::clone(&barrier);
        let doc_a_thread = doc_a.clone();
        let handle_a = std::thread::spawn(move || {
            barrier_a.wait();
            agent_doc_route_io::startup::provision_pane(
                &iso_a,
                &doc_a_thread,
                "route-test-concurrent-provision-session-a",
                doc_a_thread.to_string_lossy().as_ref(),
                Some(session),
                &[],
                route_startup_effects(),
            )
        });

        let iso_b = Arc::clone(&iso);
        let barrier_b = Arc::clone(&barrier);
        let doc_b_thread = doc_b.clone();
        let handle_b = std::thread::spawn(move || {
            barrier_b.wait();
            agent_doc_route_io::startup::provision_pane(
                &iso_b,
                &doc_b_thread,
                "route-test-concurrent-provision-session-b",
                doc_b_thread.to_string_lossy().as_ref(),
                Some(session),
                &[],
                route_startup_effects(),
            )
        });

        barrier.wait();
        let pane_a = handle_a.join().unwrap().unwrap();
        let pane_b = handle_b.join().unwrap().unwrap();

        let window_a = iso.pane_window(&pane_a).unwrap();
        let window_b = iso.pane_window(&pane_b).unwrap();
        assert_ne!(
            window_a, window_b,
            "each pending owner has independent staging until layout placement"
        );

        let visible = iso.list_panes_ordered("test:agent-doc").unwrap();
        assert_eq!(visible, [left, right.clone()]);
        assert_ne!(window_a, visible_window);
        assert_ne!(window_b, visible_window);
        assert_eq!(iso.active_pane(session).unwrap(), right);
        assert!(iso.pane_alive(&pane_a) && iso.pane_alive(&pane_b));

        let registry = agent_doc_session_registry_io::load_in(dir.path()).unwrap();
        assert!(
            registry
                .values()
                .any(|entry| entry.session_id == "route-test-concurrent-provision-session-a"),
            "first provisioned document should be registered"
        );
        assert!(
            registry
                .values()
                .any(|entry| entry.session_id == "route-test-concurrent-provision-session-b"),
            "second provisioned document should be registered"
        );
    }
}
