//! Manual-confirm GitHub Releases updater (ADR 0017).
//!
//! Uses blocking `ureq 3.6.1` with OS TLS (`native-tls` / Windows Schannel),
//! strict HTTPS host allowlisting, `semver` comparisons supporting `Stable` vs
//! `Beta` channels, SHA-256 asset verification, zip-slip-safe extraction, and
//! atomic `albumen.exe` -> `albumen.old` replacement.
//!
//! Never downloads or installs automatically without explicit user confirmation.
#![forbid(unsafe_code)]

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use thiserror::Error;
use zip::ZipArchive;

use crate::settings::{UpdateChannel, create_unique_temp_file, parent_dir_for, rename_with_retry};

/// GitHub repository slug (`owner/repo`).
pub const GITHUB_REPO: &str = "BillBlueInnit/albumen";
/// Strict HTTPS host allowlist for update metadata and release asset downloads.
pub const ALLOWED_HTTPS_HOSTS: &[&str] = &[
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];
/// Maximum HTTP redirect hops followed manually with per-hop allowlist validation.
const MAX_REDIRECT_HOPS: usize = 5;
static BACKUP_SEQ: AtomicU64 = AtomicU64::new(0);
/// Maximum downloadable release archive size (128 MiB).
pub const MAX_DOWNLOAD_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum extracted `albumen.exe` size (128 MiB).
pub const MAX_EXTRACTED_EXE_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum metadata JSON payload size (2 MiB).
const MAX_METADATA_BYTES: u64 = 2 * 1024 * 1024;

/// Releases contain only Windows executables. Anywhere else an update would replace
/// the program with one that cannot run.
pub const UPDATES_SUPPORTED: bool = cfg!(windows);

/// Supported Windows release target architecture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateArch {
    X64,
    Arm64,
    X86,
}

impl UpdateArch {
    /// Returns the architecture matching the compiled binary.
    pub const fn current() -> Self {
        if cfg!(target_arch = "aarch64") {
            Self::Arm64
        } else if cfg!(target_arch = "x86") {
            Self::X86
        } else {
            Self::X64
        }
    }

    /// Lowercase asset suffix matching `.github/workflows/release.yml`.
    pub const fn asset_suffix(self) -> &'static str {
        match self {
            Self::X64 => "x64",
            Self::Arm64 => "arm64",
            Self::X86 => "x86",
        }
    }
}

/// Verified release candidate returned by an update check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub tag_name: String,
    pub prerelease: bool,
    pub release_notes: String,
    pub html_url: String,
    pub asset_name: String,
    pub download_url: String,
    /// Lowercase 64-character hex SHA-256 digest.
    pub sha256: String,
    pub size_bytes: u64,
}

/// Result of checking GitHub Releases against `current_version`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateCheckResult {
    UpToDate,
    UpdateAvailable(ReleaseInfo),
}

/// Errors produced by the manual-confirm updater.
#[derive(Debug, Error)]
pub enum UpdaterError {
    /// This platform has no release to update to.
    #[error("this build does not update itself")]
    UnsupportedPlatform,
    /// URL violated HTTPS-only or host allowlist policy.
    #[error("disallowed update URL host or scheme")]
    DisallowedUrl,
    /// Network or HTTP error.
    #[error("update request failed: {0}")]
    Http(String),
    /// Invalid semantic version string.
    #[error("invalid version string: {0}")]
    InvalidVersion(String),
    /// JSON response could not be parsed.
    #[error("invalid release metadata JSON: {0}")]
    InvalidMetadata(String),
    /// Matching platform portable `.zip` asset was not found.
    #[error("release asset not found: {0}")]
    MissingAsset(String),
    /// Release asset lacked a SHA-256 digest.
    #[error("release asset is missing a SHA-256 digest: {0}")]
    MissingDigest(String),
    /// Downloaded bytes did not match expected SHA-256 digest.
    #[error("SHA-256 mismatch: expected {expected}, got {actual}")]
    ChecksumMismatch { expected: String, actual: String },
    /// Archive exceeded size limit.
    #[error("update archive exceeds size limit ({0} bytes)")]
    OversizedAsset(u64),
    /// Zip entry attempted path traversal or used a symlink.
    #[error("rejected unsafe zip entry path")]
    ZipSlip,
    /// Archive did not contain `albumen.exe`.
    #[error("update archive does not contain albumen.exe")]
    MissingExecutable,
    /// Zip parsing/extraction failure.
    #[error("zip extraction failed: {0}")]
    Zip(String),
    /// Filesystem I/O failure.
    #[error(transparent)]
    Io(#[from] io::Error),
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Debug, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    digest: Option<String>,
    #[serde(default)]
    size: u64,
}

/// Returns the expected lowercase portable zip asset filename matching `release.yml`.
pub fn expected_asset_name(version: &str, arch: UpdateArch) -> String {
    format!("albumen-{version}-windows-{}.zip", arch.asset_suffix())
}

/// Validates that `url` uses `https://`, contains no userinfo (`@`), and matches
/// an exact host in `allowed_hosts` (case-insensitive).
pub fn validate_https_url(url: &str, allowed_hosts: &[&str]) -> Result<(), UpdaterError> {
    let rest = url
        .strip_prefix("https://")
        .ok_or(UpdaterError::DisallowedUrl)?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(UpdaterError::DisallowedUrl);
    }
    let host = match authority.split_once(':') {
        Some((h, port)) => {
            if port != "443" {
                return Err(UpdaterError::DisallowedUrl);
            }
            h
        }
        None => authority,
    };
    if allowed_hosts
        .iter()
        .any(|allowed| host.eq_ignore_ascii_case(allowed))
    {
        Ok(())
    } else {
        Err(UpdaterError::DisallowedUrl)
    }
}

