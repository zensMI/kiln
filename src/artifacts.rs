use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Artifact {
    pub target: String,
    pub path: String,
    pub sha256: String,
    pub size: u64,
    pub signed: bool,
    pub timestamp: u64,
}

#[derive(Debug, Serialize, Deserialize)]
struct Manifest {
    generated_at: u64,
    project: String,
    artifacts: Vec<Artifact>,
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = fs::File::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Return repo-relative paths of files that match the globs. Files inside
/// `output_dir` are skipped so a previous run's output is never collected again.
pub fn collect_matches(repo: &Path, patterns: &[String], output_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out: Vec<PathBuf> = Vec::new();
    for pattern in patterns {
        let full = repo.join(pattern);
        let full_str = full
            .to_str()
            .ok_or_else(|| format!("artifact pattern is not valid UTF-8: {pattern}"))?;
        let entries = glob::glob(full_str).map_err(|e| format!("bad artifact glob '{pattern}': {e}"))?;
        for entry in entries {
            let path = entry.map_err(|e| format!("glob error for '{pattern}': {e}"))?;
            if !path.is_file() {
                continue;
            }
            if path.starts_with(repo.join(output_dir)) {
                continue;
            }
            let rel = path.strip_prefix(repo).unwrap_or(&path).to_path_buf();
            if !out.contains(&rel) {
                out.push(rel);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// Write `SHA256SUMS.txt` for every file in the directory except itself.
pub fn write_sums(dir: &Path) -> Result<(), String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .map_err(|e| format!("cannot list {}: {e}", dir.display()))?
        .filter_map(|e| e.ok())
        .filter(|e| e.path().is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n != "SHA256SUMS.txt")
        .collect();
    names.sort();
    let mut text = String::new();
    for name in names {
        let hash = sha256_file(&dir.join(&name))?;
        text.push_str(&format!("{hash}  {name}\n"));
    }
    fs::write(dir.join("SHA256SUMS.txt"), text)
        .map_err(|e| format!("cannot write SHA256SUMS.txt in {}: {e}", dir.display()))
}

/// Merge the new artifacts into `<output_dir>/manifest.json`, replacing entries
/// from the targets that ran in this invocation.
pub fn write_manifest(repo: &Path, output_dir: &Path, project: &str, new_artifacts: &[Artifact]) -> Result<(), String> {
    let dir = repo.join(output_dir);
    fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let path = dir.join("manifest.json");
    let mut artifacts: Vec<Artifact> = fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str::<Manifest>(&t).ok())
        .map(|m| m.artifacts)
        .unwrap_or_default();

    let ran: BTreeSet<&str> = new_artifacts.iter().map(|a| a.target.as_str()).collect();
    artifacts.retain(|a| !ran.contains(a.target.as_str()));
    artifacts.extend(new_artifacts.iter().cloned());
    artifacts.sort_by(|a, b| (&a.target, &a.path).cmp(&(&b.target, &b.path)));

    let manifest = Manifest {
        generated_at: now_secs(),
        project: project.to_string(),
        artifacts,
    };
    let text = serde_json::to_string_pretty(&manifest).map_err(|e| format!("cannot encode manifest: {e}"))?;
    fs::write(&path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

/// List delivered artifacts from `manifest.json`, or scan the output dir when
/// no manifest exists yet.
pub fn list(repo: &Path, output_dir: &Path) -> Result<Vec<Artifact>, String> {
    let dir = repo.join(output_dir);
    let manifest = dir.join("manifest.json");
    if manifest.is_file() {
        let text = fs::read_to_string(&manifest).map_err(|e| format!("cannot read {}: {e}", manifest.display()))?;
        let parsed: Manifest =
            serde_json::from_str(&text).map_err(|e| format!("invalid {}: {e}", manifest.display()))?;
        return Ok(parsed.artifacts);
    }

    let mut files = Vec::new();
    walk(&dir, &mut files)?;
    files.sort();
    let mut out = Vec::new();
    for path in files {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if name == "manifest.json"
            || name == "SHA256SUMS.txt"
            || name == "last-run.log"
            || name.ends_with(".minisig")
            || name.ends_with(".min")
        {
            continue;
        }
        let target = path
            .strip_prefix(&dir)
            .ok()
            .and_then(|r| r.components().next())
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .unwrap_or_default();
        let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let signed = crate::sign::signature_path(&path).is_file();
        out.push(Artifact {
            target,
            path: path.to_string_lossy().into_owned(),
            sha256: sha256_file(&path)?,
            size,
            signed,
            timestamp: 0,
        });
    }
    Ok(out)
}

fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    if !dir.is_dir() {
        return Ok(());
    }
    let entries = fs::read_dir(dir).map_err(|e| format!("cannot list {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("cannot list {}: {e}", dir.display()))?;
        let path = entry.path();
        if path.is_dir() {
            walk(&path, out)?;
        } else {
            out.push(path);
        }
    }
    Ok(())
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
    fn collect_skips_output_dir_and_dedupes() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        write(&repo.join("out/a.txt"), "a");
        write(&repo.join("out/b.log"), "b");
        write(&repo.join("dist/ci/old.txt"), "old");
        let patterns = vec!["out/*.txt".to_string(), "out/*.txt".to_string(), "dist/ci/*".to_string()];
        let found = collect_matches(repo, &patterns, Path::new("dist/ci")).unwrap();
        assert_eq!(found, vec![PathBuf::from("out/a.txt")]);
    }

    #[test]
    fn sums_covers_all_files_except_itself() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        write(&dir.join("a.bin"), "one");
        write(&dir.join("b.bin"), "two");
        write_sums(dir).unwrap();
        let sums = fs::read_to_string(dir.join("SHA256SUMS.txt")).unwrap();
        assert_eq!(sums.lines().count(), 2);
        assert!(sums.contains("  a.bin\n"));
        assert!(sums.contains("  b.bin\n"));
        assert!(!sums.contains("SHA256SUMS.txt"));
        let hash = sha256_file(&dir.join("a.bin")).unwrap();
        assert!(sums.contains(&format!("{hash}  a.bin")));
    }

    #[test]
    fn manifest_merges_targets_and_replaces_rerun_target() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        let art = |target: &str, name: &str| Artifact {
            target: target.to_string(),
            path: format!("/x/{name}"),
            sha256: "h".to_string(),
            size: 1,
            signed: false,
            timestamp: 0,
        };
        write_manifest(repo, Path::new("dist/ci"), "demo", &[art("linux", "a")]).unwrap();
        write_manifest(repo, Path::new("dist/ci"), "demo", &[art("windows", "b")]).unwrap();
        let list1 = list(repo, Path::new("dist/ci")).unwrap();
        assert_eq!(list1.len(), 2);

        write_manifest(repo, Path::new("dist/ci"), "demo", &[art("linux", "c")]).unwrap();
        let list2 = list(repo, Path::new("dist/ci")).unwrap();
        assert_eq!(list2.len(), 2);
        assert!(list2.iter().any(|a| a.path == "/x/c"));
        assert!(list2.iter().all(|a| a.path != "/x/a"));
    }

    #[test]
    fn list_falls_back_to_scan_without_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        write(&repo.join("dist/ci/linux/app.bin"), "data");
        write(&repo.join("dist/ci/linux/SHA256SUMS.txt"), "x");
        let found = list(repo, Path::new("dist/ci")).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].target, "linux");
        assert!(found[0].path.ends_with("app.bin"));
    }
}
