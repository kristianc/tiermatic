//! Adapters for the coding agents. Each one turns a worker into a command and reads back what it cost.

use crate::config::{AgentKind, Worker};
use crate::tryout;
use serde_json::Value;
use std::path::Path;
use std::process::Command;

#[derive(Debug, Default, PartialEq)]
pub struct Report {
    pub cost: Option<f64>,
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
    pub error: Option<String>,
    pub over_budget: bool,
    /// The last thing the agent said.
    pub note: Option<String>,
}

pub fn program(worker: &Worker) -> &str {
    match worker.agent {
        AgentKind::Claude => "claude",
        AgentKind::Codex => "codex",
        AgentKind::Opencode => "opencode",
        AgentKind::Command => &worker.command[0],
    }
}

/// Variables that would make a nested Claude Code think it belongs to the session that started us.
const PARENT_SESSION: [&str; 4] =
    ["CLAUDECODE", "CLAUDE_CODE_ENTRYPOINT", "CLAUDE_CODE_SESSION_ID", "CLAUDE_CODE_SSE_PORT"];

/// The prompt arrives on stdin, so it never appears in the process list or hits length limits.
pub fn command(worker: &Worker, workspace: &Path, item: &str, allowance: Option<f64>, server: Option<&str>) -> Command {
    let mut command = Command::new(program(worker));
    command.current_dir(workspace).env("PWD", workspace).env("TIERMATIC_ITEM", item);
    for name in PARENT_SESSION {
        command.env_remove(name);
    }
    match worker.agent {
        AgentKind::Claude => {
            command.args(["--print", "--output-format", "json", "--permission-mode", "acceptEdits"]);
            command.args(["--no-session-persistence", "--strict-mcp-config"]);
            if !worker.shell {
                command.arg("--restricted");
            }
            if let Some(server) = server {
                // The commands have their own time limit, so Claude Code's mustn't cut them short.
                command.args(["--mcp-config", server]).env("MCP_TOOL_TIMEOUT", "86400000");
            }
            let tools = [worker.shell.then_some("Bash"), server.map(|_| tryout::TOOL)];
            let tools: Vec<_> = tools.into_iter().flatten().collect();
            if !tools.is_empty() {
                command.args(["--allowedTools", &tools.join(",")]);
            }
            if let Some(dollars) = allowance {
                command.args(["--max-budget-usd", &format!("{dollars:.4}")]);
            }
        }
        AgentKind::Codex => {
            command.args(["exec", "--json", "--ephemeral", "--sandbox", "workspace-write"]);
        }
        AgentKind::Opencode => {
            command.args(["run", "--format", "json"]);
        }
        AgentKind::Command => {
            command.args(&worker.command[1..]);
        }
    }
    if let Some(model) = &worker.model {
        command.env("TIERMATIC_MODEL", model);
        if worker.agent != AgentKind::Command {
            command.args(["--model", model]);
        }
    }
    command.args(&worker.args);
    command
}

pub fn read(worker: &Worker, stdout: &str) -> Report {
    let mut report = match worker.agent {
        AgentKind::Claude => claude(stdout),
        AgentKind::Codex => codex(stdout),
        AgentKind::Opencode => opencode(stdout),
        AgentKind::Command => Report { note: Some(stdout.into()), ..Report::default() },
    };
    report.note = report.note.map(|note| note.trim().to_string()).filter(|note| !note.is_empty());
    if let Some(flat) = worker.cost_per_attempt {
        report.cost = Some(flat);
    } else if let (None, Some(price), true) = (report.cost, &worker.price, report.input_tokens > 0) {
        let fresh = report.input_tokens.saturating_sub(report.cached_tokens) as f64;
        let cached = report.cached_tokens as f64 * price.cached.unwrap_or(price.input);
        report.cost = Some((fresh * price.input + cached + report.output_tokens as f64 * price.output) / 1e6);
    }
    report
}

fn events(stdout: &str) -> impl Iterator<Item = Value> + '_ {
    stdout.lines().filter_map(|line| serde_json::from_str(line).ok())
}

fn count(value: &Value) -> u64 {
    value.as_u64().unwrap_or(0)
}

fn message(value: &Value) -> String {
    let text = [&value["message"], &value["data"]["message"], &value["error"]["message"], value]
        .into_iter()
        .find_map(Value::as_str)
        .map(String::from);
    match text {
        // Codex passes the provider's JSON error along as a string.
        Some(text) => match serde_json::from_str::<Value>(&text) {
            Ok(inner) if inner.is_object() => message(&inner),
            _ => text,
        },
        None => value.to_string(),
    }
}

