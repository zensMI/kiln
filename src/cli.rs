use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use clap::{Args, Parser, Subcommand};
use serde::Serialize;
use tokio::process::Command;
use tokio::task::JoinSet;

use crate::artifacts::{self, Artifact};
use crate::config::{self, Config, Target};
use crate::mcp;
use crate::runner::{self, act::ActRunner, trim_logs, JobSpec, Logger, Runner};
use crate::sign;
use crate::verify;

const LINUX_IMAGE: &str = "localhost/kiln-linux:slim";
const WIN_IMAGE: &str = "localhost/kiln-win-cross:slim";
const LINUX_CONTAINERFILE: &str = include_str!("../Containerfiles/linux.Containerfile");
const WIN_CONTAINERFILE: &str = include_str!("../Containerfiles/win-cross.Containerfile");

#[derive(Debug, Parser)]
#[command(name = "kiln", version, about = "Run CI pipelines locally on rootless Podman")]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Run the pipeline for a repository and deliver its artifacts.
    Run(RunArgs),
    /// Create a kiln.toml from the repository layout.
    Init(InitArgs),
    /// Build the local Podman images.
    Images(ImagesArgs),
    /// Check podman, podman.socket, act, minisign and /dev/kvm.
    Doctor(DoctorArgs),
    /// Verify delivered artifacts: hashes and minisign signatures.
    Verify(VerifyArgs),
    /// Remove delivered artifacts, caches and local images.
    Clean(CleanArgs),
    /// Serve the MCP tools over stdio.
    Mcp,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// Target repository. Defaults to the current directory.
    #[arg(long, default_value = ".")]
    pub repo: PathBuf,
    /// Target name from kiln.toml. Repeat for several targets. Default: all.
    #[arg(long = "target", short = 't')]
    pub targets: Vec<String>,
    /// Force minisign signing for every target.
    #[arg(long, conflicts_with = "no_sign")]
    pub sign: bool,
    /// Disable minisign signing, even when kiln.toml enables it.
    #[arg(long)]
    pub no_sign: bool,
    /// Workflow file to run through act, overriding the configured command.
    #[arg(long)]
    pub workflow: Option<String>,
    /// Print the report as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct InitArgs {
    /// Target repository. Defaults to the current directory.
    #[arg(long, default_value = ".")]
    pub repo: PathBuf,
    /// Overwrite an existing kiln.toml.
    #[arg(long)]
    pub force: bool,
}

#[derive(Debug, Args)]
pub struct ImagesArgs {
    #[command(subcommand)]
    pub command: ImagesCommand,
}

#[derive(Debug, Subcommand)]
pub enum ImagesCommand {
    /// Build one or both images with podman build.
    Build(ImagesBuildArgs),
}

#[derive(Debug, Args)]
pub struct ImagesBuildArgs {
    /// linux, windows or all.
    #[arg(long, default_value = "all")]
    pub target: String,
}

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Print the report as JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Args)]
pub struct CleanArgs {
    /// Target repository. Defaults to the current directory.
    #[arg(long, default_value = ".")]
    pub repo: PathBuf,
    /// Remove the output directory and leftover staging files. Default when no flag is given.
    #[arg(long)]
    pub output: bool,
    /// Remove the Podman cache volumes.
    #[arg(long)]
    pub caches: bool,
    /// Remove the local kiln images.
    #[arg(long)]
    pub images: bool,
    /// Remove output, caches and images.
    #[arg(long)]
    pub all: bool,
}

#[derive(Debug, Args)]
pub struct VerifyArgs {
    /// Target repository. Defaults to the current directory.
    #[arg(long, default_value = ".")]
    pub repo: PathBuf,
    /// Target name to verify. Repeat for several targets. Default: all.
    #[arg(long = "target", short = 't')]
    pub targets: Vec<String>,
    /// minisign public key file. Defaults to $KILN_MINISIGN_PUBKEY or ~/.minisign/minisign.pub.
    #[arg(long)]
    pub pubkey: Option<PathBuf>,
    /// Print the report as JSON.
    #[arg(long)]
    pub json: bool,
}

