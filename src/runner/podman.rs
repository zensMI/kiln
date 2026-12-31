use async_trait::async_trait;
use tokio::process::Command;

use super::{exec, JobSpec, RunOutcome, Runner};

pub const CARGO_CACHE_VOLUME: &str = "kiln-cargo-registry";
pub const BUN_CACHE_VOLUME: &str = "kiln-bun-cache";
pub const XWIN_CACHE_VOLUME: &str = "kiln-xwin-cache";

pub struct PodmanRunner;

#[async_trait]
impl Runner for PodmanRunner {
    async fn run(&self, job: &JobSpec<'_>) -> RunOutcome {
        let script = match &job.target.cmd {
            Some(c) => c.clone(),
            None => return RunOutcome::fail("target has no cmd (set cmd or workflow in kiln.toml)"),
        };
        let image = match &job.target.image {
            Some(i) => i.clone(),
            None => return RunOutcome::fail("target has no image"),
        };

        let container = format!(
            "kiln-{}-{}",
            sanitize(job.target_name),
            crate::artifacts::now_millis()
        );

        let mut cmd = Command::new("podman");
        cmd.arg("run")
            .arg("--rm")
            .arg("--name")
            .arg(&container)
            .arg("-v")
            .arg(format!("{}:/workspace:Z", job.repo.display()))
            .arg("-w")
            .arg("/workspace")
            .arg("-v")
            .arg(format!("{CARGO_CACHE_VOLUME}:/root/.cargo/registry"))
            .arg("-v")
            .arg(format!("{BUN_CACHE_VOLUME}:/root/.bun/install/cache"))
            .arg("-v")
            .arg(format!("{XWIN_CACHE_VOLUME}:/root/.cache/cargo-xwin"))
            .arg("-e")
            .arg("CARGO_TERM_COLOR=never")
            .arg("-e")
            .arg("NO_COLOR=1");

        for (key, value) in &job.target.env {
            cmd.arg("-e").arg(format!("{key}={value}"));
        }
        // Secrets go through the child environment; only the variable name is on
        // the podman command line so values do not show up in process listings.
        for (key, value) in job.secrets {
            cmd.env(key, value);
            cmd.arg("-e").arg(key);
        }

        cmd.arg(&image).arg("bash").arg("-lc").arg(&script);
        let mut outcome = exec(cmd, job.target.timeout_secs(), &job.logger).await;

        // Killing the podman client on timeout does not stop the container; remove it by name.
        if outcome.timed_out {
            let mut rm = Command::new("podman");
            rm.arg("rm").arg("-f").arg(&container)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            let _ = rm.status().await;
            outcome.error = Some(format!(
                "{}; container {container} removed",
                outcome.error.unwrap_or_else(|| "timed out".to_string())
            ));
        }
        outcome
    }
}

fn sanitize(name: &str) -> String {
    name.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect()
}
