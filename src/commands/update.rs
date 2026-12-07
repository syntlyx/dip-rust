use std::cmp::Ordering;

use anyhow::Result;

use crate::config;
use crate::utils::output::Output;

pub fn run(force: bool, no_color: bool) -> Result<()> {
    let out = Output::new(no_color);

    // Detect current platform → release asset name
    let target = detect_target()?;
    let current_version = env!("CARGO_PKG_VERSION");

    out.info(&format!("Current version: v{current_version}"));
    out.info("Checking latest release...");

    let json = latest_release()?;
    let latest_version = version_of(&json)?;

    match compare_versions(latest_version, current_version) {
        Some(Ordering::Equal) if !force => {
            out.success(&format!("Already up to date (v{current_version})"));
            return Ok(());
        }
        // "Latest" skips pre-releases, so a release candidate or a build from
        // source can be ahead of it. Different is not newer: installing it
        // would be a downgrade nobody asked for.
        Some(Ordering::Less) if !force => {
            out.success(&format!(
                "v{current_version} is ahead of the latest release (v{latest_version}) — nothing to do"
            ));
            out.info(&format!(
                "To install v{latest_version} anyway: dip update --force"
            ));
            return Ok(());
        }
        Some(Ordering::Greater) | None => {
            out.info(&format!("New version available: v{latest_version}"));
        }
        Some(_) => out.info(&format!("Reinstalling v{latest_version}")),
    }

    // Find the asset URL for our platform
    let asset_name = format!("dip-{target}");
    let asset_url = asset_url_of(&json, &asset_name).ok_or_else(|| {
        anyhow::anyhow!(
            "No release asset '{asset_name}' found for this platform.\n\
                 Available targets: check https://github.com/{}/{}/releases",
            config::REPO_OWNER,
            config::REPO_NAME,
        )
    })?;

    let expected_sha256 = published_checksum(&json, &asset_name)?;

    out.info(&format!("Downloading {asset_name}..."));

    // Download to a temp file next to the current binary
    let current_exe = std::env::current_exe()
        .map_err(|e| anyhow::anyhow!("Cannot determine current executable path: {e}"))?;
    let tmp_path = current_exe.with_extension("tmp");

    let had_bind_capability = has_bind_capability(&current_exe);

    install_verified(&asset_url, &expected_sha256, &tmp_path, &current_exe)?;

    out.success(&format!(
        "Updated to v{latest_version} → {}",
        current_exe.display()
    ));

    // A file capability belongs to the file that was just replaced.
    if had_bind_capability {
        out.warning(&format!(
            "The new binary no longer has cap_net_bind_service, which the proxy needs \
             for its low ports. Restore it with:\n  sudo setcap cap_net_bind_service+ep {}",
            current_exe.display()
        ));
    }

    Ok(())
}

/// The latest release, as GitHub's API describes it. Pre-releases are not
/// "latest".
pub(crate) fn latest_release() -> Result<serde_json::Value> {
    let api_url = format!(
        "https://api.github.com/repos/{}/{}/releases/latest",
        config::REPO_OWNER,
        config::REPO_NAME,
    );
    let api_resp = curl_get(&api_url)?;
    serde_json::from_str(&api_resp)
        .map_err(|e| anyhow::anyhow!("Failed to parse GitHub API response: {e}"))
}

/// A release's version, without the tag's `v`.
pub(crate) fn version_of(release: &serde_json::Value) -> Result<&str> {
    Ok(release["tag_name"]
        .as_str()
        .ok_or_else(|| {
            anyhow::anyhow!("No tag_name in GitHub response — is this a public repo with releases?")
        })?
        .trim_start_matches('v'))
}

/// The name of the release asset that lists the others' SHA-256 checksums,
/// in `sha256sum` format — so `sha256sum -c SHA256SUMS` checks a download by
/// hand as well.
const CHECKSUMS_ASSET: &str = "SHA256SUMS";

