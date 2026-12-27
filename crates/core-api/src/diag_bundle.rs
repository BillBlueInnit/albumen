//! One-click redacted diagnostic zip export (ADR 0020).
//!
//! Bundles non-PII `environment.json`, sanitized `config.sanitized.toml`,
//! redacted recent logs, and (when opted in) the latest crash `.dmp` minidump
//! using pure-Rust `deflate` written atomically via temp file + `sync_all` + rename.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::diagnostics::{
    DiagnosticsError, EnvironmentSummary, read_recent_logs, redact_log_text, short_sha256_hex,
};
use crate::settings::{create_unique_temp_file, rename_with_retry};

const MAX_LOGS_BUNDLE_BYTES: usize = 10 * 1024 * 1024;
const MAX_MINIDUMP_BUNDLE_BYTES: u64 = 32 * 1024 * 1024;
const PATH_KEY_NAMES: &[&str] = &[
    "library_roots",
    "library_root",
    "custom_cache_dir",
    "last_folder",
    "roots",
    "root",
    "folder",
    "dir",
    "cache_dir",
    "data_dir",
    "backups_dir",
    "exe_path",
    "path",
];

/// Inputs controlling [`export_diagnostic_zip`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagBundleOptions {
    pub logs_dir: PathBuf,
    pub crashes_dir: PathBuf,
    pub config_path: Option<PathBuf>,
    /// Defaults to `true` with an explicit privacy disclosure in the UI.
    pub include_minidump: bool,
    pub renderer: String,
}

impl DiagBundleOptions {
    /// Creates bundle export options with `include_minidump = true`.
    pub fn new(
        logs_dir: impl Into<PathBuf>,
        crashes_dir: impl Into<PathBuf>,
        config_path: Option<PathBuf>,
        renderer: impl Into<String>,
    ) -> Self {
        Self {
            logs_dir: logs_dir.into(),
            crashes_dir: crashes_dir.into(),
            config_path,
            include_minidump: true,
            renderer: renderer.into(),
        }
    }
}

/// Summary of entries written by [`export_diagnostic_zip`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagBundleReport {
    pub dest_path: PathBuf,
    pub entries_written: Vec<String>,
    pub included_minidump: Option<String>,
    pub total_bytes: u64,
}

/// Redacts path-valued keys and inline filesystem paths from `config.toml`
/// text without depending on the settings module.
pub fn sanitize_config_toml(raw: &str) -> String {
    match toml::from_str::<toml::Value>(raw) {
        Ok(mut value) => {
            sanitize_toml_value(None, &mut value);
            toml::to_string_pretty(&value).unwrap_or_else(|_| redact_lines_fallback(raw))
        }
        Err(_) => redact_lines_fallback(raw),
    }
}

fn sanitize_toml_value(key: Option<&str>, value: &mut toml::Value) {
    let key_is_path = key.is_some_and(is_path_key);
    match value {
        toml::Value::String(s) => {
            if key_is_path {
                *s = format!("<redacted-path:{}>", short_sha256_hex(s));
            } else {
                *s = redact_log_text(s);
            }
        }
        toml::Value::Array(items) => {
            for item in items {
                sanitize_toml_value(key, item);
            }
        }
        toml::Value::Table(map) => {
            for (k, v) in map.iter_mut() {
                sanitize_toml_value(Some(k.as_str()), v);
            }
        }
        _ => {}
    }
}

fn is_path_key(key: &str) -> bool {
    let leaf = key.rsplit('.').next().unwrap_or(key);
    let lower = leaf.trim().to_ascii_lowercase();
    PATH_KEY_NAMES.contains(&lower.as_str())
        || lower.ends_with("_dir")
        || lower.ends_with("_path")
        || lower.ends_with("_roots")
        || lower.ends_with("_root")
        || lower.ends_with("_folder")
        || lower.ends_with("_folders")
}

fn redact_lines_fallback(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_path_array = false;
    for line in raw.lines() {
        if in_path_array {
            let trimmed = line.trim();
            if trimmed.contains(']') {
                out.push_str("  \"<redacted-path>\",\n]\n");
                in_path_array = false;
            } else if !trimmed.is_empty() {
                out.push_str("  \"<redacted-path>\",\n");
            }
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim();
            if is_path_key(key) {
                let val_trimmed = v.trim();
                if val_trimmed.starts_with('[') && !val_trimmed.contains(']') {
                    out.push_str(key);
                    out.push_str(" = [\n");
                    in_path_array = true;
                } else {
                    out.push_str(key);
                    out.push_str(" = \"<redacted-path>\"\n");
                }
                continue;
            }
        }
        out.push_str(&redact_log_text(line));
        out.push('\n');
    }
    out
}

