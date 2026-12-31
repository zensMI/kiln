use std::fs;
use std::path::Path;
use std::process::Command;

fn kiln() -> Command {
    Command::new(env!("CARGO_BIN_EXE_kiln"))
}

fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

#[test]
fn init_writes_rust_config() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    write(&repo.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n");
    write(&repo.join("src/main.rs"), "fn main() {}\n");

    let out = kiln().args(["init", "--repo"]).arg(repo).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let toml = fs::read_to_string(repo.join("kiln.toml")).unwrap();
    assert!(toml.contains("[targets.linux]"));
    assert!(toml.contains("[targets.windows]"));
    assert!(toml.contains("target/release/demo"));
    assert!(toml.contains("target/x86_64-pc-windows-msvc/release/demo.exe"));

    // Second run without --force fails and keeps the file.
    let again = kiln().args(["init", "--repo"]).arg(repo).output().unwrap();
    assert!(!again.status.success());
    let forced = kiln().args(["init", "--repo"]).arg(repo).arg("--force").output().unwrap();
    assert!(forced.status.success());
}

#[test]
fn doctor_json_has_checks() {
    let out = kiln().args(["doctor", "--json"]).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("doctor JSON");
    assert!(value["status"].as_str().is_some());
    let checks = value["checks"].as_array().unwrap();
    assert!(checks.iter().any(|c| c["name"] == "podman"));
    assert!(checks.iter().any(|c| c["name"] == "podman.socket"));
    assert!(checks.iter().any(|c| c["name"] == "image localhost/kiln-linux:slim"));
    // act and minisign are optional.
    let act = checks.iter().find(|c| c["name"] == "act").unwrap();
    assert_eq!(act["required"], false);
}

#[test]
fn verify_ok_and_tampered() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    write(
        &repo.join("kiln.toml"),
        "[project]\nname = \"demo\"\noutput_dir = \"dist/ci\"\n\n[targets.linux]\nartifacts = [\"out/*.txt\"]\n",
    );
    let dir = repo.join("dist/ci/linux");
    write(&dir.join("app.txt"), "hello");
    let hash = {
        // sha256("hello")
        "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
    };
    write(&dir.join("SHA256SUMS.txt"), &format!("{hash}  app.txt\n"));

    let ok = kiln().args(["verify", "--repo"]).arg(repo).output().unwrap();
    assert!(ok.status.success(), "{}", String::from_utf8_lossy(&ok.stdout));

    write(&dir.join("app.txt"), "changed");
    let bad = kiln().args(["verify", "--repo"]).arg(repo).output().unwrap();
    assert!(!bad.status.success());
    let stdout = String::from_utf8_lossy(&bad.stdout);
    assert!(stdout.contains("sha256 mismatch"));
}

#[test]
fn clean_removes_output_and_staging() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    write(
        &repo.join("kiln.toml"),
        "[project]\nname = \"demo\"\noutput_dir = \"dist/ci\"\n\n[targets.linux]\nartifacts = [\"out/*\"]\n",
    );
    write(&repo.join("dist/ci/linux/app.bin"), "data");
    write(&repo.join("dist/ci/manifest.json"), "{}");

    let out = kiln().args(["clean", "--repo"]).arg(repo).output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!repo.join("dist/ci").exists());

    let again = kiln().args(["clean", "--repo"]).arg(repo).output().unwrap();
    assert!(again.status.success());
    assert!(String::from_utf8_lossy(&again.stdout).contains("nothing to remove"));
}

#[test]
fn run_rejects_unknown_target_and_writes_no_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path();
    write(
        &repo.join("kiln.toml"),
        "[project]\nname = \"demo\"\n\n[targets.linux]\ncmd = \"true\"\nartifacts = [\"out/*\"]\n",
    );
    let out = kiln()
        .args(["run", "--repo"])
        .arg(repo)
        .args(["--target", "nope"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown target 'nope'"));
    assert!(!repo.join("dist/ci/manifest.json").exists());
}
