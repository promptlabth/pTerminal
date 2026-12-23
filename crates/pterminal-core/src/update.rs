//! Auto-update: a once-per-launch check against this repo's public GitHub
//! Releases, and the one-click download that follows. Design doc:
//! `docs/superpowers/specs/2026-08-12-auto-update-installer-design.md`.
//!
//! **No HTTP client dependency.** Both network calls shell out to the
//! `curl.exe` that ships with Windows 10+, as a hidden subprocess — the same
//! `CREATE_NO_WINDOW` pattern `git::git_cmd` already uses. A machine without
//! `curl` (or without network) just never sees an update notice; the check
//! phase is silent by design, because "offline" is a normal state, not an
//! error. Only the user-initiated download phase reports failures.

use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc::{channel, Receiver};

/// GitHub coordinates of the repo whose Releases are the update channel.
/// The repo moved from `tao-Isaman` to the `promptlabth` org; GitHub answers
/// the old address with a redirect, which the check now follows.
const OWNER: &str = "promptlabth";
const REPO: &str = "pTerminal";

/// The release asset the installer workflow uploads, and therefore the only
/// thing the updater will ever download and run.
const ASSET_NAME: &str = "pTerminal-setup.exe";

/// A newer published release: the version (without the `v` prefix), the
/// direct download URL of its installer asset, and what GitHub says that
/// file must be. Without those two the download is refused.
#[derive(Clone, Debug, PartialEq)]
pub struct UpdateInfo {
    pub version: String,
    pub installer_url: String,
    pub size: Option<u64>,
    /// Lower-case hex.
    pub sha256: Option<String>,
}

/// Builds a hidden `curl.exe` invocation — without `CREATE_NO_WINDOW` every
/// check would flash a console window, since the release binary is built
/// `windows_subsystem = "windows"` (same reasoning as `git::git_cmd`).
fn curl_cmd(args: &[&str]) -> Command {
    let mut cmd = Command::new("curl");
    cmd.args(args);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// `true` when `remote` is a strictly newer semver than `local`. Both may
/// carry a leading `v`. Anything that doesn't parse as three numeric parts
/// is never "newer" — a malformed tag must not trigger an update notice.
fn is_newer(remote: &str, local: &str) -> bool {
    match (parse_semver(remote), parse_semver(local)) {
        (Some((rm, rn, rp, rpre)), Some((lm, ln, lp, lpre))) => match (rm, rn, rp).cmp(&(lm, ln, lp)) {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Less => false,
            // same x.y.z: a release beats its pre-release; two pre-releases by text
            std::cmp::Ordering::Equal => match (rpre, lpre) {
                (None, Some(_)) => true,
                (Some(r), Some(l)) => r > l,
                _ => false,
            },
        },
        _ => false,
    }
}

/// `x.y.z` or `x.y.z-<pre>` (e.g. `0.2.0-rc1`). A pre-release sorts below
/// its release (`0.2.0-rc1` < `0.2.0`), and pre-releases of one version
/// compare by their text, so an rc build is offered the final release.
fn parse_semver(s: &str) -> Option<(u64, u64, u64, Option<String>)> {
    let s = s.trim().trim_start_matches('v');
    let (core, pre) = match s.split_once('-') {
        Some((c, p)) if !p.is_empty() => (c, Some(p.to_string())),
        Some(_) => return None,
        None => (s, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch, pre))
}

/// Pulls the tag and the installer asset out of a GitHub
/// `/releases/latest` response body. `None` when the tag is missing or no
/// asset is named [`ASSET_NAME`] — a release without an installer (a
/// source-only tag, a draft mid-upload) must not produce a notice pointing
/// at nothing.
fn parse_release(json: &str) -> Option<UpdateInfo> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let tag = v.get("tag_name")?.as_str()?;
    let asset = v
        .get("assets")?
        .as_array()?
        .iter()
        .find(|a| a.get("name").and_then(|n| n.as_str()) == Some(ASSET_NAME))?;
    Some(UpdateInfo {
        version: tag.trim_start_matches('v').to_string(),
        installer_url: asset.get("browser_download_url")?.as_str()?.to_string(),
        size: asset.get("size").and_then(|s| s.as_u64()),
        sha256: asset
            .get("digest")
            .and_then(|d| d.as_str())
            .and_then(|d| d.strip_prefix("sha256:"))
            .map(str::to_ascii_lowercase),
    })
}

/// Decides whether `json` (a `/releases/latest` body) announces a version
/// newer than `local_version`. Pure — the testable core of the check.
fn update_from_release(json: &str, local_version: &str) -> Option<UpdateInfo> {
    parse_release(json).filter(|info| is_newer(&info.version, local_version))
}