/// Parses a `SHA256SUMS.txt` file and returns the lowercase hex digest for `asset_name`.
pub fn parse_sha256_sums(sums_text: &str, asset_name: &str) -> Option<String> {
    for line in sums_text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(hash), Some(raw_name)) = (parts.next(), parts.next()) else {
            continue;
        };
        let name = raw_name.trim_start_matches('*');
        if name == asset_name && is_sha256_hex(hash) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// Computes lowercase hex SHA-256 of `bytes` and compares it with `expected_hex`.
pub fn verify_sha256(bytes: &[u8], expected_hex: &str) -> Result<String, UpdaterError> {
    let expected = normalize_sha256_digest(expected_hex)
        .ok_or_else(|| UpdaterError::MissingDigest(expected_hex.to_string()))?;
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let actual = encode_hex(&hasher.finalize());
    if actual == expected {
        Ok(actual)
    } else {
        Err(UpdaterError::ChecksumMismatch { expected, actual })
    }
}

/// Selects the highest eligible release from either a single `/releases/latest`
/// JSON object or a `/releases?per_page=10` JSON array.
pub fn select_update_release(
    current_version: &str,
    channel: UpdateChannel,
    releases_json: &str,
    arch: UpdateArch,
) -> Result<UpdateCheckResult, UpdaterError> {
    let current = parse_semver(current_version)?;
    let trimmed = releases_json.trim_start();
    let releases: Vec<GhRelease> = if trimmed.starts_with('[') {
        serde_json::from_str(trimmed)
            .map_err(|err| UpdaterError::InvalidMetadata(err.to_string()))?
    } else {
        let single: GhRelease = serde_json::from_str(trimmed)
            .map_err(|err| UpdaterError::InvalidMetadata(err.to_string()))?;
        vec![single]
    };

    let mut best: Option<(Version, GhRelease)> = None;
    for rel in releases {
        if rel.draft {
            continue;
        }
        let ver = match parse_semver(&rel.tag_name) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let is_pre = rel.prerelease || !ver.pre.is_empty();
        if channel == UpdateChannel::Stable && is_pre {
            continue;
        }
        if ver <= current {
            continue;
        }
        let is_newer = best.as_ref().is_none_or(|(b, _)| ver > *b);
        if is_newer {
            best = Some((ver, rel));
        }
    }

    let Some((ver, rel)) = best else {
        return Ok(UpdateCheckResult::UpToDate);
    };

    let version_str = ver.to_string();
    let asset_name = expected_asset_name(&version_str, arch);
    let asset = rel
        .assets
        .iter()
        .find(|a| a.name == asset_name)
        .ok_or_else(|| UpdaterError::MissingAsset(asset_name.clone()))?;

    validate_https_url(&asset.browser_download_url, ALLOWED_HTTPS_HOSTS)?;
    if !rel.html_url.is_empty() {
        validate_https_url(&rel.html_url, ALLOWED_HTTPS_HOSTS)?;
    }

    let sha256 = asset
        .digest
        .as_deref()
        .and_then(normalize_sha256_digest)
        .ok_or_else(|| UpdaterError::MissingDigest(asset_name.clone()))?;

    Ok(UpdateCheckResult::UpdateAvailable(ReleaseInfo {
        version: version_str,
        tag_name: rel.tag_name,
        prerelease: rel.prerelease || !ver.pre.is_empty(),
        release_notes: rel.body.unwrap_or_default(),
        html_url: rel.html_url,
        asset_name,
        download_url: asset.browser_download_url.clone(),
        sha256,
        size_bytes: asset.size,
    }))
}

