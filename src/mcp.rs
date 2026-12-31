use std::fs;
use std::path::PathBuf;

use rmcp::{
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{Implementation, ServerCapabilities, ServerConfig},
    schemars, tool, tool_handler, tool_router, ServerHandler, ServiceExt,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::artifacts::{self, Artifact};
use crate::cli::{doctor_report, init_repo, run_pipeline, RunOptions};
use crate::config;
use crate::verify;

#[derive(Debug, Clone)]
pub struct KilnMcp {
    tool_router: ToolRouter<Self>,
}

impl KilnMcp {
    pub fn new() -> Self {
        Self {
            tool_router: Self::tool_router(),
        }
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct RunRequest {
    /// Path to the target repository that holds kiln.toml.
    pub repo_path: String,
    /// Target names to run. Empty or ["all"] runs every configured target.
    #[serde(default)]
    pub targets: Vec<String>,
    /// true forces minisign signing, false disables it. Omit to use kiln.toml.
    pub sign: Option<bool>,
    /// Workflow file that overrides kiln.toml and runs through act.
    pub workflow: Option<String>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ListRequest {
    /// Path to the target repository that holds kiln.toml.
    pub repo_path: String,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct LogsRequest {
    /// Path to the target repository that holds kiln.toml.
    pub repo_path: String,
    /// Trailing lines to return. Default: 200.
    pub tail_lines: Option<u32>,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct InitRequest {
    /// Path to the target repository.
    pub repo_path: String,
    /// Overwrite an existing kiln.toml.
    #[serde(default)]
    pub force: bool,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct VerifyRequest {
    /// Path to the target repository that holds kiln.toml.
    pub repo_path: String,
    /// Target names to verify. Empty or ["all"] verifies every delivered target.
    #[serde(default)]
    pub targets: Vec<String>,
    /// minisign public key file. Omit to use KILN_MINISIGN_PUBKEY or ~/.minisign/minisign.pub.
    pub pubkey: Option<String>,
}

fn init_json(repo_path: &str, force: bool) -> Value {
    match init_repo(&PathBuf::from(repo_path), force) {
        Ok((path, toml)) => json!({
            "status": "ok",
            "path": path.to_string_lossy(),
            "toml": toml,
        }),
        Err(e) => json!({ "status": "error", "error": e }),
    }
}

fn tail_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

fn logs_json(repo_path: &str, tail: Option<u32>) -> Value {
    let result = (|| -> Result<(PathBuf, String), String> {
        let repo = fs::canonicalize(repo_path).map_err(|e| format!("invalid repo path {repo_path}: {e}"))?;
        let (cfg, _) = config::load(&repo)?;
        let path = repo.join(&cfg.project.output_dir).join("last-run.log");
        let text = fs::read_to_string(&path).map_err(|_| "no run log yet; run kiln_run first".to_string())?;
        Ok((path, text))
    })();
    match result {
        Ok((path, text)) => {
            let lines = tail.unwrap_or(200) as usize;
            json!({
                "status": "ok",
                "path": path.to_string_lossy(),
                "log": tail_lines(&text, lines),
            })
        }
        Err(e) => json!({ "status": "error", "error": e, "log": "" }),
    }
}

fn to_json<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value)
        .unwrap_or_else(|e| format!("{{\"status\":\"error\",\"error\":\"cannot encode report: {e}\"}}"))
}

fn list_artifacts_json(repo_path: &str) -> Value {
    let result = (|| -> Result<(String, Vec<Artifact>), String> {
        let repo = fs::canonicalize(repo_path).map_err(|e| format!("invalid repo path {repo_path}: {e}"))?;
        let (cfg, _) = config::load(&repo)?;
        let list = artifacts::list(&repo, &cfg.project.output_dir)?;
        Ok((cfg.project.name, list))
    })();

    match result {
        Ok((project, list)) => json!({ "status": "ok", "project": project, "artifacts": list }),
        Err(e) => json!({ "status": "error", "error": e, "artifacts": [] }),
    }
}

#[tool_router]
impl KilnMcp {
    #[tool(
        description = "Run the kiln pipeline for a repository. Returns compact JSON: status, duration_ms, artifacts (target, path, sha256, signed) and logs_tail on error."
    )]
    async fn kiln_run(&self, Parameters(req): Parameters<RunRequest>) -> String {
        let report = run_pipeline(RunOptions {
            repo: PathBuf::from(req.repo_path),
            targets: req.targets,
            sign: req.sign,
            workflow: req.workflow,
            stream_logs: false,
        })
        .await;
        to_json(&report)
    }

    #[tool(description = "List the artifacts delivered by kiln for a repository, with SHA-256 hashes and sizes.")]
    async fn kiln_list_artifacts(&self, Parameters(req): Parameters<ListRequest>) -> String {
        list_artifacts_json(&req.repo_path).to_string()
    }

    #[tool(description = "Check host prerequisites for kiln: podman, podman.socket, rootless mode, act, minisign, local images and /dev/kvm.")]
    async fn kiln_doctor(&self) -> String {
        to_json(&doctor_report().await)
    }

    #[tool(description = "Return the tail of the log saved by the last kiln_run for a repository.")]
    async fn kiln_logs(&self, Parameters(req): Parameters<LogsRequest>) -> String {
        logs_json(&req.repo_path, req.tail_lines).to_string()
    }

    #[tool(description = "Create kiln.toml from the repository layout (Rust, Node or GitHub workflow). Returns the written path and TOML.")]
    async fn kiln_init(&self, Parameters(req): Parameters<InitRequest>) -> String {
        init_json(&req.repo_path, req.force).to_string()
    }

    #[tool(description = "Verify delivered artifacts of a repository: SHA256SUMS.txt hashes and coverage, and minisign signatures when a public key is available.")]
    async fn kiln_verify(&self, Parameters(req): Parameters<VerifyRequest>) -> String {
        let pubkey = req.pubkey.map(PathBuf::from);
        let report = verify::verify(&PathBuf::from(&req.repo_path), &req.targets, pubkey).await;
        to_json(&report)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for KilnMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("kiln", env!("CARGO_PKG_VERSION")))
            .with_instructions(
                "Local CI runner on rootless Podman. kiln_init writes kiln.toml from the repository layout; kiln_run builds a repository and returns artifacts; kiln_list_artifacts lists delivered artifacts; kiln_logs returns the tail of the last run log; kiln_verify checks hashes and signatures; kiln_doctor checks the host tools.",
            )
    }
}

pub async fn serve() -> Result<(), String> {
    let server = KilnMcp::new();
    let service = server
        .serve(rmcp::transport::stdio())
        .await
        .map_err(|e| e.to_string())?;
    service.waiting().await.map_err(|e| e.to_string())?;
    Ok(())
}