/// Spawns the once-per-launch update check on a worker thread; the receiver
/// yields at most one [`UpdateInfo`], and only when a newer release with an
/// installer asset exists. Every failure mode (no curl, offline, API rate
/// limit, malformed JSON) is a silent no-op.
///
/// `local_version` is the RUNNING APP's version — the binary passes its own
/// `env!("CARGO_PKG_VERSION")`. It is a parameter rather than read here on
/// purpose (A6): this module lives in the `pterminal-core` library, whose
/// package version is a `0.0.0` placeholder, so `env!` evaluated here would
/// make every published release look newer than the app and the check
/// would never recognise its own release. Only the root package knows the
/// version CI's "versions agree" step checked the tag against.
pub fn spawn_update_check(local_version: &str) -> Receiver<UpdateInfo> {
    let (tx, rx) = channel();
    let local_version = local_version.to_string();
    std::thread::spawn(move || {
        let url =
            format!("https://api.github.com/repos/{OWNER}/{REPO}/releases/latest");
        let Ok(out) = curl_cmd(&["-sL", "--max-time", "10", &url]).output() else {
            return;
        };
        if !out.status.success() {
            return;
        }
        let body = String::from_utf8_lossy(&out.stdout);
        if let Some(info) = update_from_release(&body, &local_version) {
            let _ = tx.send(info); // app may have exited; dropped receiver is fine
        }
    });
    rx
}

/// Downloads and checks the installer on a worker thread. This phase is user-initiated (the update button), so failures
/// are reported for the error dialog rather than swallowed.
pub fn spawn_download(info: UpdateInfo) -> Receiver<Result<PathBuf, String>> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let _ = tx.send(download(&info)); // app may have exited; dropped receiver is fine
    });
    rx
}