/// Checks GitHub Releases on the calling thread using blocking `ureq` + OS TLS.
pub fn check_for_update(
    current_version: &str,
    channel: UpdateChannel,
) -> Result<UpdateCheckResult, UpdaterError> {
    if !UPDATES_SUPPORTED {
        return Err(UpdaterError::UnsupportedPlatform);
    }
    let url = match channel {
        UpdateChannel::Stable => {
            format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest")
        }
        UpdateChannel::Beta => {
            format!("https://api.github.com/repos/{GITHUB_REPO}/releases?per_page=10")
        }
    };
    validate_https_url(&url, ALLOWED_HTTPS_HOSTS)?;

    let agent = build_agent(CHECK_TAKES)?;
    let headers = [
        ("Accept", "application/vnd.github+json"),
        ("X-GitHub-Api-Version", "2022-11-28"),
    ];
    let mut resp = get_allowlisted(&agent, &url, &headers, MAX_REDIRECT_HOPS)?;

    let mut body_bytes = Vec::new();
    resp.body_mut()
        .as_reader()
        .take(MAX_METADATA_BYTES + 1)
        .read_to_end(&mut body_bytes)
        .map_err(|err| UpdaterError::Http(err.to_string()))?;
    if body_bytes.len() as u64 > MAX_METADATA_BYTES {
        return Err(UpdaterError::OversizedAsset(body_bytes.len() as u64));
    }

    let json = String::from_utf8(body_bytes)
        .map_err(|err| UpdaterError::InvalidMetadata(err.to_string()))?;
    match select_update_release(current_version, channel, &json, UpdateArch::current()) {
        Err(UpdaterError::MissingDigest(asset_name)) => {
            // Fall back to `SHA256SUMS.txt` on the same release when GitHub omits `asset.digest`.
            let sums_url =
                find_release_sums_url(current_version, channel, &json, UpdateArch::current())?;
            let sums_digest = fetch_sha256_sums_digest(&agent, &sums_url, &asset_name)?;
            select_update_release_with_override_digest(
                current_version,
                channel,
                &json,
                UpdateArch::current(),
                &sums_digest,
            )
        }
        other => other,
    }
}

fn find_release_sums_url(
    current_version: &str,
    channel: UpdateChannel,
    releases_json: &str,
    arch: UpdateArch,
) -> Result<String, UpdaterError> {
    let current = parse_semver(current_version)?;
    let trimmed = releases_json.trim_start();
    let releases: Vec<GhRelease> = if trimmed.starts_with('[') {
        serde_json::from_str(trimmed)
            .map_err(|err| UpdaterError::InvalidMetadata(err.to_string()))?
    } else {
        vec![
            serde_json::from_str(trimmed)
                .map_err(|err| UpdaterError::InvalidMetadata(err.to_string()))?,
        ]
    };
    let mut best: Option<(Version, GhRelease)> = None;
    for rel in releases {
        if rel.draft {
            continue;
        }
        let Ok(ver) = parse_semver(&rel.tag_name) else {
            continue;
        };
        let is_pre = rel.prerelease || !ver.pre.is_empty();
        if (channel == UpdateChannel::Stable && is_pre) || ver <= current {
            continue;
        }
        if best.as_ref().is_none_or(|(b, _)| ver > *b) {
            best = Some((ver, rel));
        }
    }
    let Some((ver, rel)) = best else {
        return Err(UpdaterError::MissingDigest(
            "no matching release".to_owned(),
        ));
    };
    let asset_name = expected_asset_name(&ver.to_string(), arch);
    let sums_asset = rel
        .assets
        .iter()
        .find(|a| a.name == "SHA256SUMS.txt")
        .ok_or(UpdaterError::MissingDigest(asset_name))?;
    validate_https_url(&sums_asset.browser_download_url, ALLOWED_HTTPS_HOSTS)?;
    Ok(sums_asset.browser_download_url.clone())
}

fn fetch_sha256_sums_digest(
    agent: &ureq::Agent,
    sums_url: &str,
    asset_name: &str,
) -> Result<String, UpdaterError> {
    let mut resp = get_allowlisted(agent, sums_url, &[], MAX_REDIRECT_HOPS)?;
    let mut buf = Vec::new();
    resp.body_mut()
        .as_reader()
        .take(MAX_METADATA_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|err| UpdaterError::Http(err.to_string()))?;
    if buf.len() as u64 > MAX_METADATA_BYTES {
        return Err(UpdaterError::OversizedAsset(buf.len() as u64));
    }
    let text =
        String::from_utf8(buf).map_err(|err| UpdaterError::InvalidMetadata(err.to_string()))?;
    parse_sha256_sums(&text, asset_name)
        .ok_or_else(|| UpdaterError::MissingDigest(asset_name.to_owned()))
}

