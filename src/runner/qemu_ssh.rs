use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::process::Command;

use super::{exec, JobSpec, RunOutcome, Runner};

/// Optional engine (phase 4): boots a Windows VM on demand, syncs the repo over
/// SSH, runs the target command and pulls matching artifacts back. The remote
/// login shell must accept bash commands (Windows OpenSSH with Git Bash or WSL).
/// The VM provides the toolchain, so `image` is ignored; `workflow` needs `act`
/// on the host and is not used here, so a target needs `cmd`.
pub struct QemuSshRunner;

struct Ssh {
    host: String,
    user: String,
    port: u16,
    key: PathBuf,
}

impl Ssh {
    fn command(&self, remote: &str) -> Command {
        let mut cmd = Command::new("ssh");
        cmd.arg("-o")
            .arg("BatchMode=yes")
            .arg("-o")
            .arg("StrictHostKeyChecking=accept-new")
            .arg("-p")
            .arg(self.port.to_string())
            .arg("-i")
            .arg(&self.key)
            .arg(format!("{}@{}", self.user, self.host))
            .arg(remote);
        cmd
    }

    fn bash(&self, script: &str) -> Command {
        self.command(&format!("bash -lc {}", shell_quote(script)))
    }
}

#[async_trait]
impl Runner for QemuSshRunner {
    async fn run(&self, job: &JobSpec<'_>) -> RunOutcome {
        match self.run_inner(job).await {
            Ok(outcome) => outcome,
            Err(message) => RunOutcome::fail(message),
        }
    }
}

impl QemuSshRunner {
    async fn run_inner(&self, job: &JobSpec<'_>) -> Result<RunOutcome, String> {
        let vm = &job.target.vm;
        let host = vm.host.clone().ok_or("qemu-ssh: vm.host is required")?;
        let user = vm.user.clone().unwrap_or_else(|| "kiln".to_string());
        let port = vm.port.unwrap_or(22);
        let key = vm.key.clone().ok_or("qemu-ssh: vm.key is required")?;
        let remote_dir = vm.remote_dir.clone().unwrap_or_else(|| "C:/kiln/work".to_string());
        let script = job.target.cmd.clone().ok_or("qemu-ssh: target has no cmd")?;
        let ssh = Ssh { host, user, port, key };

        let booted = vm.start_cmd.is_some();
        if let Some(start) = &vm.start_cmd {
            let mut cmd = Command::new("bash");
            cmd.arg("-lc").arg(start);
            let outcome = exec(cmd, 300, &job.logger).await;
            if !outcome.success {
                return Err(format!("vm start_cmd failed: {}", outcome.error.unwrap_or_default()));
            }
        }

        let result = self.run_on_vm(job, &ssh, &remote_dir, &script).await;

        if booted {
            if let Some(stop) = &vm.stop_cmd {
                let mut cmd = Command::new("bash");
                cmd.arg("-lc").arg(stop);
                let _ = exec(cmd, 120, &job.logger).await;
            }
        }
        result
    }

    async fn run_on_vm(
        &self,
        job: &JobSpec<'_>,
        ssh: &Ssh,
        remote_dir: &str,
        script: &str,
    ) -> Result<RunOutcome, String> {
        let wait_secs = job.target.vm.ready_timeout_secs.unwrap_or(180);
        let deadline = Instant::now() + Duration::from_secs(wait_secs);
        loop {
            let outcome = exec(ssh.command("true"), 15, &job.logger).await;
            if outcome.success {
                break;
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "ssh to {}@{} not ready after {wait_secs}s",
                    ssh.user, ssh.host
                ));
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }

        sync_up(job.repo, job.output_dir, ssh, remote_dir).await?;

        let mut remote_script = String::new();
        for (key, value) in &job.target.env {
            remote_script.push_str(&format!("export {key}={}\n", shell_quote(value)));
        }
        for (key, value) in job.secrets {
            remote_script.push_str(&format!("export {key}={}\n", shell_quote(value)));
        }
        remote_script.push_str(&format!(
            "cd {} || exit 1\n{}\n",
            shell_quote(remote_dir),
            script
        ));