/// Downloads to a new file in the temp directory and returns it only if it
/// is the file the release describes. The caller runs it without asking, so
/// a release that does not say what the file must be is refused too.
fn download(info: &UpdateInfo) -> Result<PathBuf, String> {
    let (Some(size), Some(sha256)) = (info.size, &info.sha256) else {
        return Err(format!(
            "update to v{} not installed: the release does not state the installer's size and SHA-256, so the download cannot be checked",
            info.version
        ));
    };
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let target = std::env::temp_dir().join(format!("pTerminal-setup-{}-{nanos}.exe", std::process::id()));
    let target_str = target.display().to_string();
    let result = match curl_cmd(&[
        "-L", // release assets redirect to a CDN
        "-sS", // quiet progress, keep real errors on stderr
        "--max-time",
        "300",
        "--fail", // 4xx/5xx exit non-zero instead of saving the error page
        "-o",
        &target_str,
        &info.installer_url,
    ])
    .output()
    {
        Ok(out) if out.status.success() => check_installer(&target, size, sha256),
        Ok(out) => Err(format!(
            "installer download failed:\n{}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        Err(e) => Err(format!("could not run curl: {e}")),
    };
    if result.is_err() {
        let _ = std::fs::remove_file(&target);
    }
    result.map(|()| target)
}

fn check_installer(path: &std::path::Path, size: u64, sha256: &str) -> Result<(), String> {
    use sha2::{Digest, Sha256};
    let bytes = std::fs::read(path).map_err(|e| format!("could not read the downloaded installer: {e}"))?;
    let actual: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    if bytes.len() as u64 == size && actual == sha256 {
        return Ok(());
    }
    Err(format!(
        "update not installed: the downloaded installer is not the published one\n\
         expected {size} bytes, SHA-256 {sha256}\n\
         got {} bytes, SHA-256 {actual}",
        bytes.len()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_ordering() {
        assert!(is_newer("0.2.0", "0.1.0"));
        assert!(is_newer("v0.2.0", "0.1.9"));
        assert!(is_newer("1.0.0", "0.99.99"));
        assert!(is_newer("0.1.10", "0.1.9")); // numeric, not lexicographic
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.1.0", "0.2.0"));
        assert!(!is_newer("v0.1.0", "v0.1.0"));
    }

    #[test]
    fn malformed_versions_are_never_newer() {
        assert!(!is_newer("banana", "0.1.0"));
        // pre-releases (the Linux port ships as v0.2.0-rc1 first)
        assert!(is_newer("0.2.0", "0.2.0-rc1"), "an rc build is offered the final release");
        assert!(is_newer("0.2.0-rc2", "0.2.0-rc1"));
        assert!(!is_newer("0.2.0-rc1", "0.2.0"));
        assert!(is_newer("0.2.0-rc1", "0.1.31"));
        assert!(!is_newer("0.2.0-", "0.1.0"));
    }

    /// Guardrail: an `-rc` tag must publish as a PRE-release, or every
    /// installed copy would auto-update to an untested build overnight
    /// (`/releases/latest`, which the update check reads, skips pre-releases).
    #[test]
    fn suffixed_tags_publish_as_prereleases() {
        let wf = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../.github/workflows/release.yml")).unwrap();
        assert!(wf.contains("--prerelease"), "release.yml lost the --prerelease flag");
        assert!(wf.contains("-match '-'"), "release.yml no longer keys --prerelease on a suffixed tag");
        let src = include_str!("update.rs");
        assert!(src.contains("/releases/latest\");"), "the update check must read /releases/latest, which skips pre-releases");
        assert!(!is_newer("1.2", "0.1.0")); // two parts
        assert!(!is_newer("1.2.3.4", "0.1.0")); // four parts
        assert!(!is_newer("", "0.1.0"));
        assert!(!is_newer("9.9.9", "not-a-version"));
    }

    fn release_json(tag: &str, asset_name: &str) -> String {
        format!(
            r#"{{
              "tag_name": "{tag}",
              "name": "release {tag}",
              "assets": [
                {{ "name": "checksums.txt",
                   "browser_download_url": "https://example.com/checksums.txt" }},
                {{ "name": "{asset_name}",
                   "size": 5,
                   "digest": "sha256:2CF24DBA5FB0A30E26E83B2AC5B9E29E1B161E5C1FA7425E73043362938B9824",
                   "browser_download_url": "https://example.com/{asset_name}" }}
              ]
            }}"#
        )
    }

    #[test]
    fn parses_real_release_shape_and_picks_the_installer_asset() {
        let json = release_json("v0.2.0", "pTerminal-setup.exe");
        assert_eq!(
            parse_release(&json),
            Some(UpdateInfo {
                version: "0.2.0".to_string(),
                installer_url: "https://example.com/pTerminal-setup.exe".to_string(),
                size: Some(5),
                sha256: Some(HELLO_SHA256.to_string()),
            })
        );
    }

    const HELLO_SHA256: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

    #[test]
    fn only_the_published_installer_is_returned() {
        let dir = tempfile::tempdir().unwrap();
        let served = dir.path().join("served.exe");
        std::fs::write(&served, "hello").unwrap();
        let path = served.display().to_string().replace('\\', "/");
        let good = UpdateInfo {
            version: "9.9.9".into(),
            installer_url: format!("file:///{}", path.trim_start_matches('/')),
            size: Some(5),
            sha256: Some(HELLO_SHA256.into()),
        };

        let first = download(&good).unwrap();
        let second = download(&good).unwrap();
        assert_ne!(first, second, "a file left at a known path must not be picked up");
        assert_eq!(std::fs::read(&first).unwrap(), b"hello");
        let _ = std::fs::remove_file(first);
        let _ = std::fs::remove_file(second);

        std::fs::write(&served, "HELLO").unwrap();
        assert!(download(&good).unwrap_err().contains("not the published one"));
        std::fs::write(&served, "hello").unwrap();
        assert!(download(&UpdateInfo { size: Some(6), ..good.clone() }).is_err());
        assert!(download(&UpdateInfo { sha256: None, ..good.clone() }).unwrap_err().contains("cannot be checked"));
        assert!(download(&UpdateInfo { size: None, ..good }).unwrap_err().contains("cannot be checked"));
    }

    #[test]
    fn release_without_installer_asset_is_none() {
        let json = release_json("v0.2.0", "pTerminal.zip");
        assert_eq!(parse_release(&json), None);
    }

    #[test]
    fn garbage_json_is_none() {
        assert_eq!(parse_release("not json"), None);
        assert_eq!(parse_release(r#"{"message": "Not Found"}"#), None); // the 404 body
    }

    #[test]
    fn update_from_release_requires_strictly_newer() {
        let json = release_json("v0.2.0", "pTerminal-setup.exe");
        let info = update_from_release(&json, "0.1.0").expect("newer release");
        assert_eq!(info.version, "0.2.0"); // v stripped
        assert_eq!(info.installer_url, "https://example.com/pTerminal-setup.exe");
        assert_eq!(update_from_release(&json, "0.2.0"), None); // same
        assert_eq!(update_from_release(&json, "0.3.0"), None); // local ahead
    }
}