fn claude(stdout: &str) -> Report {
    let Some(result) = events(stdout).filter(|e| e["type"] == "result").last() else {
        return Report::default();
    };
    let usage = &result["usage"];
    let cached = count(&usage["cache_read_input_tokens"]);
    let failed = result["is_error"] == true || result["subtype"].as_str().is_some_and(|s| s.starts_with("error"));
    Report {
        cost: result["total_cost_usd"].as_f64(),
        input_tokens: count(&usage["input_tokens"]) + count(&usage["cache_creation_input_tokens"]) + cached,
        cached_tokens: cached,
        output_tokens: count(&usage["output_tokens"]),
        error: failed.then(|| result["result"].as_str().or(result["subtype"].as_str()).unwrap_or("failed").into()),
        note: result["result"].as_str().filter(|_| !failed).map(String::from),
        over_budget: result["subtype"] == "error_max_budget_usd",
    }
}

fn codex(stdout: &str) -> Report {
    let mut report = Report::default();
    for event in events(stdout) {
        match event["type"].as_str() {
            Some("turn.completed") => {
                let usage = &event["usage"];
                report.input_tokens += count(&usage["input_tokens"]);
                report.cached_tokens += count(&usage["cached_input_tokens"]);
                report.output_tokens += count(&usage["output_tokens"]);
            }
            Some("item.completed") if event["item"]["type"] == "agent_message" => {
                report.note = event["item"]["text"].as_str().map(String::from);
            }
            Some("turn.failed") => report.error = Some(message(&event["error"])),
            _ => {}
        }
    }
    report
}

fn opencode(stdout: &str) -> Report {
    let mut report = Report::default();
    for event in events(stdout) {
        match event["type"].as_str() {
            Some("step_finish") => {
                let part = &event["part"];
                let tokens = &part["tokens"];
                let cached = count(&tokens["cache"]["read"]);
                if let Some(cost) = part["cost"].as_f64() {
                    report.cost = Some(report.cost.unwrap_or(0.0) + cost);
                }
                report.input_tokens += count(&tokens["input"]) + count(&tokens["cache"]["write"]) + cached;
                report.cached_tokens += cached;
                report.output_tokens += count(&tokens["output"]) + count(&tokens["reasoning"]);
            }
            Some("text") => report.note = event["part"]["text"].as_str().map(String::from),
            Some("error") => report.error = Some(message(&event["error"])),
            _ => {}
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker(yaml: &str) -> Worker {
        serde_yaml_ng::from_str(yaml).unwrap()
    }

    #[test]
    fn claude_reports_cost_and_hitting_its_cap() {
        let line = r#"{"type":"result","subtype":"error_max_budget_usd","is_error":true,"total_cost_usd":0.12,
            "usage":{"input_tokens":3,"cache_read_input_tokens":10,"output_tokens":5}}"#
            .replace('\n', "");
        let report = read(&worker("agent: claude"), &line);
        assert_eq!((report.cost, report.over_budget, report.input_tokens), (Some(0.12), true, 13));
    }

    #[test]
    fn opencode_adds_up_its_steps() {
        let step = r#"{"type":"step_finish","part":{"cost":0.01,"tokens":{"input":5,"output":2,"reasoning":1,"cache":{"read":4,"write":0}}}}"#;
        let report = read(&worker("agent: opencode"), &format!("noise\n{step}\n{step}\n"));
        assert_eq!((report.cost, report.input_tokens, report.output_tokens), (Some(0.02), 18, 6));
    }

    #[test]
    fn nested_provider_errors_are_unwrapped() {
        let line = r#"{"type":"turn.failed","error":{"message":"{\"status\":400,\"error\":{\"message\":\"no such model\"}}"}}"#;
        assert_eq!(read(&worker("agent: codex"), line).error.as_deref(), Some("no such model"));
    }

    #[test]
    fn codex_cost_comes_from_the_configured_price() {
        let line = r#"{"type":"turn.completed","usage":{"input_tokens":1000000,"cached_input_tokens":500000,"output_tokens":100000}}"#;
        let priced = worker("{ agent: codex, price: { input: 2, cached: 0.2, output: 10 } }");
        assert!((read(&priced, line).cost.unwrap() - 2.1).abs() < 1e-9);
        assert_eq!(read(&worker("agent: codex"), line).cost, None);
        assert_eq!(read(&priced, "").cost, None, "no usage must stay unknown, not free");
    }
}
