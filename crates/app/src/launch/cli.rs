//! Command-line options and the software-renderer relaunch.
#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::{Command, ExitCode};

use albumen_core_api::viewer::is_video;

use crate::format::UiLocale;

const MAX_CLI_ITEMS: usize = 10_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RendererChoice {
    FemtoVg,
    Software,
}

impl RendererChoice {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::FemtoVg => "femtovg",
            Self::Software => "software",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThemePreset {
    Light,
    Dark,
    HighContrast,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CliOptions {
    pub help: bool,
    pub smoke_test: bool,
    pub smoke_resize: bool,
    pub smoke_library: bool,
    pub bench_grid: bool,
    pub bench_motion: bool,
    pub renderer: Option<RendererChoice>,
    pub fallback_attempted: bool,
    pub items: usize,
    pub items_explicit: bool,
    pub simulate_decode_ms: u16,
    pub theme: ThemePreset,
    pub theme_explicit: bool,
    pub reduced_motion: bool,
    pub locale: Option<UiLocale>,
    pub locale_warning: Option<String>,
    pub open_file: Option<PathBuf>,
    pub raw_args: Vec<String>,
}

impl CliOptions {
    fn parse_from(raw_args: Vec<String>) -> Result<Self, String> {
        let mut opts = Self {
            help: false,
            smoke_test: false,
            smoke_resize: false,
            smoke_library: false,
            bench_grid: false,
            bench_motion: false,
            renderer: None,
            fallback_attempted: false,
            items: 100_000,
            items_explicit: false,
            simulate_decode_ms: 0,
            theme: ThemePreset::Dark,
            theme_explicit: false,
            reduced_motion: false,
            locale: None,
            locale_warning: None,
            open_file: None,
            raw_args: raw_args.clone(),
        };

        let mut i = 0;
        while i < raw_args.len() {
            let arg = raw_args[i].as_str();
            match arg {
                "-h" | "--help" => opts.help = true,
                "--smoke-test" => opts.smoke_test = true,
                "--smoke-resize" => {
                    opts.smoke_test = true;
                    opts.smoke_resize = true;
                }
                "--smoke-library" => {
                    opts.smoke_test = true;
                    opts.smoke_library = true;
                }
                "--bench-grid" => opts.bench_grid = true,
                "--bench-motion" => opts.bench_motion = true,
                "--fallback-attempted" => opts.fallback_attempted = true,
                "--high-contrast" => {
                    opts.theme = ThemePreset::HighContrast;
                    opts.theme_explicit = true;
                }
                "--reduced-motion" => opts.reduced_motion = true,
                "--renderer" => {
                    let val = take_flag_value(&raw_args, &mut i, "--renderer")?;
                    opts.renderer = Some(match val {
                        "femtovg" => RendererChoice::FemtoVg,
                        "software" => RendererChoice::Software,
                        other => return Err(format!("unknown renderer `{other}`")),
                    });
                }
                "--items" => {
                    let val = take_flag_value(&raw_args, &mut i, "--items")?;
                    let parsed = val
                        .parse::<usize>()
                        .map_err(|_| format!("invalid --items value `{val}`"))?;
                    if parsed > MAX_CLI_ITEMS {
                        return Err(format!(
                            "--items value `{parsed}` exceeds maximum {MAX_CLI_ITEMS}"
                        ));
                    }
                    opts.items = parsed;
                    opts.items_explicit = true;
                }
                "--simulate-decode-ms" => {
                    let val = take_flag_value(&raw_args, &mut i, "--simulate-decode-ms")?;
                    opts.simulate_decode_ms = val
                        .parse::<u16>()
                        .map_err(|_| format!("invalid --simulate-decode-ms value `{val}`"))?;
                }
                "--theme" => {
                    let val = take_flag_value(&raw_args, &mut i, "--theme")?;
                    opts.theme = match val {
                        "light" => ThemePreset::Light,
                        "dark" => ThemePreset::Dark,
                        "hc" | "high-contrast" => ThemePreset::HighContrast,
                        other => return Err(format!("unknown --theme value `{other}`")),
                    };
                    opts.theme_explicit = true;
                }
                "--locale" => {
                    let val = take_flag_value(&raw_args, &mut i, "--locale")?;
                    let lower = val.trim().to_ascii_lowercase();
                    if !lower.starts_with("en") && !lower.starts_with("zh") {
                        opts.locale_warning = Some(format!(
                            "unrecognized --locale `{val}`; falling back to `en`"
                        ));
                    }
                    opts.locale = Some(UiLocale::from_tag(val));
                }
                other if !other.starts_with('-') => {
                    if opts.open_file.is_none() {
                        // Resolve relative videos before IPC, while the caller's
                        // working directory is still available.
                        let path = PathBuf::from(other);
                        opts.open_file = Some(if is_video(&path) && path.is_relative() {
                            std::path::absolute(path).map_err(|_| "invalid video path")?
                        } else {
                            path
                        });
                    } else {
                        return Err(format!("unexpected extra argument `{other}`"));
                    }
                }
                other => return Err(format!("unknown argument `{other}`")),
            }
            i += 1;
        }
        if opts.smoke_resize
            && (opts.bench_grid
                || opts.bench_motion
                || opts.smoke_library
                || opts.open_file.is_some())
        {
            return Err("--smoke-resize requires the synthetic grid without a file".into());
        }
        if opts.bench_grid && opts.bench_motion {
            return Err("--bench-grid and --bench-motion cannot run together".into());
        }
        Ok(opts)
    }

    pub(crate) fn parse() -> Result<Self, String> {
        let mut opts = Self::parse_from(std::env::args().skip(1).collect())?;
        // A running instance has another working directory, and scans refuse symlinks,
        // which Linux users commonly keep in their photo folders.
        if let Some(path) = opts.open_file.take() {
            let resolved = if cfg!(unix) {
                std::fs::canonicalize(&path)
            } else {
                std::path::absolute(&path)
            };
            opts.open_file = Some(resolved.unwrap_or(path));
        }
        Ok(opts)
    }

    /// Whether a person started the app, as opposed to a smoke test or benchmark.
    pub(crate) const fn is_normal_launch(&self) -> bool {
        !self.smoke_test && !self.bench_grid && !self.bench_motion
    }

    /// Whether the timeline shows indexed folders instead of synthetic items.
    pub(crate) const fn uses_library(&self) -> bool {
        self.smoke_library || self.bench_motion || (self.is_normal_launch() && !self.items_explicit)
    }

    /// Whether a renderer failure may relaunch with the software renderer.
    pub(crate) const fn can_fall_back(&self) -> bool {
        !self.fallback_attempted && self.renderer.is_none()
    }
}

fn take_flag_value<'a>(args: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, String> {
    let next = args
        .get(*i + 1)
        .map(String::as_str)
        .filter(|v| !v.starts_with("--"))
        .ok_or_else(|| format!("missing value for {flag}"))?;
    *i += 1;
    Ok(next)
}

pub(crate) fn print_usage() {
    eprintln!(
        "albumen {}\n\
         Usage: albumen [OPTIONS] [FILE]\n\
         \n\
         Options:\n\
           -h, --help                     Show this help message and exit\n\
               --smoke-test               Check synthetic grid or playback of a supplied video\n\
               --smoke-resize             Verify initial size, responsive layout and maximize/restore\n\
               --smoke-library            Verify a portable test library renders cached photos\n\
               --bench-grid               Run scripted 100k scroll/scrub/idle benchmark\n\
              --bench-motion             Record frame times of viewer and grid animations\n\
               --renderer <femtovg|software>  Force Slint renderer backend\n\
               --items <N>                Synthetic item count (max {MAX_CLI_ITEMS})\n\
               --simulate-decode-ms <M>   Synthetic per-thumbnail decode delay (ms)\n\
               --theme <light|dark|hc>    Initial color theme preset\n\
               --high-contrast            Shorthand for --theme hc\n\
               --reduced-motion           Set Metrics.reduced-motion = true\n\
               --locale <en|zh_CN>        Override UI locale",
        albumen_core_api::VERSION
    );
}

/// Runs the same command again with the software renderer.
pub(crate) fn try_reexec_software_fallback(opts: &CliOptions, reason: &str) -> ExitCode {
    eprintln!("albumen: renderer init failed ({reason}); retrying with --renderer software");
    let Ok(exe) = std::env::current_exe() else {
        eprintln!("albumen: failed to resolve current executable for software fallback");
        return ExitCode::FAILURE;
    };
    let mut cmd = Command::new(exe);
    for arg in &opts.raw_args {
        cmd.arg(arg);
    }
    cmd.arg("--renderer").arg("software");
    cmd.arg("--fallback-attempted");
    match cmd.status() {
        Ok(status) if status.success() => ExitCode::SUCCESS,
        Ok(status) => {
            eprintln!("albumen: software fallback exited with {status}");
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("albumen: failed to launch software fallback: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn cli_parse_valid_flags_and_help() {
        let h = CliOptions::parse_from(args(&["--help"])).unwrap();
        assert!(h.help);

        let opts = CliOptions::parse_from(args(&[
            "--bench-grid",
            "--renderer",
            "software",
            "--items",
            "250",
            "--simulate-decode-ms",
            "4",
            "--theme",
            "hc",
            "--reduced-motion",
            "--locale",
            "zh_CN",
        ]))
        .unwrap();
        assert!(opts.bench_grid);
        let motion = CliOptions::parse_from(args(&["--bench-motion"])).unwrap();
        assert!(motion.bench_motion && !motion.is_normal_launch());
        assert_eq!(opts.renderer, Some(RendererChoice::Software));
        assert_eq!(opts.items, 250);
        assert_eq!(opts.simulate_decode_ms, 4);
        assert_eq!(opts.theme, ThemePreset::HighContrast);
        assert!(opts.theme_explicit);
        assert!(opts.reduced_motion);
        assert_eq!(opts.locale, Some(UiLocale::ZhCn));
        assert!(opts.locale_warning.is_none());
        assert!(opts.open_file.is_none());
        assert!(!opts.is_normal_launch() && !opts.can_fall_back());
        let plain = CliOptions::parse_from(Vec::new()).unwrap();
        assert!(plain.is_normal_launch() && plain.uses_library() && plain.can_fall_back());
        let synthetic = CliOptions::parse_from(args(&["--items", "5"])).unwrap();
        assert!(synthetic.is_normal_launch() && !synthetic.uses_library());
    }

    #[test]
    fn cli_parse_accepts_single_positional_file_and_rejects_bad_flags() {
        let with_file =
            CliOptions::parse_from(args(&["--theme", "dark", r"C:\Photos\shot.jpg"])).unwrap();
        assert_eq!(
            with_file.open_file,
            Some(PathBuf::from(r"C:\Photos\shot.jpg"))
        );
        assert!(CliOptions::parse_from(args(&["a.jpg", "b.jpg"])).is_err());
        let movie = CliOptions::parse_from(args(&["--smoke-test", "clip.MP4"])).unwrap();
        assert!(
            movie
                .open_file
                .is_some_and(|p| p.is_absolute() && is_video(&p))
        );

        assert!(CliOptions::parse_from(args(&["--renderer", "--items", "10"])).is_err());
        assert!(CliOptions::parse_from(args(&["--items", "99999999"])).is_err());
        assert!(CliOptions::parse_from(args(&["--theme", "neon"])).is_err());
        assert!(CliOptions::parse_from(args(&["--bogus"])).is_err());

        let warn = CliOptions::parse_from(args(&["--locale", "xx-YY"])).unwrap();
        assert!(warn.locale_warning.is_some());
        assert_eq!(warn.locale, Some(UiLocale::En));
    }
}