/// The SHA-256 the release publishes for `asset_name`.
///
/// A release without a checksum file is refused rather than installed
/// unchecked. Releases up to 0.2.1 have none, but `dip update` only ever
/// installs the latest release, and every release from the one that brings
/// this code on publishes the file — so after that, a missing file means a
/// release that went wrong, which is no time to skip the check. What it
/// guards against: a download that arrived corrupt or cut short, and an asset
/// replaced without the list beside it. It is not a signature: whoever can
/// replace both can replace both.
fn published_checksum(release: &serde_json::Value, asset_name: &str) -> Result<String> {
    let url = asset_url_of(release, CHECKSUMS_ASSET).ok_or_else(|| {
        anyhow::anyhow!(
            "This release publishes no {CHECKSUMS_ASSET}, so {asset_name} cannot be verified \
             and is not installed.\n\
             If you trust it, download it by hand: https://github.com/{}/{}/releases",
            config::REPO_OWNER,
            config::REPO_NAME,
        )
    })?;
    checksum_for(&curl_get(&url)?, asset_name)
}

/// The download URL of the release asset called `name`.
fn asset_url_of(release: &serde_json::Value, name: &str) -> Option<String> {
    release["assets"]
        .as_array()?
        .iter()
        .find(|a| a["name"].as_str() == Some(name))?["browser_download_url"]
        .as_str()
        .map(str::to_string)
}

/// The checksum `sums` (`sha256sum` output) gives for `asset_name`, in lower
/// case. Each line is `<64 hex digits>  <name>`, or `<hex> *<name>` for a
/// file read in binary mode.
fn checksum_for(sums: &str, asset_name: &str) -> Result<String> {
    for line in sums.lines() {
        let Some((hash, name)) = line.trim_end().split_once(' ') else {
            continue;
        };
        let name = name.trim_start_matches(' ').trim_start_matches('*');
        if name != asset_name {
            continue;
        }
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            anyhow::bail!("{CHECKSUMS_ASSET} has no valid SHA-256 for {asset_name}: '{hash}'");
        }
        return Ok(hash.to_ascii_lowercase());
    }
    anyhow::bail!("{CHECKSUMS_ASSET} lists no checksum for {asset_name}")
}

/// SHA-256 of a file, as lower-case hex.
fn sha256_file(path: &std::path::Path) -> Result<String> {
    use std::io::Read;

    let mut file = std::fs::File::open(path)?;
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        context.update(&buffer[..read]);
    }
    Ok(context
        .finish()
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Download the release asset, check it against `expected_sha256`, and only
/// then move it over `current_exe`. Whatever goes wrong, the downloaded file
/// goes too, and the installed binary is left as it was.
fn install_verified(
    asset_url: &str,
    expected_sha256: &str,
    tmp_path: &std::path::Path,
    current_exe: &std::path::Path,
) -> Result<()> {
    let result = install_download(asset_url, expected_sha256, tmp_path, current_exe);
    if result.is_err() {
        let _ = std::fs::remove_file(tmp_path);
    }
    result
}

/// Download the release asset to `tmp_path`, verify it, and move it over
/// `current_exe`.
fn install_download(
    asset_url: &str,
    expected_sha256: &str,
    tmp_path: &std::path::Path,
    current_exe: &std::path::Path,
) -> Result<()> {
    curl_download(asset_url, tmp_path)?;

    let actual = sha256_file(tmp_path)?;
    if actual != expected_sha256 {
        anyhow::bail!(
            "Checksum mismatch for the downloaded file: expected {expected_sha256}, got {actual}.\n\
             It is corrupt or not the file the release published. Nothing was installed."
        );
    }

    // Make executable
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(tmp_path, std::fs::Permissions::from_mode(0o755))?;
    }

    // Atomically replace the current binary
    // On Unix this works even while the process is running (inode swap)
    std::fs::rename(tmp_path, current_exe).map_err(|e| {
        anyhow::anyhow!(
            "Failed to replace binary at {}: {e}\n\
             Try running with sudo if dip is installed in a system directory.",
            current_exe.display()
        )
    })
}

/// Whether the binary carries the Linux capability `dip proxy init` grants.
fn has_bind_capability(exe: &std::path::Path) -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    std::process::Command::new("getcap")
        .arg(exe)
        .output()
        .is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains("cap_net_bind_service"))
}