/// Builds a redacted diagnostic zip atomically at `dest_zip`.
pub fn export_diagnostic_zip(
    opts: &DiagBundleOptions,
    dest_zip: &Path,
) -> Result<DiagBundleReport, DiagnosticsError> {
    if let Some(parent) = dest_zip.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let (tmp_path, tmp_file) = create_unique_temp_file(dest_zip, "zip-tmp")?;
    let (entries_written, included_minidump) = match write_zip_contents(opts, tmp_file) {
        Ok(res) => res,
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
    };

    if let Err(err) = rename_with_retry(&tmp_path, dest_zip) {
        let _ = fs::remove_file(&tmp_path);
        return Err(DiagnosticsError::Io(err));
    }
    let total_bytes = fs::metadata(dest_zip).map(|m| m.len()).unwrap_or(0);

    Ok(DiagBundleReport {
        dest_path: dest_zip.to_path_buf(),
        entries_written,
        included_minidump,
        total_bytes,
    })
}

fn write_zip_contents(
    opts: &DiagBundleOptions,
    file: File,
) -> Result<(Vec<String>, Option<String>), DiagnosticsError> {
    let mut zip = ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let mut entries = Vec::new();
    let mut included_minidump = None;

    // 1. environment.json
    let env = EnvironmentSummary::collect(&opts.renderer);
    let env_json = serde_json::to_string_pretty(&env)
        .map_err(|err| DiagnosticsError::Json(err.to_string()))?;
    zip.start_file("environment.json", options)
        .map_err(|err| DiagnosticsError::Zip(err.to_string()))?;
    zip.write_all(env_json.as_bytes())?;
    entries.push("environment.json".to_owned());

    // 2. config.sanitized.toml (when present)
    if let Some(config_path) = opts.config_path.as_deref()
        && let Ok(raw_cfg) = fs::read_to_string(config_path)
    {
        let sanitized = sanitize_config_toml(&raw_cfg);
        zip.start_file("config.sanitized.toml", options)
            .map_err(|err| DiagnosticsError::Zip(err.to_string()))?;
        zip.write_all(sanitized.as_bytes())?;
        entries.push("config.sanitized.toml".to_owned());
    }

    // 3. Redacted recent logs
    let logs = read_recent_logs(&opts.logs_dir, MAX_LOGS_BUNDLE_BYTES)?;
    for (name, text) in logs {
        let entry_name = format!("logs/{name}");
        zip.start_file(&entry_name, options)
            .map_err(|err| DiagnosticsError::Zip(err.to_string()))?;
        zip.write_all(text.as_bytes())?;
        entries.push(entry_name);
    }

    // 4. Optional latest crash minidump
    if opts.include_minidump
        && let Some(dump_path) = find_latest_dump(&opts.crashes_dir)?
        && let Some(file_name) = dump_path.file_name().and_then(|n| n.to_str())
    {
        let meta = fs::metadata(&dump_path)?;
        if meta.len() <= MAX_MINIDUMP_BUNDLE_BYTES {
            let dump_file = File::open(&dump_path)?;
            let entry_name = format!("crashes/{file_name}");
            zip.start_file(&entry_name, options)
                .map_err(|err| DiagnosticsError::Zip(err.to_string()))?;
            let copied = io::copy(&mut dump_file.take(MAX_MINIDUMP_BUNDLE_BYTES + 1), &mut zip)?;
            if copied > MAX_MINIDUMP_BUNDLE_BYTES {
                return Err(DiagnosticsError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "crash minidump exceeded size cap during export",
                )));
            }
            entries.push(entry_name);
            included_minidump = Some(file_name.to_owned());
        }
    }

    let finished_file = zip
        .finish()
        .map_err(|err| DiagnosticsError::Zip(err.to_string()))?;
    finished_file.sync_all()?;
    Ok((entries, included_minidump))
}

