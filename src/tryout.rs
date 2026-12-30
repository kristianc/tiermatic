//! Lets a Claude worker run the tests before handing its work in, without giving it a shell.
//!
//! The worker gets one tool that takes no input. Claude Code starts `tiermatic relay` to provide it, which only passes
//! the request on over a socket. The run itself starts the commands, so it can also stop them when the worker ends.

use crate::check::{self, Verdict};
use crate::config::Config;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::io::{BufRead, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// How Claude Code names the tool.
pub const TOOL: &str = "mcp__tiermatic__run_checks";

pub struct Desk {
    listener: UnixListener,
    pub socket: PathBuf,
}

impl Desk {
    pub fn open(attempt: i64) -> Result<Self> {
        // Socket paths have a limit of about 100 bytes, which a path inside the repository could easily pass.
        let name = format!("tiermatic-{}-{attempt}.sock", std::process::id());
        let socket = [std::env::temp_dir(), "/tmp".into()].map(|dir| dir.join(&name));
        let socket = socket.into_iter().find(|path| path.as_os_str().len() < 100).context("No room for a socket")?;
        let _ = std::fs::remove_file(&socket);
        let listener = UnixListener::bind(&socket).with_context(|| format!("Couldn't open {}", socket.display()))?;
        listener.set_nonblocking(true)?;
        Ok(Self { listener, socket })
    }

    /// Answers requests until the worker is done. A run in progress is stopped then too.
    pub fn serve(&self, config: &Config, item: &str, copy: &Path, log: &Path, done: &AtomicBool) {
        let commands = config.commands_to_try();
        let commands: Vec<_> = commands.iter().map(String::as_str).collect();
        while !done.load(Ordering::SeqCst) {
            let Ok((mut worker, _)) = self.listener.accept() else {
                std::thread::sleep(Duration::from_millis(40));
                continue;
            };
            let answer = match check::commands(config, &commands, item, copy, log, done) {
                Ok(Verdict::Passed) => "Passed.".into(),
                Ok(Verdict::Failed(why)) => why,
                Ok(Verdict::Cancelled) => return,
                Err(error) => format!("The checks couldn't run: {error:#}"),
            };
            // The worker may have gone, which the run finds out for itself.
            let _ = worker.set_nonblocking(false).and_then(|()| worker.write_all(answer.as_bytes()));
        }
    }
}

impl Drop for Desk {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket);
    }
}

/// The Claude Code setting that starts the relay.
pub fn server(socket: &Path) -> Result<String> {
    let program = std::env::current_exe().context("Couldn't find Tiermatic's own program")?;
    Ok(json!({ "mcpServers": { "tiermatic": { "command": program, "args": ["relay", socket] } } }).to_string())
}

/// Speaks MCP on stdin and stdout.
pub fn relay(socket: &Path) -> Result<()> {
    let mut output = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        let Ok(request) = serde_json::from_str::<Value>(&line?) else { continue };
        let Some(id) = request.get("id") else { continue };
        let mut reply = json!({ "jsonrpc": "2.0", "id": id });
        match answer(&request, socket) {
            Some(result) => reply["result"] = result,
            None => reply["error"] = json!({ "code": -32601, "message": "Not supported" }),
        }
        writeln!(output, "{reply}")?;
        output.flush()?;
    }
    Ok(())
}

fn answer(request: &Value, socket: &Path) -> Option<Value> {
    Some(match request["method"].as_str()? {
        "initialize" => json!({
            "protocolVersion": request["params"]["protocolVersion"],
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "tiermatic", "version": env!("CARGO_PKG_VERSION") },
        }),
        "ping" => json!({}),
        "tools/list" => json!({ "tools": [{
            "name": "run_checks",
            "description": "Runs your task's test commands on your files as they are now, and returns why they failed or \"Passed.\"",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
        }] }),
        "tools/call" if request["params"]["name"] == "run_checks" => {
            let mut text = String::new();
            let asked = UnixStream::connect(socket).and_then(|mut run| run.read_to_string(&mut text));
            let failed = asked.is_err() || text.is_empty();
            if failed {
                text = "The checks couldn't run. Finish without them.".into();
            }
            json!({ "content": [{ "type": "text", "text": text }], "isError": failed })
        }
        _ => return None,
    })
}