fn select_update_release_with_override_digest(
    current_version: &str,
    channel: UpdateChannel,
    releases_json: &str,
    arch: UpdateArch,
    override_sha256: &str,
) -> Result<UpdateCheckResult, UpdaterError> {
    let current = parse_semver(current_version)?;
    let trimmed = releases_json.trim_start();
    let releases: Vec<GhRelease> = if trimmed.starts_with('[') {
        serde_json::from_str(trimmed)
            .map_err(|err| UpdaterError::InvalidMetadata(err.to_string()))?
    } else {
        vec![
            serde_json::from_str(trimmed)
                .map_err(|err| UpdaterError::InvalidMetadata(err.to_string()))?,
        ]
    };
    let mut best: Option<(Version, GhRelease)> = None;
    for rel in releases {
        if rel.draft {
            continue;
        }
        let Ok(ver) = parse_semver(&rel.tag_name) else {
            continue;
        };
        let is_pre = rel.prerelease || !ver.pre.is_empty();
        if (channel == UpdateChannel::Stable && is_pre) || ver <= current {
            continue;
        }
        if best.as_ref().is_none_or(|(b, _)| ver > *b) {
            best = Some((ver, rel));
        }
    }
    let Some((ver, rel)) = best else {
        return Ok(UpdateCheckResult::UpToDate);
    };
    let version_str = ver.to_string();
    let asset_name = expected_asset_name(&version_str, arch);
    let asset = rel
        .assets
        .iter()
        .find(|a| a.name == asset_name)
        .ok_or_else(|| UpdaterError::MissingAsset(asset_name.clone()))?;
    validate_https_url(&asset.browser_download_url, ALLOWED_HTTPS_HOSTS)?;
    if !rel.html_url.is_empty() {
        validate_https_url(&rel.html_url, ALLOWED_HTTPS_HOSTS)?;
    }
    let sha256 = normalize_sha256_digest(override_sha256)
        .ok_or_else(|| UpdaterError::MissingDigest(asset_name.clone()))?;
    Ok(UpdateCheckResult::UpdateAvailable(ReleaseInfo {
        version: version_str,
        tag_name: rel.tag_name,
        prerelease: rel.prerelease || !ver.pre.is_empty(),
        release_notes: rel.body.unwrap_or_default(),
        html_url: rel.html_url,
        asset_name,
        download_url: asset.browser_download_url.clone(),
        sha256,
        size_bytes: asset.size,
    }))
}

/// Downloads `release`'s portable archive ONLY after explicit user confirmation,
/// enforces per-hop HTTPS + host allowlist + size limit + SHA-256 digest while
/// streaming directly to a unique temp file, and atomically replaces `dest_zip`.
pub fn download_and_verify_update(
    release: &ReleaseInfo,
    dest_zip: &Path,
) -> Result<PathBuf, UpdaterError> {
    if !UPDATES_SUPPORTED {
        return Err(UpdaterError::UnsupportedPlatform);
    }
    validate_https_url(&release.download_url, ALLOWED_HTTPS_HOSTS)?;
    if release.size_bytes > MAX_DOWNLOAD_BYTES {
        return Err(UpdaterError::OversizedAsset(release.size_bytes));
    }
    let expected_sha = normalize_sha256_digest(&release.sha256)
        .ok_or_else(|| UpdaterError::MissingDigest(release.asset_name.clone()))?;

    let agent = build_agent(DOWNLOAD_TAKES)?;
    let mut resp = get_allowlisted(&agent, &release.download_url, &[], MAX_REDIRECT_HOPS)?;

    let (tmp_path, mut tmp_file) = create_unique_temp_file(dest_zip, "zip-tmp")?;
    let stream_res = (|| -> Result<(), UpdaterError> {
        let mut reader = resp.body_mut().as_reader().take(MAX_DOWNLOAD_BYTES + 1);
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 64 * 1024];
        let mut downloaded = 0u64;

        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|err| UpdaterError::Http(err.to_string()))?;
            if n == 0 {
                break;
            }
            downloaded = downloaded.saturating_add(n as u64);
            if downloaded > MAX_DOWNLOAD_BYTES {
                return Err(UpdaterError::OversizedAsset(downloaded));
            }
            hasher.update(&buf[..n]);
            tmp_file.write_all(&buf[..n])?;
        }

        if release.size_bytes > 0 && downloaded != release.size_bytes {
            return Err(UpdaterError::Http(format!(
                "downloaded size {downloaded} != expected {}",
                release.size_bytes
            )));
        }
        let actual_sha = encode_hex(&hasher.finalize());
        if actual_sha != expected_sha {
            return Err(UpdaterError::ChecksumMismatch {
                expected: expected_sha,
                actual: actual_sha,
            });
        }
        tmp_file.sync_all()?;
        drop(tmp_file);
        rename_with_retry(&tmp_path, dest_zip)?;
        Ok(())
    })();

    if stream_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    stream_res?;
    Ok(dest_zip.to_path_buf())
}