pub async fn run(cli: Cli) -> i32 {
    match cli.command {
        Commands::Run(args) => cmd_run(args).await,
        Commands::Init(args) => match cmd_init(args) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("kiln init: {e}");
                1
            }
        },
        Commands::Images(args) => cmd_images(args).await,
        Commands::Doctor(args) => cmd_doctor(args).await,
        Commands::Verify(args) => cmd_verify(args).await,
        Commands::Clean(args) => cmd_clean(args).await,
        Commands::Mcp => match mcp::serve().await {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("kiln mcp: {e}");
                1
            }
        },
    }
}

async fn cmd_run(args: RunArgs) -> i32 {
    let sign = if args.sign {
        Some(true)
    } else if args.no_sign {
        Some(false)
    } else {
        None
    };
    let report = run_pipeline(RunOptions {
        repo: args.repo,
        targets: args.targets,
        sign,
        workflow: args.workflow,
        stream_logs: !args.json,
    })
    .await;
    let ok = report.status == "ok";

    if args.json {
        match serde_json::to_string_pretty(&report) {
            Ok(text) => println!("{text}"),
            Err(e) => {
                eprintln!("kiln run: cannot encode report: {e}");
                return 1;
            }
        }
    } else if ok {
        println!("ok: {} artifact(s) in {} ms", report.artifacts.len(), report.duration_ms);
        for a in &report.artifacts {
            println!(
                "  [{}] {} ({} bytes, sha256 {}){}",
                a.target,
                a.path,
                a.size,
                a.sha256,
                if a.signed { ", signed" } else { "" }
            );
        }
    } else {
        eprintln!("kiln run failed: {}", report.error.unwrap_or_default());
        if !report.logs_tail.is_empty() {
            eprintln!("{}", report.logs_tail);
        }
    }

    if ok {
        0
    } else {
        1
    }
}

async fn cmd_verify(args: VerifyArgs) -> i32 {
    let report = verify::verify(&args.repo, &args.targets, args.pubkey).await;
    let ok = report.status == "ok";
    if args.json {
        match serde_json::to_string_pretty(&report) {
            Ok(text) => println!("{text}"),
            Err(e) => {
                eprintln!("kiln verify: cannot encode report: {e}");
                return 1;
            }
        }
    } else {
        if let Some(err) = &report.error {
            eprintln!("kiln verify failed: {err}");
        }
        for t in &report.targets {
            if t.problems.is_empty() {
                println!("ok: [{}] {} file(s), {} signed", t.target, t.files, t.signed);
            } else {
                println!("error: [{}] {} file(s), {} signed", t.target, t.files, t.signed);
                for p in &t.problems {
                    println!("  {p}");
                }
            }
        }
    }
    if ok {
        0
    } else {
        1
    }
}

fn cmd_init(args: InitArgs) -> Result<(), String> {
    let (path, _) = init_repo(&args.repo, args.force)?;
    println!("wrote {}", path.display());
    Ok(())
}

/// Write `kiln.toml` from the repository layout. Returns the path and its text.
pub fn init_repo(repo: &Path, force: bool) -> Result<(PathBuf, String), String> {
    let repo = fs::canonicalize(repo).map_err(|e| format!("invalid repo path {}: {e}", repo.display()))?;
    let path = repo.join("kiln.toml");
    if path.exists() && !force {
        return Err(format!("{} already exists (use --force to overwrite)", path.display()));
    }
    let cfg = config::detect(&repo)?;
    let text = render_toml(&cfg);
    fs::write(&path, &text).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    Ok((path, text))
}

