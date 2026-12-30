//! Runs a child process in its own group, with a time limit and cancellation.

use anyhow::{Context, Result};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(40);
const GRACE: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Outcome {
    Exited(i32),
    TimedOut,
    Cancelled,
}

pub struct Files<'a> {
    pub stdin: Option<&'a Path>,
    pub stdout: &'a Path,
    pub stderr: &'a Path,
}

pub fn run(mut command: Command, files: Files, timeout: Duration, cancel: &AtomicBool) -> Result<Outcome> {
    let program = command.get_program().to_string_lossy().into_owned();
    let open = |path: &Path| File::options().create(true).append(true).open(path);
    command
        .stdin(match files.stdin {
            Some(path) => Stdio::from(File::open(path)?),
            None => Stdio::null(),
        })
        .stdout(open(files.stdout)?)
        .stderr(open(files.stderr)?)
        .process_group(0);
    let mut child = command.spawn().with_context(|| format!("Couldn't start `{program}`"))?;
    let group = child.id() as libc::pid_t;
    let started = Instant::now();

    let stopped = loop {
        if has_exited(group) {
            break None;
        }
        if cancel.load(Ordering::SeqCst) {
            break Some(Outcome::Cancelled);
        }
        if started.elapsed() >= timeout {
            break Some(Outcome::TimedOut);
        }
        std::thread::sleep(POLL);
    };

    if stopped.is_some() {
        signal_group(group, libc::SIGTERM);
        let asked = Instant::now();
        while !has_exited(group) && asked.elapsed() < GRACE {
            std::thread::sleep(POLL);
        }
    }
    // The leader hasn't been reaped yet, so its group ID can't belong to anyone else.
    // This also stops anything it left running, such as a dev server.
    signal_group(group, libc::SIGKILL);
    let status = child.wait()?;
    Ok(stopped.unwrap_or_else(|| Outcome::Exited(status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))))
}

/// Whether the child has exited, without reaping it.
fn has_exited(pid: libc::pid_t) -> bool {
    // SAFETY: `info` is a valid, zeroed siginfo_t that waitid may write to.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
        libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, flags) == 0 && info.si_pid() == pid
    }
}

fn signal_group(group: libc::pid_t, signal: i32) {
    // SAFETY: plain syscall with no memory arguments. Failure means the group has already gone.
    unsafe {
        libc::killpg(group, signal);
    }
}

/// The last part of a log, for error messages and feedback to the next worker.
pub fn tail(path: &Path, bytes: u64) -> String {
    let read = || -> std::io::Result<String> {
        let mut file = File::open(path)?;
        let length = file.metadata()?.len();
        file.seek(SeekFrom::Start(length.saturating_sub(bytes)))?;
        let mut buffer = Vec::new();
        file.read_to_end(&mut buffer)?;
        Ok(String::from_utf8_lossy(&buffer).trim().to_string())
    };
    read().unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(script: &str, timeout: Duration) -> (Outcome, Duration) {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let mut command = Command::new("sh");
        command.args(["-c", script]);
        let started = Instant::now();
        let files = Files { stdin: None, stdout: &log, stderr: &log };
        (run(command, files, timeout, &AtomicBool::new(false)).unwrap(), started.elapsed())
    }

    #[test]
    fn reports_exit_codes() {
        assert_eq!(shell("exit 7", Duration::from_secs(5)).0, Outcome::Exited(7));
    }

    #[test]
    fn stops_the_whole_group_on_timeout() {
        let marker = tempfile::tempdir().unwrap();
        let path = marker.path().join("escaped");
        let script = format!("(sleep 1.5; touch '{}') & sleep 30", path.display());
        let (outcome, took) = shell(&script, Duration::from_millis(200));
        assert_eq!(outcome, Outcome::TimedOut);
        assert!(took < Duration::from_secs(5));
        std::thread::sleep(Duration::from_secs(2));
        assert!(!path.exists(), "a background child outlived its worker");
    }
}