fn find_latest_dump(crashes_dir: &Path) -> Result<Option<PathBuf>, DiagnosticsError> {
    #[cfg(windows)]
    {
        albumen_platform_win::crash::latest_crash_dump(crashes_dir).map_err(DiagnosticsError::Io)
    }
    #[cfg(not(windows))]
    {
        let entries = match fs::read_dir(crashes_dir) {
            Ok(rd) => rd,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(DiagnosticsError::Io(err)),
        };
        let mut best: Option<(std::time::SystemTime, String, PathBuf)> = None;
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".dmp") {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
            let candidate = (mtime, name, entry.path());
            if best
                .as_ref()
                .is_none_or(|b| candidate.0 > b.0 || (candidate.0 == b.0 && candidate.1 > b.1))
            {
                best = Some(candidate);
            }
        }
        Ok(best.map(|(_, _, p)| p))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::ZipArchive;

    fn write_test_file(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create_dir_all");
        }
        let mut f = File::create(path).expect("create file");
        f.write_all(bytes).expect("write_all");
        f.sync_all().expect("sync_all");
    }

    #[test]
    fn sanitize_config_toml_redacts_paths_and_preserves_settings() {
        let raw = r#"
schema_version = 1
theme_mode = "dark"
custom_cache_dir = "D:\\Secret\\AlbumenCache"
library_roots = ["C:\\Users\\Alice\\Photos", "\\\\NAS\\Private\\Trips"]
"#;
        let clean = sanitize_config_toml(raw);
        assert!(clean.contains("schema_version = 1"));
        assert!(clean.contains("theme_mode = \"dark\""));
        assert!(!clean.contains("Secret"));
        assert!(!clean.contains("Alice"));
        assert!(!clean.contains("NAS"));
        assert!(!clean.contains("Private"));
        assert!(clean.contains("<redacted-path:"));
    }

    #[test]
    fn sanitize_config_toml_handles_corrupt_input_dotted_keys_and_multiline_arrays() {
        let raw = "paths.cache_dir = \"D:\\\\SecretCache\"\nlast_folder = \"C:\\\\Users\\\\Carol\\\\Priv\"\nlibrary_roots = [\n  \"C:\\\\Users\\\\Carol\\\\Secret\",\n  \"\\\\NAS\\\\Family\\\\Trips\",\n]\nbroken = [unclosed \\\\Host\\Share\\x.jpg";
        let clean = sanitize_config_toml(raw);
        assert!(!clean.contains("SecretCache"));
        assert!(!clean.contains("Carol"));
        assert!(!clean.contains("Secret"));
        assert!(!clean.contains("NAS"));
        assert!(!clean.contains("Family"));
        assert!(!clean.contains("Host"));
        assert!(clean.contains("<redacted-path>"));
        assert!(clean.contains("<unc:"));
    }

    #[test]
    fn export_diagnostic_zip_bundles_redacted_entries_and_respects_dump_toggle() {
        let dir = tempfile::tempdir().expect("tempdir");
        let logs_dir = dir.path().join("logs");
        let crashes_dir = dir.path().join("crashes");
        let config_path = dir.path().join("config.toml");

        write_test_file(
            &logs_dir.join("albumen.log"),
            br#"INFO opening C:\Users\Dana\Photos\secret.heic lat=48.8566 lon=2.3522"#,
        );
        write_test_file(&crashes_dir.join("albumen-42-1700000001.dmp"), b"MDMPfake");
        write_test_file(
            &config_path,
            br#"
theme_mode = "light"
library_roots = ["C:\\Users\\Dana\\Pictures"]
"#,
        );

        let zip_with_dump = dir.path().join("diag-with-dump.zip");
        let opts = DiagBundleOptions::new(
            &logs_dir,
            &crashes_dir,
            Some(config_path.clone()),
            "femtovg",
        );
        let report = export_diagnostic_zip(&opts, &zip_with_dump).expect("export zip");
        assert_eq!(
            report.included_minidump.as_deref(),
            Some("albumen-42-1700000001.dmp")
        );
        assert!(report.total_bytes > 0);

        let file = File::open(&zip_with_dump).expect("open zip");
        let mut archive = ZipArchive::new(file).expect("read archive");
        let mut names = Vec::new();
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).expect("entry");
            let name = entry.name().expect("entry name").into_owned();
            if name.ends_with(".json") || name.ends_with(".toml") || name.starts_with("logs/") {
                let mut text = String::new();
                entry.read_to_string(&mut text).expect("read text entry");
                assert!(!text.contains("Dana"), "raw user path leaked in {name}");
                assert!(
                    !text.contains("secret.heic"),
                    "raw filename leaked in {name}"
                );
                assert!(!text.contains("48.8566"), "GPS leaked in {name}");
            }
            names.push(name);
        }
        assert!(names.contains(&"environment.json".to_owned()));
        assert!(names.contains(&"config.sanitized.toml".to_owned()));
        assert!(names.contains(&"logs/albumen.log".to_owned()));
        assert!(names.contains(&"crashes/albumen-42-1700000001.dmp".to_owned()));

        let mut opts_no_dump = opts;
        opts_no_dump.include_minidump = false;
        let zip_no_dump = dir.path().join("diag-no-dump.zip");
        let report2 = export_diagnostic_zip(&opts_no_dump, &zip_no_dump).expect("export no dump");
        assert!(report2.included_minidump.is_none());
        assert!(
            !report2
                .entries_written
                .iter()
                .any(|n| n.starts_with("crashes/"))
        );
    }
}