/// Safely extracts `albumen.exe` from `zip_path` into `staging_dir`, rejecting
/// zip-slip entries, symlinks, and oversized payloads.
pub fn extract_albumen_exe_safe(
    zip_path: &Path,
    staging_dir: &Path,
    max_uncompressed_bytes: u64,
) -> Result<PathBuf, UpdaterError> {
    let file = File::open(zip_path)?;
    let mut archive = ZipArchive::new(file).map_err(|err| UpdaterError::Zip(err.to_string()))?;

    fs::create_dir_all(staging_dir)?;
    let mut exe_index: Option<usize> = None;

    for i in 0..archive.len() {
        let entry = archive
            .by_index(i)
            .map_err(|err| UpdaterError::Zip(err.to_string()))?;
        if entry.is_symlink() {
            return Err(UpdaterError::ZipSlip);
        }
        let enclosed = entry.enclosed_name().ok_or(UpdaterError::ZipSlip)?;
        if entry.is_dir() {
            continue;
        }
        let is_albumen_exe = enclosed
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("albumen.exe"))
            && enclosed.components().count() == 1;
        if is_albumen_exe {
            if exe_index.is_some() {
                return Err(UpdaterError::Zip(
                    "duplicate albumen.exe entry in archive".to_owned(),
                ));
            }
            if entry.size() > max_uncompressed_bytes {
                return Err(UpdaterError::OversizedAsset(entry.size()));
            }
            exe_index = Some(i);
        }
    }

    let index = exe_index.ok_or(UpdaterError::MissingExecutable)?;
    let entry = archive
        .by_index(index)
        .map_err(|err| UpdaterError::Zip(err.to_string()))?;

    let target_hint = staging_dir.join("albumen.exe");
    let (staged_exe, mut out) = create_unique_temp_file(&target_hint, "extract")?;
    let mut limited = entry.take(max_uncompressed_bytes + 1);
    let written = match io::copy(&mut limited, &mut out) {
        Ok(n) => n,
        Err(err) => {
            drop(out);
            let _ = fs::remove_file(&staged_exe);
            return Err(UpdaterError::Io(err));
        }
    };
    if written > max_uncompressed_bytes {
        drop(out);
        let _ = fs::remove_file(&staged_exe);
        return Err(UpdaterError::OversizedAsset(written));
    }
    out.sync_all()?;
    Ok(staged_exe)
}

/// Replaces `target_exe` with `staged_exe` safely even across volumes or on
/// repeated updates before restarting.
///
/// Stages a sibling copy in `target_exe.parent()` *before* touching `target_exe`,
/// moves `target_exe` to `albumen.old` (or a unique `albumen.old.<secs>.<seq>` if
/// the prior backup is still mapped), and rolls back if the swap fails.
pub fn stage_replace_exe(staged_exe: &Path, target_exe: &Path) -> Result<PathBuf, UpdaterError> {
    let (same_dir_staged, mut dst_file) = create_unique_temp_file(target_exe, "update-staging")?;
    let copy_res = (|| -> io::Result<()> {
        let mut src_file = File::open(staged_exe)?;
        let expected_len = src_file.metadata()?.len();
        let copied = io::copy(&mut src_file, &mut dst_file)?;
        if copied != expected_len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "short copy while staging update executable",
            ));
        }
        dst_file.sync_all()?;
        Ok(())
    })();
    drop(dst_file);
    if let Err(err) = copy_res {
        let _ = fs::remove_file(&same_dir_staged);
        return Err(UpdaterError::Io(err));
    }

    // Between the two steps there is no program. Closing waits for both or prevents them.
    let _unwritten = crate::closing::Unwritten::new();
    let is_closing = CLOSING.lock().unwrap_or_else(PoisonError::into_inner);
    if *is_closing {
        let _ = fs::remove_file(&same_dir_staged);
        return Err(UpdaterError::Io(io::ErrorKind::Interrupted.into()));
    }
    let backup = choose_backup_path(target_exe)?;
    if let Err(err) = rename_with_retry(target_exe, &backup) {
        let _ = fs::remove_file(&same_dir_staged);
        return Err(UpdaterError::Io(err));
    }
    if let Err(err) = rename_with_retry(&same_dir_staged, target_exe) {
        let _ = rename_with_retry(&backup, target_exe);
        let _ = fs::remove_file(&same_dir_staged);
        return Err(UpdaterError::Io(err));
    }
    Ok(backup)
}

/// Whether the app closes. Held while the program is replaced.
static CLOSING: Mutex<bool> = Mutex::new(false);

/// The app closes. Nobody waits for a check or a download, which can end at any time, but the
/// program is never left half replaced.
pub fn stop() {
    *CLOSING.lock().unwrap_or_else(PoisonError::into_inner) = true;
}

