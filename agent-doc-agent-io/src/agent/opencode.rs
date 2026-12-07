//! # Module: agent::opencode
//!
//! ## Spec
//! - Wraps the `opencode` CLI binary as a non-streaming `Agent` backend.
//! - Default invocation: `opencode run`.
//! - Session resumption: appends `--session <id>` when `session_id` is provided.
//! - Session forking: appends `--continue --fork` when `fork = true` and no session ID.
//! - Model override: appends `--model <m>`.
//! - Prompt delivery: passes the full agent-doc prompt as the `opencode run` message argument.
//! - `OPENCODE_CLIENT` is removed from the child process to prevent recursive harness detection.
//!
//! ## Agentic Contracts
//! - `Agent::send` blocks until the child exits; errors propagate via `anyhow::Result`.
//! - Returns `Err` if the process exits non-zero or stdout is empty.
//! - OpenCode's plain `run` output does not currently expose a stable session id in default
//!   output, so `AgentResponse.session_id` is `None`.

use agent_doc_turn_executor::opencode_launch::{default_base_args, opencode_run_args};

use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use super::{
    Agent, AgentResponse, ObservedAgent, configure_agent_child_process_group, drive_observed_child,
};

pub struct OpenCode {
    command: String,
    base_args: Vec<String>,
    env: Vec<(String, Option<String>)>,
}

impl OpenCode {
    pub fn new(command: Option<String>, base_args: Option<Vec<String>>) -> Self {
        Self {
            command: command.unwrap_or_else(|| "opencode".to_string()),
            base_args: base_args.unwrap_or_else(default_base_args),
            env: Vec::new(),
        }
    }

    /// Set environment variables to apply to the spawned `opencode` child process.
    /// Values must already be expanded. A `None` value means "unset this key".
    pub fn with_env(mut self, env: Vec<(String, Option<String>)>) -> Self {
        self.env = env;
        self
    }
}

impl Agent for OpenCode {
    fn send(
        &self,
        prompt: &str,
        session_id: Option<&str>,
        fork: bool,
        model: Option<&str>,
    ) -> Result<AgentResponse> {
        let args = opencode_run_args(&self.base_args, prompt, session_id, fork, model);
        let mut cmd = super::harness_command(&self.command, &["OPENCODE_CLIENT"], &self.env)?;
        cmd.args(&args);
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        configure_agent_child_process_group(&mut cmd);

        let output = cmd.spawn()?.wait_with_output()?;
        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();

        if !output.status.success() {
            anyhow::bail!(
                "opencode command failed (status {}): {}",
                output.status,
                stderr.trim()
            );
        }

        let text = stdout.trim().to_string();
        if text.is_empty() {
            anyhow::bail!("Empty response from OpenCode");
        }

        if !stderr.trim().is_empty() {
            eprintln!("[agent] opencode stderr: {}", stderr.trim());
        }

        Ok(AgentResponse {
            text,
            session_id: None,
        })
    }
}

/// OpenCode 2 uses a shared background server by default. Start queue workers
/// with a private server so the worker's own environment reaches its tools.
pub fn supports_standalone(mut command: Command) -> Result<bool> {
    let output = command
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .context("read OpenCode CLI version")?;
    if !output.status.success() {
        bail!(
            "OpenCode --version failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let major = stdout
        .split_whitespace()
        .find_map(|part| {
            part.trim_start_matches('v')
                .split_once('.')?
                .0
                .parse::<u32>()
                .ok()
        })
        .context("unrecognized OpenCode --version output")?;
    Ok(major >= 2)
}

impl ObservedAgent for OpenCode {
    fn send_observed(
        &self,
        prompt: &str,
        model: Option<&str>,
        on_event: &mut dyn FnMut(&str),
    ) -> Result<AgentResponse> {
        let command = || super::harness_command(&self.command, &["OPENCODE_CLIENT"], &self.env);
        let mut args = self.base_args.clone();
        args.extend(["--format".into(), "json".into()]);
        if supports_standalone(command()?)? {
            args.push("--standalone".into());
        }
        if let Some(model) = model {
            args.extend(["--model".into(), model.into()]);
        }
        let mut cmd = command()?;
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        configure_agent_child_process_group(&mut cmd);

        let child = cmd.spawn().context("start OpenCode worker")?;
        let output = drive_observed_child(child, prompt, on_event)?;
        let reply = parse_observed_reply(&output.stdout);
        if !output.status.success() {
            let detail = reply
                .err()
                .filter(|_| !output.stdout.trim().is_empty())
                .map(|error| error.to_string())
                .unwrap_or_else(|| output.stderr.trim().to_string());
            bail!(
                "opencode command failed (status {}): {detail}",
                output.status
            );
        }
        reply
    }
}

fn parse_observed_reply(output: &str) -> Result<AgentResponse> {
    let mut text = String::new();
    let mut message_id = None;
    let mut session_id = None;
    let mut terminal_reason = None;
    for line in output.lines().filter(|line| !line.trim().is_empty()) {
        let event: Value =
            serde_json::from_str(line).context("invalid OpenCode worker JSON event")?;
        if session_id.is_none() {
            session_id = event["sessionID"].as_str().map(str::to_owned);
        }
        match event["type"].as_str() {
            Some("error") => {
                let detail = event["error"]["data"]["message"]
                    .as_str()
                    .or(event["error"]["message"].as_str())
                    .unwrap_or("OpenCode reported a worker error");
                bail!("{detail}");
            }
            Some("tool_use" | "step_start") => {
                // Only the final assistant step can be the hand-back.
                text.clear();
                message_id = None;
                terminal_reason = None;
            }
            Some("step_finish") => {
                terminal_reason = event["part"]["reason"].as_str().map(str::to_owned);
            }
            Some("text") => {
                let part = &event["part"];
                if let Some(chunk) = part["text"].as_str() {
                    let current_message = part["messageID"].as_str();
                    if message_id.as_deref() != current_message {
                        text.clear();
                        message_id = current_message.map(str::to_owned);
                    }
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(chunk);
                }
            }
            _ => {}
        }
    }
    // Some OpenCode CLI versions can omit the final step_finish event. The
    // launcher still requires its own explicit result class before closeout.
    if let Some(reason) = terminal_reason.as_deref()
        && !matches!(reason, "stop" | "unknown")
    {
        bail!("OpenCode did not complete the turn: {reason}");
    }
    if text.trim().is_empty() {
        bail!("Empty final response from OpenCode");
    }
    Ok(AgentResponse { text, session_id })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observed_reply_uses_only_final_assistant_step() {
        let response = parse_observed_reply(
            r#"{"type":"text","sessionID":"ses_1","part":{"messageID":"m1","text":"interim"}}
{"type":"tool_use","part":{"tool":"read"}}
{"type":"step_start","part":{}}
{"type":"text","part":{"messageID":"m2","text":"final"}}
{"type":"text","part":{"messageID":"m2","text":"agent-doc-result: prose-only"}}"#,
        )
        .unwrap();
        assert_eq!(response.text, "final\nagent-doc-result: prose-only");
        assert_eq!(response.session_id.as_deref(), Some("ses_1"));
    }

    #[test]
    fn observed_reply_refuses_errors_and_incomplete_steps() {
        for output in [
            r#"{"type":"error","error":{"data":{"message":"quota exhausted"}}}"#,
            r#"{"type":"step_start","part":{}}"#,
            "not JSON",
            r#"{"type":"text","part":{"text":"truncated report"}}
{"type":"step_finish","part":{"reason":"length"}}"#,
        ] {
            assert!(parse_observed_reply(output).is_err(), "{output}");
        }
    }
}
