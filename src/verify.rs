use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::Serialize;
use tokio::process::Command;

use crate::artifacts;
use crate::config;

pub const PUBKEY_ENV: &str = "KILN_MINISIGN_PUBKEY";

#[derive(Debug, Clone, Serialize)]
pub struct VerifyTarget {
    pub target: String,
    pub files: usize,
    pub signed: usize,
    pub problems: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VerifyReport {
    pub status: String,
    pub targets: Vec<VerifyTarget>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl VerifyReport {
    fn fail(message: impl Into<String>) -> Self {
        Self {
            status: "error".to_string(),
            targets: Vec::new(),
            error: Some(message.into()),
        }
    }
}

fn default_pubkey() -> Option<PathBuf> {
    if let Ok(value) = std::env::var(PUBKEY_ENV) {
        if !value.trim().is_empty() {
            return Some(PathBuf::from(value));
        }
    }
    let home = std::env::var_os("HOME")?;
    let path = PathBuf::from(home).join(".minisign/minisign.pub");
    if path.is_file() {
        Some(path)
    } else {
        None
    }
}

/// Check `SHA256SUMS.txt` and every `.minisig` present in `<output_dir>/<target>/`.
pub async fn verify(repo: &Path, targets: &[String], pubkey: Option<PathBuf>) -> VerifyReport {
    let repo = match fs::canonicalize(repo) {
        Ok(r) => r,
        Err(e) => return VerifyReport::fail(format!("invalid repo path {}: {e}", repo.display())),
    };
    let (cfg, _) = match config::load(&repo) {
        Ok(c) => c,
        Err(e) => return VerifyReport::fail(e),
    };
    let out_dir = repo.join(&cfg.project.output_dir);

    let names: Vec<String> = if targets.is_empty() || targets.iter().any(|t| t == "all") {
        let mut set: BTreeSet<String> = cfg.targets.keys().cloned().collect();
        if let Ok(entries) = fs::read_dir(&out_dir) {
            for entry in entries.flatten() {
                if entry.path().is_dir() {
                    set.insert(entry.file_name().to_string_lossy().into_owned());
                }
            }
        }
        set.into_iter().collect()
    } else {
        targets.to_vec()
    };
    if names.is_empty() {
        return VerifyReport::fail("no targets to verify (run kiln first)");
    }

    let key = pubkey.or_else(default_pubkey);
    let mut reports = Vec::new();
    for target in names {
        let dir = out_dir.join(&target);
        let mut problems = Vec::new();
        let mut files = 0usize;
        let mut signed = 0usize;

        if !dir.is_dir() {
            problems.push(format!("no delivered artifacts in {}", dir.display()));
            reports.push(VerifyTarget {
                target,
                files,
                signed,
                problems,
            });
            continue;
        }

        let sums_path = dir.join("SHA256SUMS.txt");
        let mut listed: BTreeSet<String> = BTreeSet::new();
        match fs::read_to_string(&sums_path) {
            Ok(text) => {
                for (idx, raw) in text.lines().enumerate() {
                    let line = raw.trim_end();
                    if line.trim().is_empty() {
                        continue;
                    }
                    let Some((hash, name)) = line.split_once(char::is_whitespace) else {
                        problems.push(format!("SHA256SUMS.txt:{}: malformed line", idx + 1));
                        continue;
                    };
                    let name = name.trim_start();
                    listed.insert(name.to_string());
                    let file = dir.join(name);
                    if !file.is_file() {
                        problems.push(format!("{name}: listed in SHA256SUMS.txt but missing"));
                        continue;
                    }
                    match artifacts::sha256_file(&file) {
                        Ok(actual) if actual.eq_ignore_ascii_case(hash.trim()) => {}
                        Ok(actual) => problems.push(format!(
                            "{name}: sha256 mismatch (expected {}, got {actual})",
                            hash.trim()
                        )),
                        Err(e) => problems.push(format!("{name}: {e}")),
                    }
                }
            }
            Err(_) => problems.push("SHA256SUMS.txt missing".to_string()),
        }

        let mut names_in_dir: Vec<String> = match fs::read_dir(&dir) {
            Ok(entries) => entries
                .flatten()
                .filter(|e| e.path().is_file())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| {
                    n != "SHA256SUMS.txt" && n != "manifest.json" && n != "last-run.log"
                })
                .collect(),
            Err(e) => {
                problems.push(format!("cannot list {}: {e}", dir.display()));
                Vec::new()
            }
        };
        names_in_dir.sort();

        for name in &names_in_dir {
            if name.ends_with(".minisig") || name.ends_with(".min") {
                continue;
            }
            files += 1;
            if !listed.contains(name) && sums_path.is_file() {
                problems.push(format!("{name}: not listed in SHA256SUMS.txt"));
            }
            let file = dir.join(name);
            let sig = crate::sign::signature_path(&file);
            if !sig.is_file() {
                continue;
            }
            signed += 1;
            match &key {
                None => problems.push(format!(
                    "{name}: signature present but no public key (use --pubkey or {PUBKEY_ENV})"
                )),
                Some(key_path) => {
                    if let Err(e) = verify_sig(&file, &sig, key_path, &cfg.project.name).await {
                        problems.push(format!("{name}: {e}"));
                    }
                }
            }
        }

        reports.push(VerifyTarget {
            target,
            files,
            signed,
            problems,
        });
    }

    let ok = reports.iter().all(|t| t.problems.is_empty());
    VerifyReport {
        status: if ok { "ok".to_string() } else { "error".to_string() },
        targets: reports,
        error: None,
    }
}

async fn verify_sig(file: &Path, sig: &Path, pubkey: &Path, _project: &str) -> Result<(), String> {
    if !pubkey.is_file() {
        return Err(format!("public key not found: {}", pubkey.display()));
    }
    let out = Command::new("minisign")
        .arg("-V")
        .arg("-m")
        .arg(file)
        .arg("-x")
        .arg(sig)
        .arg("-p")
        .arg(pubkey)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| format!("failed to run minisign: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        let text = if out.stderr.is_empty() {
            String::from_utf8_lossy(&out.stdout).into_owned()
        } else {
            String::from_utf8_lossy(&out.stderr).into_owned()
        };
        let first = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("verification failed");
        Err(format!("bad signature: {first}"))
    }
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

    #[tokio::test]
    async fn verifies_hashes_and_reports_mismatch() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        write(
            &repo.join("kiln.toml"),
            "[project]\nname = \"demo\"\noutput_dir = \"dist/ci\"\n\n[targets.linux]\nartifacts = [\"out/*.txt\"]\n",
        );
        let dir = repo.join("dist/ci/linux");
        write(&dir.join("app.txt"), "hello");
        artifacts::write_sums(&dir).unwrap();

        let report = verify(repo, &[], None).await;
        assert_eq!(report.status, "ok", "{report:?}");
        assert_eq!(report.targets[0].files, 1);

        write(&dir.join("app.txt"), "tampered");
        let report = verify(repo, &["linux".to_string()], None).await;
        assert_eq!(report.status, "error");
        assert!(report.targets[0].problems[0].contains("sha256 mismatch"));
    }

    #[tokio::test]
    async fn reports_missing_target_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        write(
            &repo.join("kiln.toml"),
            "[project]\nname = \"demo\"\n\n[targets.linux]\nartifacts = [\"out/*.txt\"]\n",
        );
        let report = verify(repo, &["linux".to_string()], None).await;
        assert_eq!(report.status, "error");
        assert!(report.targets[0].problems[0].contains("no delivered artifacts"));
    }
}