fn choose_backup_path(target_exe: &Path) -> Result<PathBuf, UpdaterError> {
    let default_old = target_exe.with_file_name("albumen.old");
    if !default_old.exists() {
        return Ok(default_old);
    }
    match fs::remove_file(&default_old) {
        Ok(()) => Ok(default_old),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(default_old),
        Err(err) if matches!(err.raw_os_error(), Some(5 | 32)) => {
            let secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let seq = BACKUP_SEQ.fetch_add(1, Ordering::Relaxed);
            Ok(target_exe.with_file_name(format!("albumen.old.{secs}.{seq}")))
        }
        Err(err) => Err(UpdaterError::Io(err)),
    }
}

/// Cleans up leftover sibling `albumen.old*` backups and stale
/// `.albumen.exe.update-staging-*` files from previous updates.
pub fn cleanup_old_exe(exe_path: &Path) -> Result<bool, UpdaterError> {
    let parent = parent_dir_for(exe_path);
    let entries = match fs::read_dir(parent) {
        Ok(rd) => rd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(UpdaterError::Io(err)),
    };
    let mut removed_any = false;
    for entry in entries.flatten() {
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            continue;
        };
        let is_old_backup = name == "albumen.old" || name.starts_with("albumen.old.");
        let is_stale_staging = name.contains(".update-staging-");
        if !is_old_backup && !is_stale_staging {
            continue;
        }
        match fs::remove_file(entry.path()) {
            Ok(()) => removed_any = true,
            Err(err)
                if err.kind() == io::ErrorKind::NotFound
                    || matches!(err.raw_os_error(), Some(5 | 32)) => {}
            Err(err) => return Err(UpdaterError::Io(err)),
        }
    }
    Ok(removed_any)
}

fn get_allowlisted(
    agent: &ureq::Agent,
    url: &str,
    headers: &[(&str, &str)],
    max_hops: usize,
) -> Result<ureq::http::Response<ureq::Body>, UpdaterError> {
    let mut current_url = url.to_owned();
    for hop in 0..=max_hops {
        validate_https_url(&current_url, ALLOWED_HTTPS_HOSTS)?;
        let mut req = agent.get(&current_url);
        for &(name, value) in headers {
            req = req.header(name, value);
        }
        let resp = req
            .call()
            .map_err(|err| UpdaterError::Http(err.to_string()))?;
        let status = resp.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if hop == max_hops {
                return Err(UpdaterError::Http("too many redirects".to_owned()));
            }
            let location = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| UpdaterError::Http("redirect missing Location header".to_owned()))?;
            let next_url = resolve_redirect_url(&current_url, location)?;
            validate_https_url(&next_url, ALLOWED_HTTPS_HOSTS)?;
            current_url = next_url;
            continue;
        }
        return Ok(resp);
    }
    Err(UpdaterError::Http("too many redirects".to_owned()))
}

fn resolve_redirect_url(base: &str, location: &str) -> Result<String, UpdaterError> {
    let loc = location.trim();
    if loc.is_empty() {
        return Err(UpdaterError::DisallowedUrl);
    }
    if loc.starts_with("https://") {
        return Ok(loc.to_owned());
    }
    if loc.starts_with("http://") {
        return Err(UpdaterError::DisallowedUrl);
    }
    if let Some(rest) = loc.strip_prefix("//") {
        return Ok(format!("https://{rest}"));
    }
    let after_scheme = base
        .strip_prefix("https://")
        .ok_or(UpdaterError::DisallowedUrl)?;
    let origin_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let origin = &base[..8 + origin_end];
    if loc.starts_with('/') {
        return Ok(format!("{origin}{loc}"));
    }
    let path_part = &after_scheme[origin_end..];
    let dir_part = match path_part.rfind('/') {
        Some(idx) => &path_part[..=idx],
        None => "/",
    };
    Ok(format!("{origin}{dir_part}{loc}"))
}

/// The longest time for the answer to a check, and for a download on a slow connection.
const CHECK_TAKES: Duration = Duration::from_secs(30);
const DOWNLOAD_TAKES: Duration = Duration::from_secs(20 * 60);
/// A server that accepts a connection and then says nothing is given up after this.
const ANSWER_TAKES: Duration = Duration::from_secs(20);

fn build_agent(body_takes: Duration) -> Result<ureq::Agent, UpdaterError> {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    let config = ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .timeout_resolve(Some(Duration::from_secs(10)))
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(ANSWER_TAKES))
        .timeout_recv_body(Some(body_takes))
        .user_agent(format!("Albumen/{}", crate::VERSION))
        .tls_config(tls)
        .build();
    Ok(ureq::Agent::new_with_config(config))
}