        let outcome = exec(ssh.bash(&remote_script), job.target.timeout_secs(), &job.logger).await;
        if !outcome.success {
            return Ok(outcome);
        }

        if !job.target.artifacts.is_empty() {
            sync_down(job.repo, &job.target.artifacts, ssh, remote_dir).await?;
        }
        Ok(outcome)
    }
}

async fn sync_up(repo: &Path, output_dir: &Path, ssh: &Ssh, remote_dir: &str) -> Result<(), String> {
    let exclude_output = format!("--exclude=./{}", output_dir.display());
    let mut tar = Command::new("tar");
    tar.arg("czf")
        .arg("-")
        .arg("--exclude=.git")
        .arg(exclude_output)
        .arg("-C")
        .arg(repo)
        .arg(".")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut tar_child = tar.spawn().map_err(|e| format!("failed to start tar: {e}"))?;
    let mut tar_out = tar_child.stdout.take().ok_or("tar stdout unavailable")?;

    let mut ssh_cmd = ssh.bash(&format!(
        "mkdir -p {} && tar xzf - -C {}",
        shell_quote(remote_dir),
        shell_quote(remote_dir)
    ));
    ssh_cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut ssh_child = ssh_cmd.spawn().map_err(|e| format!("failed to start ssh: {e}"))?;
    let mut ssh_in = ssh_child.stdin.take().ok_or("ssh stdin unavailable")?;

    let copy = tokio::io::copy(&mut tar_out, &mut ssh_in).await;
    drop(ssh_in);
    let tar_status = tar_child.wait().await.map_err(|e| format!("tar wait failed: {e}"))?;
    let ssh_out = ssh_child
        .wait_with_output()
        .await
        .map_err(|e| format!("ssh wait failed: {e}"))?;
    copy.map_err(|e| format!("failed to upload repo: {e}"))?;
    if !tar_status.success() {
        return Err("local tar failed while uploading the repo".to_string());
    }
    if !ssh_out.status.success() {
        return Err(format!(
            "remote unpack failed: {}",
            String::from_utf8_lossy(&ssh_out.stderr).trim()
        ));
    }
    Ok(())
}

async fn sync_down(repo: &Path, patterns: &[String], ssh: &Ssh, remote_dir: &str) -> Result<(), String> {
    let globs = patterns
        .iter()
        .map(|p| shell_quote(p))
        .collect::<Vec<_>>()
        .join(" ");
    let remote_script = format!(
        "cd {dir} && shopt -s globstar nullglob && files=(); for g in {globs}; do for f in $g; do [ -f \"$f\" ] && files+=(\"$f\"); done; done; [ ${{#files[@]}} -eq 0 ] || tar czf - \"${{files[@]}}\"",
        dir = shell_quote(remote_dir)
    );
    let mut ssh_cmd = ssh.bash(&remote_script);
    ssh_cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut ssh_child = ssh_cmd.spawn().map_err(|e| format!("failed to start ssh: {e}"))?;
    let mut ssh_out = ssh_child.stdout.take().ok_or("ssh stdout unavailable")?;

    let mut tar = Command::new("tar");
    tar.arg("xzf")
        .arg("-")
        .arg("-C")
        .arg(repo)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut tar_child = tar.spawn().map_err(|e| format!("failed to start tar: {e}"))?;
    let mut tar_in = tar_child.stdin.take().ok_or("tar stdin unavailable")?;

    let copy = tokio::io::copy(&mut ssh_out, &mut tar_in).await;
    drop(tar_in);
    let ssh_status = ssh_child.wait().await.map_err(|e| format!("ssh wait failed: {e}"))?;
    let tar_out = tar_child
        .wait_with_output()
        .await
        .map_err(|e| format!("tar wait failed: {e}"))?;
    copy.map_err(|e| format!("failed to download artifacts: {e}"))?;
    if !ssh_status.success() {
        return Err("remote artifact collection failed".to_string());
    }
    if !tar_out.status.success() {
        return Err(format!(
            "local untar failed: {}",
            String::from_utf8_lossy(&tar_out.stderr).trim()
        ));
    }
    Ok(())
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
