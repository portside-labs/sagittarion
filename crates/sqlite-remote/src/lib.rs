//! sag-sqlite-remote: SQLite files on an SSH host.
//!
//! Nothing is installed on the host. [`connect`] looks for Python 3.5+ there, starts a small
//! standard-library helper ([`AGENT_SOURCE`]) with `python3 -c`, sends it the helper source on stdin and
//! talks newline-delimited JSON with it over the exec channel. The helper opens the file in place (so WAL,
//! locks and journals behave as for any local program on that host) and streams results back in chunks.
//!
//! The helper keeps two connections: the main one runs the user's statements and edits, and a read-only
//! one answers the sidebar and structure view while a long query runs. Cancelling interrupts the running
//! statement out of band (`sqlite3.Connection.interrupt`).

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use base64::Engine;
use sag_core::{ConnectionConfig, Driver};
use tokio::io::AsyncReadExt;

mod driver;
mod protocol;
mod rows;

pub use driver::RemoteSqlite;
pub use protocol::{AgentClient, Diagnostics, Request};

/// The helper, run with the remote host's Python (3.5+, standard library only).
pub const AGENT_SOURCE: &str = include_str!("agent.py");

/// Finds a usable Python 3 on the host; prints `__PROBE__ python <name>`, `__PROBE__ sqlite3 <version>`
/// (no Python, but the sqlite3 CLI) or `__PROBE__ none`.
pub const PROBE_COMMAND: &str = concat!(
    "sh -c '",
    "for p in python3 python; do ",
    "if command -v \"$p\" >/dev/null 2>&1 && ",
    "\"$p\" -c \"import sys, sqlite3, json, base64, threading; sys.exit(0 if sys.version_info >= (3, 5) else 1)\" >/dev/null 2>&1; ",
    "then echo \"__PROBE__ python $p\"; exit 0; fi; ",
    "done; ",
    "if command -v sqlite3 >/dev/null 2>&1; then echo \"__PROBE__ sqlite3 $(sqlite3 -version)\"; exit 0; fi; ",
    "echo \"__PROBE__ none\"; exit 0'"
);

/// Run with `python -c`: reads the helper source as one base64 line from stdin and runs it. The helper then
/// keeps reading requests from the same stdin.
pub const BOOTSTRAP: &str =
    "import sys,base64;exec(compile(base64.b64decode(sys.stdin.buffer.readline()),'sagittarion-helper','exec'))";

const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
const READY_TIMEOUT: Duration = Duration::from_secs(30);

const INSTALL_HINT: &str = "Install python3 on the remote host (e.g. \"apt install python3\", \"dnf install python3\" or \"apk add python3\") and reconnect.";

/// What the probe found on the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// A Python 3.5+ with sqlite3: the command to run it.
    Python(String),
    /// Only the sqlite3 command line tool (its version line).
    Sqlite3Cli(String),
    None,
    /// No probe line at all: the command did not run as expected.
    Unrecognized,
}

/// Reads the probe's output (shell noise around the line is ignored).
pub fn parse_probe(stdout: &str) -> Probe {
    let Some(line) = stdout.lines().map(str::trim).find(|l| l.starts_with("__PROBE__ ")) else {
        return Probe::Unrecognized;
    };
    let mut parts = line.split_whitespace().skip(1);
    match (parts.next(), parts.next()) {
        (Some("python"), Some(p)) if is_safe_command(p) => Probe::Python(p.to_string()),
        (Some("sqlite3"), v) => Probe::Sqlite3Cli(v.unwrap_or("").to_string()),
        (Some("none"), _) => Probe::None,
        _ => Probe::Unrecognized,
    }
}

fn is_safe_command(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/'))
}

/// The command that starts the helper; `token` must be printed back in its ready line.
pub fn launch_command(interpreter: &str, token: &str) -> String {
    format!("{interpreter} -c \"{BOOTSTRAP}\" {token}")
}

/// The first line written to the helper's stdin: its source, base64 encoded.
pub fn agent_preamble() -> Vec<u8> {
    let mut line = base64::engine::general_purpose::STANDARD.encode(AGENT_SOURCE).into_bytes();
    line.push(b'\n');
    line
}

fn new_token() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