fn parse_semver(raw: &str) -> Result<Version, UpdaterError> {
    let stripped = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    Version::parse(stripped).map_err(|err| UpdaterError::InvalidVersion(err.to_string()))
}

fn normalize_sha256_digest(raw: &str) -> Option<String> {
    let hex = raw.trim().strip_prefix("sha256:").unwrap_or(raw.trim());
    if is_sha256_hex(hex) {
        Some(hex.to_ascii_lowercase())
    } else {
        None
    }
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use zip::CompressionMethod;
    use zip::write::SimpleFileOptions;

    use super::*;

    fn sample_digest(bytes: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(bytes);
        encode_hex(&h.finalize())
    }

    #[test]
    fn https_host_allowlist_blocks_http_and_evil_hosts() {
        assert!(
            validate_https_url(
                "https://github.com/BillBlueInnit/albumen/releases/download/v0.2.0/albumen-0.2.0-windows-x64.zip",
                ALLOWED_HTTPS_HOSTS
            )
            .is_ok()
        );
        assert!(
            validate_https_url("https://api.github.com/repos/a/b", ALLOWED_HTTPS_HOSTS).is_ok()
        );
        assert!(
            validate_https_url(
                "https://OBJECTS.GITHUBUSERCONTENT.COM/asset",
                ALLOWED_HTTPS_HOSTS
            )
            .is_ok()
        );
        assert!(
            validate_https_url(
                "https://release-assets.githubusercontent.com/github-production-release-asset/123",
                ALLOWED_HTTPS_HOSTS
            )
            .is_ok()
        );
        assert!(validate_https_url("http://github.com/a", ALLOWED_HTTPS_HOSTS).is_err());
        assert!(validate_https_url("https://github.com.evil.com/a", ALLOWED_HTTPS_HOSTS).is_err());
        assert!(validate_https_url("https://user@github.com/a", ALLOWED_HTTPS_HOSTS).is_err());
        assert!(validate_https_url("https://github.com:8443/a", ALLOWED_HTTPS_HOSTS).is_err());
    }

    #[test]
    fn semver_selects_stable_vs_beta_channel() {
        let sha = "a".repeat(64);
        let json = format!(
            r#"[
  {{
    "tag_name": "v0.3.0-beta.1",
    "prerelease": true,
    "body": "Beta notes",
    "html_url": "https://github.com/BillBlueInnit/albumen/releases/tag/v0.3.0-beta.1",
    "assets": [{{
      "name": "albumen-0.3.0-beta.1-windows-x64.zip",
      "browser_download_url": "https://github.com/BillBlueInnit/albumen/releases/download/v0.3.0-beta.1/albumen-0.3.0-beta.1-windows-x64.zip",
      "digest": "sha256:{sha}",
      "size": 100
    }}]
  }},
  {{
    "tag_name": "v0.2.0",
    "prerelease": false,
    "body": "Stable notes",
    "html_url": "https://github.com/BillBlueInnit/albumen/releases/tag/v0.2.0",
    "assets": [{{
      "name": "albumen-0.2.0-windows-x64.zip",
      "browser_download_url": "https://github.com/BillBlueInnit/albumen/releases/download/v0.2.0/albumen-0.2.0-windows-x64.zip",
      "digest": "sha256:{sha}",
      "size": 90
    }}]
  }}
]"#
        );

        let stable = select_update_release("0.1.0", UpdateChannel::Stable, &json, UpdateArch::X64)
            .expect("stable check");
        assert!(matches!(
            stable,
            UpdateCheckResult::UpdateAvailable(ref r) if r.version == "0.2.0" && !r.prerelease
        ));

        let beta = select_update_release("0.1.0", UpdateChannel::Beta, &json, UpdateArch::X64)
            .expect("beta check");
        assert!(matches!(
            beta,
            UpdateCheckResult::UpdateAvailable(ref r) if r.version == "0.3.0-beta.1" && r.prerelease
        ));

        let up_to_date =
            select_update_release("0.2.0", UpdateChannel::Stable, &json, UpdateArch::X64)
                .expect("up to date");
        assert_eq!(up_to_date, UpdateCheckResult::UpToDate);
    }

    #[test]
    fn sha256_verification_and_sums_parser() {
        let payload = b"albumen-release-bytes";
        let expected = sample_digest(payload);
        assert!(verify_sha256(payload, &expected).is_ok());
        assert!(verify_sha256(payload, &format!("sha256:{expected}")).is_ok());

        let err = verify_sha256(b"tampered", &expected).expect_err("must mismatch");
        assert!(matches!(err, UpdaterError::ChecksumMismatch { .. }));

        let sums = format!(
            "\n# checksums\n{}\n0000000000000000000000000000000000000000000000000000000000000000  other.zip\n{expected}  albumen-0.2.0-windows-x64.zip\n",
            "bad"
        );
        assert_eq!(
            parse_sha256_sums(&sums, "albumen-0.2.0-windows-x64.zip"),
            Some(expected)
        );
    }

    #[test]
    fn zip_extraction_blocks_zip_slip_and_extracts_safe_exe() {
        let tmp = tempfile::tempdir().expect("tempdir");

        // Unsafe zip containing `../evil.exe`.
        let evil_zip = tmp.path().join("evil.zip");
        {
            let f = File::create(&evil_zip).expect("create evil zip");
            let mut zw = zip::ZipWriter::new(f);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            zw.start_file("../evil.exe", opts).expect("start evil");
            zw.write_all(b"boom").expect("write evil");
            zw.finish().expect("finish evil");
        }
        let err = extract_albumen_exe_safe(&evil_zip, &tmp.path().join("stage1"), 1024)
            .expect_err("must reject zip-slip");
        assert!(matches!(err, UpdaterError::ZipSlip));

        // Safe zip containing `albumen.exe`.
        let ok_zip = tmp.path().join("ok.zip");
        {
            let f = File::create(&ok_zip).expect("create ok zip");
            let mut zw = zip::ZipWriter::new(f);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            zw.start_file("albumen.exe", opts).expect("start exe");
            zw.write_all(b"new-binary").expect("write exe");
            zw.finish().expect("finish ok");
        }
        let staged =
            extract_albumen_exe_safe(&ok_zip, &tmp.path().join("stage2"), 1024).expect("extract");
        assert_eq!(fs::read(&staged).expect("read staged"), b"new-binary");

        // Atomic swap + startup cleanup.
        let target = tmp.path().join("albumen.exe");
        let mut cur = File::create(&target).expect("create cur exe");
        cur.write_all(b"old-binary").expect("write cur");
        drop(cur);

        let old = stage_replace_exe(&staged, &target).expect("swap");
        assert_eq!(fs::read(&target).expect("new"), b"new-binary");
        assert_eq!(fs::read(&old).expect("old"), b"old-binary");
        assert!(cleanup_old_exe(&target).expect("cleanup"));
        assert!(!cleanup_old_exe(&target).expect("cleanup noop"));
    }

    #[test]
    fn redirect_resolver_and_duplicate_zip_entry_and_old_cleanup() {
        let base = "https://github.com/BillBlueInnit/albumen/releases/download/v0.2.0/a.zip";
        assert_eq!(
            resolve_redirect_url(
                base,
                "https://release-assets.githubusercontent.com/file.zip"
            )
            .expect("abs"),
            "https://release-assets.githubusercontent.com/file.zip"
        );
        assert!(resolve_redirect_url(base, "http://github.com/downgrade").is_err());
        assert_eq!(
            resolve_redirect_url(base, "/BillBlueInnit/other.zip").expect("root rel"),
            "https://github.com/BillBlueInnit/other.zip"
        );
        assert_eq!(
            resolve_redirect_url(base, "b.zip").expect("rel"),
            "https://github.com/BillBlueInnit/albumen/releases/download/v0.2.0/b.zip"
        );
        assert_eq!(
            resolve_redirect_url(base, "//objects.githubusercontent.com/c.zip").expect("proto rel"),
            "https://objects.githubusercontent.com/c.zip"
        );
        let evil = resolve_redirect_url(base, "https://evil.example/payload.zip").expect("parse");
        assert!(validate_https_url(&evil, ALLOWED_HTTPS_HOSTS).is_err());

        let tmp = tempfile::tempdir().expect("tempdir");
        let dup_zip = tmp.path().join("dup.zip");
        {
            let f = File::create(&dup_zip).expect("create dup");
            let mut zw = zip::ZipWriter::new(f);
            let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
            zw.start_file("albumen.exe", opts).expect("first");
            zw.write_all(b"a").expect("write a");
            zw.start_file("ALBUMEN.EXE", opts).expect("second");
            zw.write_all(b"b").expect("write b");
            zw.finish().expect("finish");
        }
        let err = extract_albumen_exe_safe(&dup_zip, &tmp.path().join("s"), 1024)
            .expect_err("duplicate must fail");
        assert!(matches!(err, UpdaterError::Zip(_)));

        let exe = tmp.path().join("albumen.exe");
        File::create(tmp.path().join("albumen.old")).expect("old");
        File::create(tmp.path().join("albumen.old.12345.0")).expect("old seq");
        File::create(tmp.path().join(".albumen.exe.update-staging-1-0")).expect("staging");
        assert!(cleanup_old_exe(&exe).expect("cleanup all"));
        assert!(!tmp.path().join("albumen.old").exists());
        assert!(!tmp.path().join("albumen.old.12345.0").exists());
        assert!(!tmp.path().join(".albumen.exe.update-staging-1-0").exists());
    }
}