/// Order two versions of the form `MAJOR.MINOR.PATCH[-PRERELEASE]`.
///
/// `None` when either is not of that form: the caller then goes by "is it
/// different", as before.
pub(crate) fn compare_versions(a: &str, b: &str) -> Option<Ordering> {
    let (a_core, a_pre) = split_version(a)?;
    let (b_core, b_pre) = split_version(b)?;
    Some(a_core.cmp(&b_core).then_with(|| match (a_pre, b_pre) {
        (None, None) => Ordering::Equal,
        // 1.0.0 is newer than 1.0.0-rc1.
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(a), Some(b)) => compare_prerelease(a, b),
    }))
}

fn split_version(version: &str) -> Option<([u64; 3], Option<&str>)> {
    // Build metadata (`+abc`) does not take part in ordering.
    let version = version.split('+').next()?;
    let (core, pre) = match version.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (version, None),
    };
    let mut numbers = core.split('.').map(|n| n.parse::<u64>().ok());
    let core = [numbers.next()??, numbers.next()??, numbers.next()??];
    numbers.next().is_none().then_some((core, pre))
}

/// Semver's rule for pre-release tags: dot-separated fields, numeric ones by
/// value and before any alphanumeric one, and a longer tag after its prefix.
fn compare_prerelease(a: &str, b: &str) -> Ordering {
    let mut a = a.split('.');
    let mut b = b.split('.');
    loop {
        let ordering = match (a.next(), b.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => match (x.parse::<u64>(), y.parse::<u64>()) {
                (Ok(x), Ok(y)) => x.cmp(&y),
                (Ok(_), Err(_)) => Ordering::Less,
                (Err(_), Ok(_)) => Ordering::Greater,
                (Err(_), Err(_)) => x.cmp(y),
            },
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
}

// ─── helpers ─────────────────────────────────────────────────────────────────

/// Map current OS + arch to a release asset suffix, e.g. "aarch64-apple-darwin".
fn detect_target() -> Result<String> {
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;

    let target = match (os, arch) {
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("linux", "aarch64") => "aarch64-unknown-linux-musl",
        ("linux", "x86_64") => "x86_64-unknown-linux-musl",
        _ => anyhow::bail!("Unsupported platform: {os}/{arch}"),
    };

    Ok(target.to_string())
}

/// A small document: an API answer or the checksum list. Thirty seconds is
/// long for either, and keeps a check made in the background from hanging on
/// a network that swallows packets.
fn curl_get(url: &str) -> Result<String> {
    let out = std::process::Command::new("curl")
        .args([
            "-fsSL",
            "--max-time",
            "30",
            "--user-agent",
            concat!("dip/", env!("CARGO_PKG_VERSION")),
            url,
        ])
        .output()
        .map_err(|e| anyhow::anyhow!("curl not found: {e}"))?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("curl failed: {}", stderr.trim());
    }

    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn curl_download(url: &str, dest: &std::path::Path) -> Result<()> {
    let dest_str = dest
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("Download path is not valid UTF-8: {}", dest.display()))?;

    let status = std::process::Command::new("curl")
        .args([
            "-fSL",
            "--progress-bar",
            "--user-agent",
            concat!("dip/", env!("CARGO_PKG_VERSION")),
            "-o",
            dest_str,
            url,
        ])
        .status()
        .map_err(|e| anyhow::anyhow!("curl not found: {e}"))?;

    if !status.success() {
        anyhow::bail!("Download failed (exit {status})");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SHA-256 of "hello".
    const HELLO_SHA256: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

    #[test]
    fn the_checksum_of_the_asset_is_found_by_its_name() {
        let sums = format!(
            "{}  dip-x86_64-unknown-linux-musl\n\
             {}  dip-aarch64-apple-darwin\r\n\
             {} *dip-x86_64-apple-darwin\n",
            "a".repeat(64),
            HELLO_SHA256.to_ascii_uppercase(),
            "b".repeat(64),
        );
        assert_eq!(
            checksum_for(&sums, "dip-aarch64-apple-darwin").unwrap(),
            HELLO_SHA256
        );
        assert_eq!(
            checksum_for(&sums, "dip-x86_64-apple-darwin").unwrap(),
            "b".repeat(64)
        );
        // A name that only begins like another is not that one.
        let error = checksum_for(&sums, "dip-x86_64").unwrap_err().to_string();
        assert!(
            error.contains("lists no checksum for dip-x86_64"),
            "{error}"
        );
    }

    #[test]
    fn a_malformed_checksum_is_refused() {
        let error = checksum_for(
            "abc123  dip-aarch64-apple-darwin\n",
            "dip-aarch64-apple-darwin",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("no valid SHA-256"), "{error}");
    }

    #[test]
    fn a_release_without_checksums_is_not_installed() {
        let release = serde_json::json!({
            "assets": [{
                "name": "dip-aarch64-apple-darwin",
                "browser_download_url": "https://example.invalid/dip"
            }]
        });
        let error = published_checksum(&release, "dip-aarch64-apple-darwin")
            .unwrap_err()
            .to_string();
        assert!(error.contains("publishes no SHA256SUMS"), "{error}");
    }

    #[test]
    fn sha256_of_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hello");
        std::fs::write(&file, "hello").unwrap();
        assert_eq!(sha256_file(&file).unwrap(), HELLO_SHA256);
    }

    /// The download is a `file://` URL, which curl fetches like any other.
    fn release_dir() -> (
        tempfile::TempDir,
        String,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let asset = dir.path().join("asset");
        std::fs::write(&asset, "hello").unwrap();
        let installed = dir.path().join("dip");
        std::fs::write(&installed, "the old binary").unwrap();
        let tmp = installed.with_extension("tmp");
        let url = format!("file://{}", asset.display());
        (dir, url, installed, tmp)
    }

    #[test]
    fn a_download_that_does_not_match_is_not_installed() {
        let (_dir, url, installed, tmp) = release_dir();

        let error = install_verified(&url, &"0".repeat(64), &tmp, &installed)
            .unwrap_err()
            .to_string();

        assert!(error.contains("Checksum mismatch"), "{error}");
        assert!(error.contains(HELLO_SHA256), "{error}");
        assert_eq!(
            std::fs::read_to_string(&installed).unwrap(),
            "the old binary"
        );
        assert!(!tmp.exists(), "the download was left behind");
    }

    #[test]
    fn a_download_that_matches_replaces_the_binary() {
        let (_dir, url, installed, tmp) = release_dir();

        install_verified(&url, HELLO_SHA256, &tmp, &installed).unwrap();

        assert_eq!(std::fs::read_to_string(&installed).unwrap(), "hello");
        assert!(!tmp.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&installed).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }
    }

    #[test]
    fn a_different_version_is_not_necessarily_a_newer_one() {
        use Ordering::{Equal, Greater, Less};

        assert_eq!(compare_versions("0.2.2", "0.2.1"), Some(Greater));
        assert_eq!(compare_versions("0.10.0", "0.9.9"), Some(Greater));
        assert_eq!(compare_versions("0.2.1", "0.2.1"), Some(Equal));
        assert_eq!(compare_versions("0.2.1+build.7", "0.2.1"), Some(Equal));

        // On a release candidate, or a source build past the last tag: the
        // "latest" release is the older one.
        assert_eq!(compare_versions("0.2.1", "0.3.0-rc1"), Some(Less));
        assert_eq!(compare_versions("0.2.1", "0.2.2"), Some(Less));

        // The release that follows its own candidates is newer than them.
        assert_eq!(compare_versions("0.3.0", "0.3.0-rc1"), Some(Greater));
        assert_eq!(compare_versions("0.3.0-rc.2", "0.3.0-rc.1"), Some(Greater));
        assert_eq!(compare_versions("0.3.0-rc.10", "0.3.0-rc.9"), Some(Greater));
        assert_eq!(
            compare_versions("0.3.0-beta", "0.3.0-alpha.1"),
            Some(Greater)
        );
        assert_eq!(compare_versions("0.3.0-rc.1", "0.3.0-rc.1.1"), Some(Less));
    }

    #[test]
    fn versions_of_another_shape_do_not_compare() {
        assert_eq!(compare_versions("nightly", "0.2.1"), None);
        assert_eq!(compare_versions("0.2", "0.2.1"), None);
        assert_eq!(compare_versions("0.2.1.4", "0.2.1"), None);
        assert_eq!(compare_versions("", "0.2.1"), None);
    }
}
