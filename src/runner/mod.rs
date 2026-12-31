pub mod act;
pub mod podman;
pub mod qemu_ssh;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::Command;

use crate::config::Target;

/// Receives each output line of a job as it arrives.
type LogSink = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Clone, Default)]
pub struct Logger {
    sink: Option<LogSink>,
}

impl Logger {
    pub fn new(sink: impl Fn(&str) + Send + Sync + 'static) -> Self {
        Self {
            sink: Some(Arc::new(sink)),
        }
    }

    pub fn line(&self, line: &str) {
        if let Some(sink) = &self.sink {
            sink(line);
        }
    }
}

pub struct JobSpec<'a> {
    pub repo: &'a Path,
    pub target_name: &'a str,
    pub target: &'a Target,
    pub output_dir: &'a Path,
    pub secrets: &'a BTreeMap<String, String>,
    pub secrets_file: Option<&'a Path>,
    pub logger: Logger,
}

#[derive(Debug)]
pub struct RunOutcome {
    pub success: bool,
    pub error: Option<String>,
    pub timed_out: bool,
}

impl RunOutcome {
    pub fn fail(message: impl Into<String>) -> Self {
        Self {
            success: false,
            error: Some(message.into()),
            timed_out: false,
        }
    }
}

#[async_trait]
pub trait Runner: Send + Sync {
    async fn run(&self, job: &JobSpec<'_>) -> RunOutcome;
}

pub fn runner_for(engine: &str) -> Result<Box<dyn Runner>, String> {
    match engine {
        "podman" | "podman-cross" => Ok(Box::new(podman::PodmanRunner)),
        "qemu-ssh" => Ok(Box::new(qemu_ssh::QemuSshRunner)),
        other => Err(format!(
            "unknown engine '{other}' (use podman, podman-cross or qemu-ssh)"
        )),
    }
}

async fn read_lines<R: AsyncRead + Unpin>(stream: Option<R>, logger: &Logger) -> std::io::Result<()> {
    let Some(stream) = stream else {
        return Ok(());
    };
    let mut lines = BufReader::new(stream).lines();
    while let Some(line) = lines.next_line().await? {
        logger.line(&line);
    }
    Ok(())
}

/// Run a command with a live per-line log and a hard timeout. On timeout the
/// child is killed and dropped (`kill_on_drop`).
pub async fn exec(mut cmd: Command, timeout_secs: u64, logger: &Logger) -> RunOutcome {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let program = cmd.as_std().get_program().to_string_lossy().into_owned();
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return RunOutcome::fail(format!("failed to start {program}: {e}")),
    };
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let run = async {
        let (ro, re) = tokio::join!(
            read_lines(stdout, logger),
            read_lines(stderr, logger),
        );
        let status = child.wait().await;
        (ro.and(re), status)
    };

    let result = tokio::time::timeout(Duration::from_secs(timeout_secs), run).await;
    match result {
        Err(_) => {
            let _ = child.start_kill();
            RunOutcome {
                success: false,
                error: Some(format!("timed out after {timeout_secs}s")),
                timed_out: true,
            }
        }
        Ok((Err(e), _)) => RunOutcome::fail(format!("failed to read {program} output: {e}")),
        Ok((_, Err(e))) => RunOutcome::fail(format!("failed to run {program}: {e}")),
        Ok((_, Ok(status))) => {
            if status.success() {
                RunOutcome {
                    success: true,
                    error: None,
                    timed_out: false,
                }
            } else {
                let code = status
                    .code()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "signal".to_string());
                RunOutcome {
                    success: false,
                    error: Some(format!("exit code {code}")),
                    timed_out: false,
                }
            }
        }
    }
}

/// Keep the tail of a log plus earlier lines that name an error.
pub fn trim_logs(text: &str, max_tail_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= max_tail_lines {
        return text.trim_end().to_string();
    }
    let tail_start = lines.len() - max_tail_lines;
    let mut picked: Vec<&str> = Vec::new();
    let mut budget = 40usize;
    for line in &lines[..tail_start] {
        if budget == 0 {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if lower.contains("error:")
            || lower.contains("error[")
            || lower.contains("failed")
            || lower.contains("panicked")
            || lower.contains("fatal:")
        {
            picked.push(line);
            budget -= 1;
        }
    }
    let mut out = picked.join("\n");
    if !out.is_empty() {
        out.push_str("\n...\n");
    }
    out.push_str(&lines[tail_start..].join("\n"));
    out.trim_end().to_string()
}

pub fn uid() -> u32 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Uid:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(1000)
}

pub fn podman_socket_path() -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR") {
        Some(dir) => PathBuf::from(dir).join("podman/podman.sock"),
        None => PathBuf::from(format!("/run/user/{}/podman/podman.sock", uid())),
    }
}

pub fn podman_socket() -> String {
    format!("unix://{}", podman_socket_path().display())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_keeps_tail_and_error_lines() {
        let mut text = String::new();
        for i in 0..120 {
            text.push_str(&format!("line {i}\n"));
        }
        text.push_str("error: something broke\n");
        for i in 120..200 {
            text.push_str(&format!("tail {i}\n"));
        }
        let out = trim_logs(&text, 20);
        assert!(out.contains("error: something broke"));
        assert!(out.contains("tail 199"));
        assert!(!out.contains("line 0\n"));
    }

    #[test]
    fn trim_returns_short_logs_unchanged() {
        assert_eq!(trim_logs("a\nb\n\n", 10), "a\nb");
    }
}
