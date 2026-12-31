use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub project: Project,
    #[serde(default)]
    pub env: EnvSection,
    #[serde(default)]
    pub targets: BTreeMap<String, Target>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Project {
    pub name: String,
    #[serde(default = "default_output_dir")]
    pub output_dir: PathBuf,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct EnvSection {
    pub secrets_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Target {
    #[serde(default = "default_engine")]
    pub engine: String,
    pub image: Option<String>,
    pub cmd: Option<String>,
    pub workflow: Option<String>,
    #[serde(default)]
    pub artifacts: Vec<String>,
    #[serde(default)]
    pub sign_minisign: bool,
    pub timeout_secs: Option<u64>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub vm: VmConfig,
}

impl Default for Target {
    fn default() -> Self {
        Self {
            engine: default_engine(),
            image: None,
            cmd: None,
            workflow: None,
            artifacts: Vec::new(),
            sign_minisign: false,
            timeout_secs: None,
            env: BTreeMap::new(),
            vm: VmConfig::default(),
        }
    }
}

impl Target {
    pub fn engine(&self) -> &str {
        if self.engine.is_empty() {
            "podman"
        } else {
            &self.engine
        }
    }

    pub fn timeout_secs(&self) -> u64 {
        self.timeout_secs.unwrap_or(3600)
    }
}

/// Settings for the optional `qemu-ssh` engine. The remote SSH shell must accept
/// bash commands (for example Windows OpenSSH with Git Bash or WSL as the login shell).
#[derive(Debug, Clone, Deserialize, Default)]
pub struct VmConfig {
    pub start_cmd: Option<String>,
    pub stop_cmd: Option<String>,
    pub host: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub key: Option<PathBuf>,
    pub remote_dir: Option<String>,
    pub ready_timeout_secs: Option<u64>,
}

fn default_engine() -> String {
    "podman".to_string()
}

fn default_output_dir() -> PathBuf {
    PathBuf::from("dist/ci")
}

/// Load `kiln.toml` from the repo root, or detect a config from the repo layout.
/// The bool is true when autodetection was used.
pub fn load(repo: &Path) -> Result<(Config, bool), String> {
    let file = repo.join("kiln.toml");
    if file.is_file() {
        let text = fs::read_to_string(&file).map_err(|e| format!("cannot read {}: {e}", file.display()))?;
        let mut cfg: Config = toml::from_str(&text).map_err(|e| format!("invalid kiln.toml: {e}"))?;
        if cfg.project.name.trim().is_empty() {
            cfg.project.name = dir_name(repo);
        }
        Ok((cfg, false))
    } else {
        Ok((detect(repo)?, true))
    }
}

/// Patterns for a Rust project; falls back to a wildcard when no binary name is known.
pub fn rust_artifacts(bins: &[String], suffix: &str) -> Vec<String> {
    if bins.is_empty() {
        return vec![format!("target/release/*{suffix}")];
    }
    bins.iter()
        .map(|b| format!("target/release/{b}{suffix}"))
        .collect()
}

/// Read `package.name` and binary names from Cargo.toml, plus `src/main.rs`.
fn cargo_bins(repo: &Path) -> Vec<String> {
    let mut bins = Vec::new();
    let Ok(text) = fs::read_to_string(repo.join("Cargo.toml")) else {
        return bins;
    };
    let Ok(value) = toml::from_str::<toml::Value>(&text) else {
        return bins;
    };
    if let Some(items) = value.get("bin").and_then(|b| b.as_array()) {
        for item in items {
            if let Some(n) = item.get("name").and_then(|n| n.as_str()) {
                bins.push(n.to_string());
            }
        }
    }
    if bins.is_empty() && repo.join("src/main.rs").is_file() {
        if let Some(n) = value
            .get("package")
            .and_then(|p| p.get("name"))
            .and_then(|n| n.as_str())
        {
            bins.push(n.to_string());
        }
    }
    bins
}

/// Pick the package manager from its lockfile and build the matching run command.
fn node_build_cmd(repo: &Path) -> String {
    if repo.join("bun.lock").is_file() || repo.join("bun.lockb").is_file() {
        "bun run build".to_string()
    } else if repo.join("pnpm-lock.yaml").is_file() {
        "pnpm run build".to_string()
    } else if repo.join("yarn.lock").is_file() {
        "yarn build".to_string()
    } else {
        "npm run build".to_string()
    }
}

pub fn detect(repo: &Path) -> Result<Config, String> {
    let name = dir_name(repo);
    let workflow = find_workflow(repo);
    let has_cargo = repo.join("Cargo.toml").is_file();
    let has_pkg = repo.join("package.json").is_file();

    let mut targets = BTreeMap::new();

    if workflow.is_some() || has_cargo || has_pkg {
        let bins = if has_cargo { cargo_bins(repo) } else { Vec::new() };
        let linux_artifacts = if has_cargo && bins.is_empty() {
            rust_artifacts(&[], "")
        } else if has_cargo {
            rust_artifacts(&bins, "")
        } else {
            vec!["dist/*".to_string()]
        };

        let mut linux = Target {
            engine: "podman".to_string(),
            image: Some("localhost/kiln-linux:slim".to_string()),
            workflow: workflow.clone(),
            artifacts: linux_artifacts,
            ..Target::default()
        };
        if workflow.is_none() {
            linux.cmd = Some(if has_cargo {
                "cargo build --release".to_string()
            } else {
                node_build_cmd(repo)
            });
        }
        targets.insert("linux".to_string(), linux);

        if has_cargo {
            let win_artifacts = if bins.is_empty() {
                vec!["target/x86_64-pc-windows-msvc/release/*.exe".to_string()]
            } else {
                bins.iter()
                    .map(|b| format!("target/x86_64-pc-windows-msvc/release/{b}.exe"))
                    .collect()
            };
            targets.insert(
                "windows".to_string(),
                Target {
                    engine: "podman-cross".to_string(),
                    image: Some("localhost/kiln-win-cross:slim".to_string()),
                    cmd: Some("cargo xwin build --release --target x86_64-pc-windows-msvc".to_string()),
                    artifacts: win_artifacts,
                    ..Target::default()
                },
            );
        }
    } else {
        return Err(format!(
            "no kiln.toml, and no Cargo.toml, package.json or .github/workflows found in {}",
            repo.display()
        ));
    }

    Ok(Config {
        project: Project {
            name,
            output_dir: default_output_dir(),
        },
        env: EnvSection::default(),
        targets,
    })
}

/// Parse a KEY=VALUE secrets file. Blank lines and `#` comments are ignored.
pub fn parse_secrets(path: &Path) -> Result<BTreeMap<String, String>, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("cannot read secrets file {}: {e}", path.display()))?;
    let mut out = BTreeMap::new();
    for (idx, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line).trim();
        let Some((key, value)) = line.split_once('=') else {
            return Err(format!("{}:{}: expected KEY=VALUE", path.display(), idx + 1));
        };
        let key = key.trim();
        if key.is_empty() {
            return Err(format!("{}:{}: empty key", path.display(), idx + 1));
        }
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(value);
        out.insert(key.to_string(), value.to_string());
    }
    Ok(out)
}

