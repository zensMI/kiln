use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use tokio::io::AsyncWriteExt;
use tokio::process::Command;

pub const KEY_ENV: &str = "KILN_MINISIGN_KEY";
pub const PASSWORD_ENV: &str = "KILN_MINISIGN_PASSWORD";

/// Resolve the minisign secret key path from `KILN_MINISIGN_KEY`.
pub fn key_path_from_env() -> Result<PathBuf, String> {
    let value = std::env::var(KEY_ENV).map_err(|_| {
        format!("minisign signing is enabled but {KEY_ENV} is not set (point it at the secret key file)")
    })?;
    let path = PathBuf::from(&value);
    if !path.is_file() {
        return Err(format!("{KEY_ENV} points to a missing file: {}", path.display()));
    }
    Ok(path)
}

/// Sign one file on the host and write the signature next to it as `<artifact>.minisig`.
/// An encrypted key needs its password in `KILN_MINISIGN_PASSWORD`; minisign reads it from stdin.
pub async fn sign_file(artifact: &Path, key: &Path) -> Result<PathBuf, String> {
    let sig = signature_path(artifact);
    let password = std::env::var(PASSWORD_ENV).ok();

    let mut cmd = Command::new("minisign");
    cmd.arg("-Sm")
        .arg(artifact)
        .arg("-s")
        .arg(key)
        .arg("-x")
        .arg(&sig)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| format!("failed to run minisign: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        if let Some(password) = &password {
            stdin
                .write_all(password.as_bytes())
                .await
                .map_err(|e| format!("failed to pass the minisign password: {e}"))?;
            stdin
                .write_all(b"\n")
                .await
                .map_err(|e| format!("failed to pass the minisign password: {e}"))?;
        }
    }
    let out = child
        .wait_with_output()
        .await
        .map_err(|e| format!("failed to run minisign: {e}"))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "minisign failed for {}: {}",
            artifact.display(),
            stderr.trim()
        ));
    }

    if !sig.is_file() {
        return Err(format!("minisign did not create {}", sig.display()));
    }
    Ok(sig)
}

pub fn signature_path(artifact: &Path) -> PathBuf {
    let mut sig: OsString = artifact.as_os_str().to_os_string();
    sig.push(".minisig");
    PathBuf::from(sig)
}
