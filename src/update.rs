//! Self-update: checks this repo's latest release and swaps the running executable for it.

use std::io::Read;
use std::path::Path;

use crate::github;

pub const REPO: &str = "oth-installer";
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone)]
pub struct Update {
    pub version: String,
    pub page: String,
    asset: github::Asset,
    sha256: String,
}

/// This platform's release file, or None where no build is published (e.g. Linux on ARM).
fn asset_name() -> Option<&'static str> {
    if cfg!(all(windows, target_arch = "x86_64")) {
        Some("oth-installer-windows-x64.exe")
    } else if cfg!(target_os = "macos") {
        Some("oth-installer-macos-universal.tar.gz")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("oth-installer-linux-x64.tar.gz")
    } else {
        None
    }
}

/// `1.2.3` → [1, 2, 3]; None for anything else (pre-release tags are never offered).
fn parse_version(v: &str) -> Option<Vec<u64>> {
    v.trim_start_matches('v')
        .split('.')
        .map(|p| p.parse().ok())
        .collect()
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse_version(latest), parse_version(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

/// A newer installer release for this platform, if there is one.
/// `OTH_INSTALLER_NO_UPDATE=1` turns the check off (development builds).
pub fn check() -> Result<Option<Update>, String> {
    if std::env::var("OTH_INSTALLER_NO_UPDATE").is_ok_and(|v| v == "1") {
        return Ok(None);
    }
    let Some(name) = asset_name() else {
        return Ok(None);
    };
    let Some((tag, page, assets)) = github::latest_release(REPO)? else {
        return Ok(None);
    };
    let version = tag.trim_start_matches('v').to_string();
    if !is_newer(&version, CURRENT) {
        return Ok(None);
    }
    let Some(asset) = assets.into_iter().find(|a| a.name == name) else {
        return Ok(None);
    };
    // Never install an update that can't be checked.
    let Some(sha256) = asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .map(str::to_ascii_lowercase)
    else {
        return Ok(None);
    };
    Ok(Some(Update {
        version,
        page,
        asset,
        sha256,
    }))
}

/// Downloads, verifies and installs the update over the running executable.
/// The caller restarts the app afterwards.
pub fn apply(u: &Update) -> Result<(), String> {
    let bytes = github::download(&u.asset.browser_download_url)?;
    github::verify(&bytes, Some(&u.sha256), &u.asset.name)?;
    let binary = if u.asset.name.ends_with(".tar.gz") {
        binary_from_tgz(&bytes)?
    } else {
        bytes
    };
    let exe = std::env::current_exe().map_err(|e| format!("Can't find this program: {e}"))?;
    let dir = exe.parent().ok_or("This program has no folder")?;
    let staged = dir.join(".oth-installer-update");
    write_executable(&staged, &binary)
        .map_err(|e| format!("Can't write the update next to {}: {e}", exe.display()))?;
    let result = self_replace::self_replace(&staged)
        .map_err(|e| format!("Can't replace {}: {e}", exe.display()));
    let _ = std::fs::remove_file(&staged);
    result
}

/// The `oth-installer` binary inside a release `.tar.gz`.
fn binary_from_tgz(tgz: &[u8]) -> Result<Vec<u8>, String> {
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(tgz));
    for entry in archive
        .entries()
        .map_err(|e| format!("update archive: {e}"))?
    {
        let mut entry = entry.map_err(|e| format!("update archive: {e}"))?;
        let is_binary = entry.header().entry_type().is_file()
            && entry
                .path()
                .ok()
                .and_then(|p| p.file_name().map(|n| n == "oth-installer"))
                .unwrap_or(false);
        if is_binary {
            let mut out = Vec::new();
            entry
                .read_to_end(&mut out)
                .map_err(|e| format!("update archive: {e}"))?;
            return Ok(out);
        }
    }
    Err("The update archive has no oth-installer binary.".into())
}

fn write_executable(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// Starts the (updated) program again; the caller then exits.
pub fn restart() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    std::process::Command::new(exe)
        .args(std::env::args_os().skip(1))
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Updated, but couldn't restart: {e}. Start it again yourself."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_compare() {
        assert!(is_newer("0.2.0", "0.1.0"));
        assert!(is_newer("v0.10.0", "0.9.9"));
        assert!(is_newer("1.0", "0.9.9"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.1.0", "0.2.0"));
        assert!(!is_newer("0.2.0-beta", "0.1.0"), "pre-releases are ignored");
        assert!(!is_newer("garbage", "0.1.0"));
    }

    #[test]
    fn finds_binary_in_tgz() {
        let gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut b = tar::Builder::new(gz);
        for (name, data) in [("README", &b"x"[..]), ("oth-installer", &b"\x7fELF"[..])] {
            let mut h = tar::Header::new_gnu();
            h.set_size(data.len() as u64);
            h.set_mode(0o755);
            h.set_cksum();
            b.append_data(&mut h, name, data).unwrap();
        }
        let tgz = b.into_inner().unwrap().finish().unwrap();
        assert_eq!(binary_from_tgz(&tgz).unwrap(), b"\x7fELF");
        assert!(binary_from_tgz(b"nope").is_err());
    }
}