async fn cmd_clean(args: CleanArgs) -> i32 {
    let selected = args.output || args.caches || args.images || args.all;
    let output = args.output || args.all || !selected;
    let caches = args.caches || args.all;
    let images = args.images || args.all;
    let mut failed = false;

    if output {
        match clean_output(&args.repo) {
            Ok(done) => println!("{done}"),
            Err(e) => {
                eprintln!("kiln clean: {e}");
                failed = true;
            }
        }
        for dir in leftover_staging() {
            match fs::remove_dir_all(&dir) {
                Ok(()) => println!("removed {}", dir.display()),
                Err(e) => {
                    eprintln!("kiln clean: cannot remove {}: {e}", dir.display());
                    failed = true;
                }
            }
        }
    }

    if caches {
        for volume in ["kiln-cargo-registry", "kiln-bun-cache", "kiln-xwin-cache"] {
            match podman_remove(&["volume", "exists", volume], &["volume", "rm", "-f", volume]).await {
                Ok(true) => println!("removed volume {volume}"),
                Ok(false) => println!("nothing to remove: volume {volume}"),
                Err(e) => {
                    eprintln!("kiln clean: volume {volume}: {e}");
                    failed = true;
                }
            }
        }
    }

    if images {
        for tag in [LINUX_IMAGE, WIN_IMAGE] {
            match podman_remove(&["image", "exists", tag], &["rmi", "-f", tag]).await {
                Ok(true) => println!("removed image {tag}"),
                Ok(false) => println!("nothing to remove: image {tag}"),
                Err(e) => {
                    eprintln!("kiln clean: image {tag}: {e}");
                    failed = true;
                }
            }
        }
    }

    if failed {
        1
    } else {
        0
    }
}

fn clean_output(repo: &Path) -> Result<String, String> {
    let repo = fs::canonicalize(repo).map_err(|e| format!("invalid repo path {}: {e}", repo.display()))?;
    let (cfg, _) = config::load(&repo)?;
    let dir = repo.join(&cfg.project.output_dir);
    if !dir.exists() {
        return Ok(format!("nothing to remove: {}", dir.display()));
    }
    fs::remove_dir_all(&dir).map_err(|e| format!("cannot remove {}: {e}", dir.display()))?;
    Ok(format!("removed {}", dir.display()))
}

/// Staging and build context dirs left behind when a run or build was killed.
fn leftover_staging() -> Vec<PathBuf> {
    let base = std::env::temp_dir();
    let Ok(entries) = fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                return false;
            };
            name == "kiln-out" || name.starts_with("kiln-build-")
        })
        .collect();
    out.sort();
    out
}

/// Return true when the object existed and was removed, false when it was absent.
async fn podman_remove(exists_args: &[&str], remove_args: &[&str]) -> Result<bool, String> {
    let exists = Command::new("podman")
        .args(exists_args)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|e| format!("cannot run podman: {e}"))?;
    if !exists.status.success() {
        return Ok(false);
    }
    let out = Command::new("podman")
        .args(remove_args)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|e| format!("cannot run podman: {e}"))?;
    if out.status.success() {
        Ok(true)
    } else {
        let text = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if text.is_empty() {
            format!("podman exited with {}", out.status)
        } else {
            text
        })
    }
}

async fn cmd_images(args: ImagesArgs) -> i32 {
    match args.command {
        ImagesCommand::Build(build) => match images_build(&build.target).await {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("kiln images build: {e}");
                1
            }
        },
    }
}

async fn images_build(only: &str) -> Result<(), String> {
    let builds: Vec<(&str, &str)> = match only {
        "all" => vec![
            (LINUX_IMAGE, LINUX_CONTAINERFILE),
            (WIN_IMAGE, WIN_CONTAINERFILE),
        ],
        "linux" => vec![(LINUX_IMAGE, LINUX_CONTAINERFILE)],
        "windows" | "win" | "win-cross" => vec![(WIN_IMAGE, WIN_CONTAINERFILE)],
        other => return Err(format!("unknown image target '{other}' (use linux, windows or all)")),
    };

    for (tag, containerfile) in builds {
        // The build context lives on tmpfs so podman never overlays the project filesystem.
        let context = std::env::temp_dir().join(format!("kiln-build-{}", artifacts::now_millis()));
        fs::create_dir_all(&context).map_err(|e| format!("cannot create {}: {e}", context.display()))?;
        let context_guard = TempDir(context.clone());
        fs::write(context.join("Containerfile"), containerfile)
            .map_err(|e| format!("cannot write Containerfile: {e}"))?;
        println!("building {tag}");

        let mut cmd = Command::new("podman");
        cmd.current_dir(&context)
            .arg("build")
            .arg("-t")
            .arg(tag)
            .arg("-f")
            .arg(context.join("Containerfile"))
            .arg(".");
        let logger = Logger::new(|line| println!("{line}"));
        let outcome = runner::exec(cmd, 7200, &logger).await;
        drop(context_guard);

        if !outcome.success {
            return Err(format!(
                "image build failed for {tag}: {}",
                outcome.error.unwrap_or_default()
            ));
        }
        println!("built {tag}");
    }
    Ok(())
}