/// Opens `config.path` (a path on the SSH host; `~` expands there) through `ssh`. Honours
/// `config.read_only` (opened read-only, with `query_only`), [`sag_core::opt::CREATE`] and
/// [`sag_core::opt::FOREIGN_KEYS`].
pub async fn connect(config: &ConnectionConfig, ssh: Arc<sag_ssh::SshSession>) -> anyhow::Result<Arc<dyn Driver>> {
    if config.path.trim().is_empty() {
        bail!("Choose a database file");
    }
    let out = ssh.run(PROBE_COMMAND, PROBE_TIMEOUT).await.context("Could not run a command on the remote host")?;
    let interpreter = match parse_probe(&out.stdout) {
        Probe::Python(p) => p,
        Probe::Sqlite3Cli(v) => bail!(
            "The remote host has the sqlite3 CLI ({v}) but no Python 3, which this app needs to run its helper. {INSTALL_HINT}"
        ),
        Probe::None => bail!(
            "Python 3 was not found on the remote host. This app runs a small standard-library Python helper next to the database file. {INSTALL_HINT}"
        ),
        Probe::Unrecognized => {
            let mut msg = String::from("Could not run a shell command on the remote host.");
            let (e, o) = (out.stderr.trim(), out.stdout.trim());
            if !e.is_empty() {
                msg.push('\n');
                msg.push_str(&e.chars().take(500).collect::<String>());
            }
            if !o.is_empty() {
                msg.push_str("\nOutput: ");
                msg.push_str(&o.chars().take(500).collect::<String>());
            }
            bail!(msg)
        }
    };
    let token = new_token();
    let proc = ssh.exec(&launch_command(&interpreter, &token)).await?;
    let status = proc.status.clone();
    let diag_status = status.clone();
    let diagnostics: Diagnostics = Arc::new(move || diag_status.describe());
    let client =
        match AgentClient::start(proc.stdout, proc.stdin, &token, Some(agent_preamble()), diagnostics, READY_TIMEOUT)
            .await
        {
            Ok(c) => c,
            Err(e) => {
                status.close().await;
                return Err(e);
            }
        };
    let where_label = ssh.config().host.clone();
    let process = driver::Process::Ssh { _session: ssh, status: status.clone() };
    match RemoteSqlite::open(client, process, config, &where_label, &interpreter).await {
        Ok(d) => Ok(Arc::new(d)),
        Err(e) => {
            status.close().await;
            Err(e)
        }
    }
}

/// Runs the helper as a local child process (`python` is the interpreter, e.g. `python3`) and opens
/// `config.path` (a local path) with it. For tests and for checking the helper without an SSH host.
pub async fn connect_local_process(config: &ConnectionConfig, python: &str) -> anyhow::Result<Arc<dyn Driver>> {
    let token = new_token();
    let mut child = tokio::process::Command::new(python)
        .arg("-c")
        .arg(BOOTSTRAP)
        .arg(&token)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("Could not start {python}"))?;
    let stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let mut stderr = child.stderr.take().expect("piped stderr");
    let tail = Arc::new(parking_lot::Mutex::new(Vec::<u8>::new()));
    let t2 = tail.clone();
    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        while let Ok(n) = stderr.read(&mut buf).await {
            if n == 0 {
                break;
            }
            let mut t = t2.lock();
            t.extend_from_slice(&buf[..n]);
            if t.len() > 64 * 1024 {
                let cut = t.len() - 64 * 1024;
                t.drain(..cut);
            }
        }
    });
    let diagnostics: Diagnostics = Arc::new(move || String::from_utf8_lossy(&tail.lock()).trim().to_string());
    let client = AgentClient::start(stdout, stdin, &token, Some(agent_preamble()), diagnostics, READY_TIMEOUT).await?;
    let process = driver::Process::Local { child: Box::new(parking_lot::Mutex::new(Some(child))) };
    Ok(Arc::new(RemoteSqlite::open(client, process, config, "this computer", python).await?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_output() {
        assert_eq!(parse_probe("Welcome!\n__PROBE__ python python3\n"), Probe::Python("python3".into()));
        assert_eq!(parse_probe("  __PROBE__ python /usr/bin/python  \r\n"), Probe::Python("/usr/bin/python".into()));
        assert_eq!(
            parse_probe("__PROBE__ sqlite3 3.40.1 2022-12-28 14:03:47 df5c\n"),
            Probe::Sqlite3Cli("3.40.1".into())
        );
        assert_eq!(parse_probe("__PROBE__ none\n"), Probe::None);
        assert_eq!(parse_probe("sh: not found\n"), Probe::Unrecognized);
        // Never pass something odd to the shell.
        assert_eq!(parse_probe("__PROBE__ python py;rm\n"), Probe::Unrecognized);
    }

    #[test]
    fn launch() {
        let c = launch_command("python3", "abc");
        assert!(c.starts_with("python3 -c \"import sys,base64;") && c.ends_with("\" abc"));
        assert!(
            !BOOTSTRAP.contains('"')
                && !BOOTSTRAP.contains('$')
                && !BOOTSTRAP.contains('`')
                && !BOOTSTRAP.contains('!')
        );
        let p = agent_preamble();
        assert_eq!(p.last(), Some(&b'\n'));
        assert!(!p[..p.len() - 1].contains(&b'\n'));
        assert!(PROBE_COMMAND.starts_with("sh -c '") && PROBE_COMMAND.matches('\'').count() == 2);
    }

    /// The probe script runs as written under `sh` here (it finds this machine's python3).
    #[cfg(unix)]
    #[test]
    fn probe_runs_locally() {
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(PROBE_COMMAND.trim_start_matches("sh -c '").trim_end_matches('\''))
            .output()
            .unwrap();
        let p = parse_probe(&String::from_utf8_lossy(&out.stdout));
        assert!(matches!(p, Probe::Python(_) | Probe::Sqlite3Cli(_) | Probe::None), "{p:?}");
    }
}