fn dir_name(repo: &Path) -> String {
    repo.file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("app")
        .to_string()
}

fn find_workflow(repo: &Path) -> Option<String> {
    let dir = repo.join(".github/workflows");
    let mut names: Vec<String> = fs::read_dir(&dir)
        .ok()?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".yml") || n.ends_with(".yaml"))
        .collect();
    names.sort();
    names
        .first()
        .map(|n| format!(".github/workflows/{n}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, text).unwrap();
    }

    #[test]
    fn parses_secrets_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".secrets");
        write(&path, "# comment\nA=1\nexport B=\"two words\"\nC='x=y'\n\n");
        let map = parse_secrets(&path).unwrap();
        assert_eq!(map.get("A").map(String::as_str), Some("1"));
        assert_eq!(map.get("B").map(String::as_str), Some("two words"));
        assert_eq!(map.get("C").map(String::as_str), Some("x=y"));
        assert_eq!(map.len(), 3);
    }

    #[test]
    fn rejects_secret_line_without_equals() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".secrets");
        write(&path, "PLAIN\n");
        let err = parse_secrets(&path).unwrap_err();
        assert!(err.contains("expected KEY=VALUE"), "{err}");
    }

    #[test]
    fn detects_rust_binary_and_windows_target() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        write(&repo.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n");
        write(&repo.join("src/main.rs"), "fn main() {}\n");
        let cfg = detect(repo).unwrap();
        let linux = &cfg.targets["linux"];
        assert_eq!(linux.cmd.as_deref(), Some("cargo build --release"));
        assert_eq!(linux.artifacts, vec!["target/release/demo"]);
        let win = &cfg.targets["windows"];
        assert_eq!(win.engine(), "podman-cross");
        assert_eq!(win.artifacts, vec!["target/x86_64-pc-windows-msvc/release/demo.exe"]);
    }

    #[test]
    fn detects_explicit_cargo_bins() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        write(
            &repo.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n\n[[bin]]\nname = \"cli\"\npath = \"src/cli.rs\"\n",
        );
        let cfg = detect(repo).unwrap();
        assert_eq!(cfg.targets["linux"].artifacts, vec!["target/release/cli"]);
    }

    #[test]
    fn detects_node_package_managers() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        write(&repo.join("package.json"), "{}");
        write(&repo.join("bun.lock"), "");
        let cfg = detect(repo).unwrap();
        assert_eq!(cfg.targets["linux"].cmd.as_deref(), Some("bun run build"));
        assert!(!cfg.targets.contains_key("windows"));

        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        write(&repo.join("package.json"), "{}");
        write(&repo.join("yarn.lock"), "");
        let cfg = detect(repo).unwrap();
        assert_eq!(cfg.targets["linux"].cmd.as_deref(), Some("yarn build"));
    }

    #[test]
    fn detects_workflow_and_keeps_artifacts() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        write(&repo.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n");
        write(&repo.join("src/main.rs"), "fn main() {}\n");
        write(&repo.join(".github/workflows/build.yml"), "name: build\n");
        let cfg = detect(repo).unwrap();
        let linux = &cfg.targets["linux"];
        assert_eq!(linux.workflow.as_deref(), Some(".github/workflows/build.yml"));
        assert!(linux.cmd.is_none());
        assert_eq!(linux.artifacts, vec!["target/release/demo"]);
    }

    #[test]
    fn load_uses_kiln_toml_when_present() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        write(
            &repo.join("kiln.toml"),
            "[project]\nname = \"x\"\n\n[targets.linux]\ncmd = \"true\"\nartifacts = [\"out/*\"]\n",
        );
        let (cfg, detected) = load(repo).unwrap();
        assert!(!detected);
        assert_eq!(cfg.project.output_dir, PathBuf::from("dist/ci"));
        assert_eq!(cfg.targets["linux"].timeout_secs(), 3600);
    }
}
