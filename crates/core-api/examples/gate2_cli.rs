//! Headless CLI harness exercising M0 Gate 2 on `albumen-core-api`.
#![forbid(unsafe_code)]

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use albumen_core_api::model::{FileId, ThumbTier};
use albumen_core_api::{EngineConfig, EnginePaths, HeadlessEngine};

fn main() -> ExitCode {
    if let Err(msg) = run(std::env::args().skip(1).collect()) {
        eprintln!("error: {msg}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn run(args: Vec<String>) -> Result<(), String> {
    let Some(cmd) = args.first().map(String::as_str) else {
        return Err(usage());
    };
    let rest = &args[1..];

    match cmd {
        "-h" | "--help" if rest.is_empty() => {
            eprintln!("{}", usage());
            Ok(())
        }
        "scan" => {
            let mut root: Option<PathBuf> = None;
            let mut data: Option<PathBuf> = None;
            let mut cache: Option<PathBuf> = None;
            let mut full = false;
            let mut thumbs = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--data" => {
                        data = Some(PathBuf::from(next_flag_value(rest, &mut i, "--data")?))
                    }
                    "--cache" => {
                        cache = Some(PathBuf::from(next_flag_value(rest, &mut i, "--cache")?));
                    }
                    "--full" => full = true,
                    "--thumbs" => thumbs = true,
                    other if other.starts_with('-') => {
                        return Err(format!("unknown flag: {other}\n{}", usage()));
                    }
                    pos => {
                        if root.is_some() {
                            return Err(format!("unexpected argument: {pos}\n{}", usage()));
                        }
                        root = Some(PathBuf::from(pos));
                    }
                }
                i += 1;
            }
            let root = root.ok_or_else(usage)?;
            let data = data.ok_or_else(usage)?;
            let cache = cache.ok_or_else(usage)?;

            let engine = HeadlessEngine::open(EngineConfig::new(EnginePaths::new(data, cache)))
                .map_err(|e| e.to_string())?;
            let summary = engine
                .scan_and_index(&root, full, thumbs)
                .map_err(|e| e.to_string())?;
            let stats = engine.stats().map_err(|e| e.to_string())?;
            eprintln!("scan: {summary:?}");
            eprintln!("stats: {stats:?}");
            engine.shutdown().map_err(|e| e.to_string())
        }
        "stats" => {
            let mut data: Option<PathBuf> = None;
            let mut cache: Option<PathBuf> = None;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--data" => {
                        data = Some(PathBuf::from(next_flag_value(rest, &mut i, "--data")?))
                    }
                    "--cache" => {
                        cache = Some(PathBuf::from(next_flag_value(rest, &mut i, "--cache")?));
                    }
                    other => return Err(format!("unexpected argument: {other}\n{}", usage())),
                }
                i += 1;
            }
            let data = data.ok_or_else(usage)?;
            let cache = cache.ok_or_else(usage)?;
            let engine = HeadlessEngine::open(EngineConfig::new(EnginePaths::new(data, cache)))
                .map_err(|e| e.to_string())?;
            let stats = engine.stats().map_err(|e| e.to_string())?;
            eprintln!("stats: {stats:?}");
            engine.shutdown().map_err(|e| e.to_string())
        }
        "read-thumb" => {
            let mut id: Option<FileId> = None;
            let mut data: Option<PathBuf> = None;
            let mut cache: Option<PathBuf> = None;
            let mut out: Option<PathBuf> = None;
            let mut tier = ThumbTier::Grid;
            let mut i = 0;
            while i < rest.len() {
                match rest[i].as_str() {
                    "--data" => {
                        data = Some(PathBuf::from(next_flag_value(rest, &mut i, "--data")?))
                    }
                    "--cache" => {
                        cache = Some(PathBuf::from(next_flag_value(rest, &mut i, "--cache")?));
                    }
                    "--out" => out = Some(PathBuf::from(next_flag_value(rest, &mut i, "--out")?)),
                    "--tier" => {
                        let raw = next_flag_value(rest, &mut i, "--tier")?;
                        tier = match raw.as_str() {
                            "grid" => ThumbTier::Grid,
                            "preview" => ThumbTier::Preview,
                            _ => {
                                return Err(format!(
                                    "invalid --tier '{raw}' (expected grid|preview)"
                                ));
                            }
                        };
                    }
                    other if other.starts_with('-') => {
                        return Err(format!("unknown flag: {other}\n{}", usage()));
                    }
                    pos => {
                        if id.is_some() {
                            return Err(format!("unexpected argument: {pos}\n{}", usage()));
                        }
                        let parsed = pos
                            .parse::<i64>()
                            .map_err(|_| format!("invalid file_id: {pos}"))?;
                        id = Some(FileId(parsed));
                    }
                }
                i += 1;
            }
            let id = id.ok_or_else(usage)?;
            let data = data.ok_or_else(usage)?;
            let cache = cache.ok_or_else(usage)?;
            let out = out.ok_or_else(usage)?;

            let engine = HeadlessEngine::open(EngineConfig::new(EnginePaths::new(data, cache)))
                .map_err(|e| e.to_string())?;
            let bytes = engine
                .read_thumbnail(id, tier)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("no {tier:?} thumbnail found for file_id={}", id.0))?;
            write_file_atomic(&out, &bytes)?;
            eprintln!("wrote {} bytes ({tier:?})", bytes.len());
            engine.shutdown().map_err(|e| e.to_string())
        }
        _ => Err(usage()),
    }
}

fn next_flag_value<'a>(
    args: &'a [String],
    i: &mut usize,
    flag: &str,
) -> Result<&'a String, String> {
    let next = args
        .get(*i + 1)
        .ok_or_else(|| format!("missing value for {flag}\n{}", usage()))?;
    if next.starts_with("--") {
        return Err(format!(
            "missing value for {flag} (found flag {next})\n{}",
            usage()
        ));
    }
    *i += 1;
    Ok(next)
}

fn write_file_atomic(out: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let name = out
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("thumb.jpg");
    let tmp = parent.join(format!(".{name}.{}.tmp", std::process::id()));
    let write_res = (|| -> std::io::Result<()> {
        let mut file = File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, out)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res.map_err(|e| e.to_string())
}

fn usage() -> String {
    "usage:\n  gate2_cli scan <root> --data <dir> --cache <dir> [--full] [--thumbs]\n  gate2_cli stats --data <dir> --cache <dir>\n  gate2_cli read-thumb <file_id> --data <dir> --cache <dir> --out <file> [--tier grid|preview]".to_owned()
}
