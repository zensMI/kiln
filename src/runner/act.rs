use async_trait::async_trait;
use tokio::process::Command;

use super::{exec, podman_socket, JobSpec, RunOutcome, Runner};

pub struct ActRunner;

#[async_trait]
impl Runner for ActRunner {
    async fn run(&self, job: &JobSpec<'_>) -> RunOutcome {
        let workflow = match &job.target.workflow {
            Some(w) => w.clone(),
            None => return RunOutcome::fail("target has no workflow"),
        };

        let mut cmd = Command::new("act");
        cmd.current_dir(job.repo)
            .arg("-W")
            .arg(&workflow)
            // Without --bind act copies the repo into the container and artifacts
            // written by the workflow never reach the host repository.
            .arg("--bind")
            .arg("--container-architecture")
            .arg("linux/amd64")
            .env("DOCKER_HOST", podman_socket());

        if let Some(path) = job.secrets_file {
            if path.is_file() {
                cmd.arg("--secret-file").arg(path);
            }
        }
        for (key, value) in &job.target.env {
            cmd.arg("--env").arg(format!("{key}={value}"));
        }

        exec(cmd, job.target.timeout_secs(), &job.logger).await
    }
}