async fn cmd_doctor(args: DoctorArgs) -> i32 {
    let report = doctor_report().await;
    if args.json {
        match serde_json::to_string_pretty(&report) {
            Ok(text) => println!("{text}"),
            Err(e) => {
                eprintln!("kiln doctor: cannot encode report: {e}");
                return 1;
            }
        }
    } else {
        for check in &report.checks {
            let mark = if check.ok {
                "ok"
            } else if check.required {
                "MISSING"
            } else {
                "optional"
            };
            println!("[{}] {}: {}", mark, check.name, check.detail);
        }
        println!("status: {}", report.status);
    }
    if report.status == "ok" {
        0
    } else {
        1
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    pub required: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub status: String,
    pub checks: Vec<Check>,
}

pub async fn doctor_report() -> DoctorReport {
    let mut checks = Vec::new();
    probe_into(&mut checks, "podman", &["--version"], true).await;

    let socket = runner::podman_socket_path();
    let socket_check = match socket_status(&socket) {
        Ok(detail) => Check {
            name: "podman.socket".to_string(),
            ok: true,
            required: true,
            detail,
        },
        Err(detail) => Check {
            name: "podman.socket".to_string(),
            ok: false,
            required: true,
            detail,
        },
    };
    checks.push(socket_check);

    match probe("podman", &["info", "--format", "{{.Host.Security.Rootless}}"]).await {
        Ok(value) if value == "true" => checks.push(Check {
            name: "podman rootless".to_string(),
            ok: true,
            required: true,
            detail: "enabled".to_string(),
        }),
        Ok(value) => checks.push(Check {
            name: "podman rootless".to_string(),
            ok: false,
            required: true,
            detail: format!("podman reports Rootless={value}; kiln expects rootless Podman"),
        }),
        Err(e) => checks.push(Check {
            name: "podman rootless".to_string(),
            ok: false,
            required: true,
            detail: format!("cannot query podman info: {e}"),
        }),
    }

    // act and minisign are only needed by some targets, so a missing binary is not fatal.
    probe_into(&mut checks, "act", &["--version"], false).await;
    probe_into(&mut checks, "minisign", &["-v"], false).await;

    checks.push(image_check(LINUX_IMAGE).await);
    checks.push(image_check(WIN_IMAGE).await);

    let kvm = Path::new("/dev/kvm").exists();
    checks.push(Check {
        name: "/dev/kvm".to_string(),
        ok: kvm,
        required: false,
        detail: if kvm {
            "present (qemu-ssh engine usable)".to_string()
        } else {
            "missing (only needed for the qemu-ssh engine)".to_string()
        },
    });

    let ok = checks.iter().filter(|c| c.required).all(|c| c.ok);
    DoctorReport {
        status: if ok { "ok" } else { "error" }.to_string(),
        checks,
    }
}

async fn image_check(tag: &str) -> Check {
    match probe("podman", &["image", "exists", tag]).await {
        Ok(_) => Check {
            name: format!("image {tag}"),
            ok: true,
            required: false,
            detail: "present".to_string(),
        },
        Err(_) => Check {
            name: format!("image {tag}"),
            ok: false,
            required: false,
            detail: "missing; run: kiln images build".to_string(),
        },
    }
}

fn socket_status(path: &Path) -> Result<String, String> {
    if !path.exists() {
        return Err(format!(
            "{} missing; run: systemctl --user enable --now podman.socket",
            path.display()
        ));
    }
    match std::os::unix::net::UnixStream::connect(path) {
        Ok(_) => Ok(format!("{} (connectable)", path.display())),
        Err(e) => Err(format!("{} exists but connection failed: {e}", path.display())),
    }
}

async fn probe_into(checks: &mut Vec<Check>, program: &str, args: &[&str], required: bool) {
    match probe(program, args).await {
        Ok(version) => checks.push(Check {
            name: program.to_string(),
            ok: true,
            required,
            detail: version,
        }),
        Err(detail) => checks.push(Check {
            name: program.to_string(),
            ok: false,
            required,
            detail,
        }),
    }
}

async fn probe(program: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .map_err(|e| format!("not runnable: {e}"))?;
    let text = if out.stdout.is_empty() {
        String::from_utf8_lossy(&out.stderr)
    } else {
        String::from_utf8_lossy(&out.stdout)
    };
    let first = text
        .lines()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_string();
    if out.status.success() {
        Ok(if first.is_empty() { "available".to_string() } else { first })
    } else {
        Err(if first.is_empty() {
            format!("exited with {}", out.status)
        } else {
            first
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RunReport {
    pub status: String,
    pub duration_ms: u64,
    pub artifacts: Vec<Artifact>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub logs_tail: String,
}

pub struct RunOptions {
    pub repo: PathBuf,
    pub targets: Vec<String>,
    pub sign: Option<bool>,
    pub workflow: Option<String>,
    pub stream_logs: bool,
}

pub async fn run_pipeline(opts: RunOptions) -> RunReport {
    let start = Instant::now();
    let run_log = Arc::new(Mutex::new(String::new()));
    let result = run_inner(&opts, &run_log).await;
    write_last_log(&opts.repo, &run_log);
    match result {
        Ok(artifacts) => RunReport {
            status: "ok".to_string(),
            duration_ms: start.elapsed().as_millis() as u64,
            artifacts,
            error: None,
            logs_tail: String::new(),
        },
        Err((error, logs_tail)) => RunReport {
            status: "error".to_string(),
            duration_ms: start.elapsed().as_millis() as u64,
            artifacts: Vec::new(),
            error: Some(error),
            logs_tail,
        },
    }
}

/// Save the full log of this run next to the manifest for the MCP `kiln_logs` tool.
fn write_last_log(repo: &Path, log: &Mutex<String>) {
    let text = log.lock().map(|g| g.clone()).unwrap_or_default();
    if text.trim().is_empty() {
        return;
    }
    let Ok(repo) = fs::canonicalize(repo) else {
        return;
    };
    let Ok((cfg, _)) = config::load(&repo) else {
        return;
    };
    let dir = repo.join(&cfg.project.output_dir);
    if fs::create_dir_all(&dir).is_ok() {
        let _ = fs::write(dir.join("last-run.log"), text);
    }
}

struct TargetOutcome {
    name: String,
    result: Result<Vec<Artifact>, String>,
    logs: String,
}

async fn run_inner(opts: &RunOptions, run_log: &Arc<Mutex<String>>) -> Result<Vec<Artifact>, (String, String)> {
    let repo = fs::canonicalize(&opts.repo)
        .map_err(|e| (format!("invalid repo path {}: {e}", opts.repo.display()), String::new()))?;
    if !repo.is_dir() {
        return Err((format!("{} is not a directory", repo.display()), String::new()));
    }

    let (cfg, _detected) = config::load(&repo).map_err(|e| (e, String::new()))?;

    let secrets_file = cfg
        .env
        .secrets_file
        .as_ref()
        .map(|p| repo.join(p))
        .filter(|p| p.is_file());
    let secrets = match &secrets_file {
        Some(path) => config::parse_secrets(path).map_err(|e| (e, String::new()))?,
        None => BTreeMap::new(),
    };

    let names: Vec<String> = if opts.targets.is_empty() || opts.targets.iter().any(|t| t == "all") {
        cfg.targets.keys().cloned().collect()
    } else {
        opts.targets.clone()
    };
    if names.is_empty() {
        return Err(("no targets configured in kiln.toml".to_string(), String::new()));
    }
    for name in &names {
        if !cfg.targets.contains_key(name) {
            let available: Vec<&str> = cfg.targets.keys().map(|s| s.as_str()).collect();
            return Err((
                format!("unknown target '{name}' (available: {})", available.join(", ")),
                String::new(),
            ));
        }
    }

    // Targets run in parallel; each one has its own log buffer and the shared run log
    // keeps the lines prefixed by target.
    let mut set = JoinSet::new();
    for name in &names {
        let repo = repo.clone();
        let target_name = name.clone();
        let target = cfg.targets[name].clone();
        let output_dir = cfg.project.output_dir.clone();
        let secrets = secrets.clone();
        let secrets_file = secrets_file.clone();
        let sign = opts.sign;
        let workflow = opts.workflow.clone();
        let run_log = run_log.clone();
        let stream = opts.stream_logs;
        set.spawn(run_target(
            repo,
            target_name,
            target,
            output_dir,
            secrets,
            secrets_file,
            sign,
            workflow,
            run_log,
            stream,
        ));
    }

    let mut new_artifacts: Vec<Artifact> = Vec::new();
    let mut first_error: Option<(String, String)> = None;
    while let Some(joined) = set.join_next().await {
        let outcome = match joined {
            Ok(outcome) => outcome,
            Err(e) => {
                if first_error.is_none() {
                    first_error = Some((format!("target task failed: {e}"), String::new()));
                }
                continue;
            }
        };
        let TargetOutcome { name, result, logs } = outcome;
        match result {
            Ok(produced) => {
                // Record each target as soon as it is delivered, so the manifest
                // matches the files on disk even when a later target fails.
                match artifacts::write_manifest(&repo, &cfg.project.output_dir, &cfg.project.name, &produced) {
                    Ok(()) => new_artifacts.extend(produced),
                    Err(e) => {
                        if first_error.is_none() {
                            first_error = Some((format!("target '{name}': {e}"), trim_logs(&logs, 80)));
                        }
                    }
                }
            }
            Err(e) => {
                if first_error.is_none() {
                    let tail = if logs.trim().is_empty() {
                        let all = run_log.lock().map(|g| g.clone()).unwrap_or_default();
                        trim_logs(&all, 80)
                    } else {
                        format!("== {name} ==\n{}", trim_logs(&logs, 80))
                    };
                    first_error = Some((e, tail));
                }
            }
        }
    }
    if let Some(err) = first_error {
        return Err(err);
    }
    new_artifacts.sort_by(|a, b| (&a.target, &a.path).cmp(&(&b.target, &b.path)));
    Ok(new_artifacts)
}

#[allow(clippy::too_many_arguments)]
async fn run_target(
    repo: PathBuf,
    target_name: String,
    target: Target,
    output_dir: PathBuf,
    secrets: BTreeMap<String, String>,
    secrets_file: Option<PathBuf>,
    sign: Option<bool>,
    workflow: Option<String>,
    run_log: Arc<Mutex<String>>,
    stream: bool,
) -> TargetOutcome {
    let logs = Arc::new(Mutex::new(String::new()));
    let buffer = logs.clone();
    let shared = run_log;
    let log_name = target_name.clone();
    let logger = Logger::new(move |line| {
        if let Ok(mut g) = buffer.lock() {
            g.push_str(line);
            g.push('\n');
        }
        if let Ok(mut g) = shared.lock() {
            g.push_str(&format!("[{log_name}] {line}\n"));
        }
        if stream {
            eprintln!("[{log_name}] {line}");
        }
    });

    let result = run_target_inner(
        &repo,
        &target_name,
        &target,
        &output_dir,
        &secrets,
        secrets_file.as_deref(),
        sign,
        workflow.as_deref(),
        &logger,
    )
    .await;
    let logs = logs.lock().map(|g| g.clone()).unwrap_or_default();
    TargetOutcome {
        name: target_name,
        result,
        logs,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_target_inner(
    repo: &Path,
    name: &str,
    target: &Target,
    output_dir: &Path,
    secrets: &BTreeMap<String, String>,
    secrets_file: Option<&Path>,
    sign: Option<bool>,
    workflow: Option<&str>,
    logger: &Logger,
) -> Result<Vec<Artifact>, String> {
    let mut effective = target.clone();
    if let Some(workflow) = workflow {
        effective.workflow = Some(workflow.to_string());
    }

    let should_sign = sign.unwrap_or(effective.sign_minisign);
    let key = if should_sign {
        Some(sign::key_path_from_env().map_err(|e| format!("target '{name}': {e}"))?)
    } else {
        None
    };

    let use_act = workflow.is_some() || (effective.cmd.is_none() && effective.workflow.is_some());
    let runner: Box<dyn Runner> = if use_act {
        Box::new(ActRunner)
    } else {
        runner::runner_for(effective.engine()).map_err(|e| format!("target '{name}': {e}"))?
    };

    let spec = JobSpec {
        repo,
        target_name: name,
        target: &effective,
        output_dir,
        secrets,
        secrets_file,
        logger: logger.clone(),
    };
    let outcome = runner.run(&spec).await;
    if !outcome.success {
        return Err(format!(
            "target '{name}' failed: {}",
            outcome.error.unwrap_or_else(|| "unknown error".to_string())
        ));
    }

    collect_target(repo, output_dir, name, key.as_deref(), &effective.artifacts)
        .await
        .map_err(|e| format!("target '{name}': {e}"))
}

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn collect_target(
    repo: &Path,
    output_dir: &Path,
    target_name: &str,
    sign_key: Option<&Path>,
    patterns: &[String],
) -> Result<Vec<Artifact>, String> {
    if patterns.is_empty() {
        return Err("target has no artifacts patterns".to_string());
    }
    let matched = artifacts::collect_matches(repo, patterns, output_dir)?;
    if matched.is_empty() {
        return Err(format!("build succeeded but no files match {patterns:?}"));
    }

    let stage = std::env::temp_dir()
        .join("kiln-out")
        .join(format!("{}-{}", artifacts::now_millis(), target_name));
    fs::create_dir_all(&stage).map_err(|e| format!("cannot create staging dir {}: {e}", stage.display()))?;
    let _guard = TempDir(stage.clone());

    // Flatten to the target directory; a name clash gets the relative path as prefix.
    let mut used: BTreeSet<String> = BTreeSet::new();
    let mut items: Vec<(PathBuf, String)> = Vec::new();
    for rel in matched {
        let mut name = rel
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if used.contains(&name) {
            name = rel.to_string_lossy().replace(['/', '\\'], "-");
        }
        used.insert(name.clone());
        let src = repo.join(&rel);
        fs::copy(&src, stage.join(&name)).map_err(|e| format!("cannot stage {}: {e}", src.display()))?;
        items.push((rel, name));
    }

    if let Some(key) = sign_key {
        for (_, name) in &items {
            sign::sign_file(&stage.join(name), key).await?;
        }
    }

    let dest_dir = repo.join(output_dir).join(target_name);
    fs::create_dir_all(&dest_dir).map_err(|e| format!("cannot create {}: {e}", dest_dir.display()))?;

    let timestamp = artifacts::now_secs();
    let mut out = Vec::new();
    for (_, name) in &items {
        let final_path = dest_dir.join(name);
        fs::copy(stage.join(name), &final_path)
            .map_err(|e| format!("cannot deliver {}: {e}", final_path.display()))?;

        let sig_name = format!("{name}.minisig");
        let has_sig = stage.join(&sig_name).is_file();
        if has_sig {
            fs::copy(stage.join(&sig_name), dest_dir.join(&sig_name))
                .map_err(|e| format!("cannot deliver {}: {e}", sig_name))?;
        }

        out.push(Artifact {
            target: target_name.to_string(),
            path: final_path.to_string_lossy().into_owned(),
            sha256: artifacts::sha256_file(&final_path)?,
            size: fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0),
            signed: has_sig,
            timestamp,
        });
    }

    artifacts::write_sums(&dest_dir)?;
    Ok(out)
}

fn render_toml(cfg: &Config) -> String {
    let mut out = String::new();
    out.push_str("[project]\n");
    out.push_str(&format!("name = {:?}\n", cfg.project.name));
    out.push_str(&format!(
        "output_dir = {:?}\n",
        cfg.project.output_dir.to_string_lossy()
    ));
    out.push_str("\n[env]\nsecrets_file = \".secrets\"\n");

    for (name, target) in &cfg.targets {
        out.push_str(&format!("\n[targets.{name}]\n"));
        out.push_str(&format!("engine = {:?}\n", target.engine()));
        if let Some(image) = &target.image {
            out.push_str(&format!("image = {image:?}\n"));
        }
        if let Some(cmd) = &target.cmd {
            out.push_str(&format!("cmd = {cmd:?}\n"));
        }
        if let Some(workflow) = &target.workflow {
            out.push_str(&format!("workflow = {workflow:?}\n"));
        }
        out.push_str("artifacts = [\n");
        for pattern in &target.artifacts {
            out.push_str(&format!("  {pattern:?},\n"));
        }
        out.push_str("]\n");
        out.push_str(&format!("sign_minisign = {}\n", target.sign_minisign));
    }
    out
}
