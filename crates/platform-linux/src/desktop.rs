//! Reversible per-user file associations: a desktop entry, its icon, and this app's
//! lines in `mimeapps.list` (ADR 0016, ADR 0024).
#![forbid(unsafe_code)]

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::{fs, iter};

use crate::{APP_ID, xdg};

const ICON: &[u8] = include_bytes!("../../app/assets/albumen.svg");
const SYMBOLIC_ICON: &[u8] = include_bytes!("../../app/assets/albumen-symbolic.svg");
const DEFAULTS: &str = "[Default Applications]";

/// Image types Albumen can open.
pub const MIME_TYPES: &[&str] = &[
    "image/jpeg",
    "image/png",
    "image/webp",
    "image/gif",
    "image/heic",
    "image/heif",
    "image/avif",
    "video/mp4",
    "video/quicktime",
    "video/x-m4v",
];

struct Paths {
    entry: PathBuf,
    icon: PathBuf,
    symbolic_icon: PathBuf,
    mimeapps: PathBuf,
}

impl Paths {
    fn new(data: &Path, config: &Path) -> Self {
        let icons = data.join("icons/hicolor");
        Self {
            entry: data.join(format!("applications/{APP_ID}.desktop")),
            icon: icons.join(format!("scalable/apps/{APP_ID}.svg")),
            symbolic_icon: icons.join(format!("symbolic/apps/{APP_ID}-symbolic.svg")),
            mimeapps: config.join("mimeapps.list"),
        }
    }

    fn user() -> io::Result<Self> {
        xdg::data_home()
            .zip(xdg::config_home())
            .map(|(data, config)| Self::new(&data, &config))
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))
    }
}

/// Adds Albumen to the desktop's application menu and *Open With* lists.
pub fn register(exe: &Path) -> io::Result<()> {
    let paths = Paths::user()?;
    install(&paths, exe)?;
    refresh_desktop_caches(&paths);
    Ok(())
}

fn install(paths: &Paths, exe: &Path) -> io::Result<()> {
    let entry = desktop_entry(exe)?;
    xdg::write_atomic(&paths.icon, ICON)?;
    xdg::write_atomic(&paths.symbolic_icon, SYMBOLIC_ICON)?;
    xdg::write_atomic(&paths.entry, entry.as_bytes())
}

/// Removes everything [`register`] and [`make_default`] added. Programs that were
/// the default before Albumen become the default again.
pub fn unregister() -> io::Result<()> {
    let paths = Paths::user()?;
    uninstall(&paths)?;
    refresh_desktop_caches(&paths);
    Ok(())
}

fn uninstall(paths: &Paths) -> io::Result<()> {
    edit_mimeapps(paths, without_app)?;
    for path in [&paths.entry, &paths.icon, &paths.symbolic_icon] {
        match fs::remove_file(path) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
            _ => {}
        }
    }
    Ok(())
}

/// Whether `exe` was installed by a package, which brought a desktop entry for all users.
/// There is nothing to register then, and nothing that could be removed.
pub fn is_from_package(exe: &Path) -> bool {
    exe.starts_with("/usr") && system_entry().is_file()
}

fn system_entry() -> PathBuf {
    PathBuf::from(format!("/usr/share/applications/{APP_ID}.desktop"))
}

/// Makes Albumen the default viewer for every type it opens. Needs [`register`] or a package.
pub fn make_default() -> io::Result<()> {
    let paths = Paths::user()?;
    if !paths.entry.is_file() && !system_entry().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "register Albumen first",
        ));
    }
    edit_mimeapps(&paths, with_app_first)
}

/// The registered executable when it is no longer `exe`.
pub fn stale_registration(exe: &Path) -> Option<PathBuf> {
    let entry = fs::read_to_string(Paths::user().ok()?.entry).ok()?;
    let registered = entry.lines().find_map(|l| l.strip_prefix("TryExec="))?;
    let registered = PathBuf::from(unescape(registered));
    (registered != exe).then_some(registered)
}

/// Opens a folder in the file manager.
pub fn open_folder(dir: &Path) -> io::Result<()> {
    Command::new("xdg-open")
        .arg(dir)
        .stdin(Stdio::null())
        .spawn()
        .map(|_| ())
}

fn desktop_entry(exe: &Path) -> io::Result<String> {
    let exe = exe
        .to_str()
        .filter(|path| !path.contains(['\n', '\r']))
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    Ok(format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Albumen\n\
         GenericName=Photo Library\n\
         GenericName[zh_CN]=照片图库\n\
         Comment=Browse photos and view images\n\
         Comment[zh_CN]=浏览照片与查看图片\n\
         Icon={APP_ID}\n\
         TryExec={}\n\
         Exec={} %f\n\
         Terminal=false\n\
         Categories=Graphics;Photography;Viewer;\n\
         MimeType={};\n\
         StartupNotify=true\n\
         StartupWMClass={APP_ID}\n",
        escape(exe),
        escape(&quote_argument(exe)),
        MIME_TYPES.join(";"),
    ))
}

/// Escapes a desktop entry string value.
fn escape(value: &str) -> String {
    value.replace('\\', "\\\\")
}

fn unescape(value: &str) -> String {
    value.replace("\\\\", "\\")
}

/// Quotes one `Exec` argument. `%` would otherwise start a field code.
fn quote_argument(argument: &str) -> String {
    let mut out = String::from("\"");
    for c in argument.chars() {
        match c {
            '"' | '`' | '$' | '\\' => out.extend(['\\', c]),
            '%' => out.push_str("%%"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

fn edit_mimeapps(paths: &Paths, edit: impl FnOnce(&str) -> String) -> io::Result<()> {
    let old = match fs::read_to_string(&paths.mimeapps) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
        other => other?,
    };
    let new = edit(&old);
    if new == old {
        return Ok(());
    }
    xdg::write_atomic(&paths.mimeapps, new.as_bytes())
}

fn is_ours(app: &str) -> bool {
    app.strip_suffix(".desktop") == Some(APP_ID)
}

/// Drops this app from every `type=app;app;` line and keeps all other text.
fn without_app(list: &str) -> String {
    let mut out = String::with_capacity(list.len());
    for line in list.lines() {
        let kept = match line.split_once('=') {
            Some((mime, apps)) if apps.split(';').any(is_ours) => {
                let rest: Vec<_> = apps
                    .split(';')
                    .filter(|app| !app.is_empty() && !is_ours(app))
                    .collect();
                if rest.is_empty() {
                    continue;
                }
                format!("{mime}={};", rest.join(";"))
            }
            _ => line.to_owned(),
        };
        out.push_str(&kept);
        out.push('\n');
    }
    out
}

/// Puts this app first for each of its types, ahead of the previous default.
fn with_app_first(list: &str) -> String {
    let list = without_app(list);
    let mut missing: Vec<_> = MIME_TYPES.to_vec();
    let mut lines: Vec<String> = Vec::new();
    let mut section_end = None;
    let mut in_defaults = false;
    for line in list.lines() {
        if line.trim_start().starts_with('[') {
            in_defaults = line.trim() == DEFAULTS;
        }
        let ours = line.split_once('=').and_then(|(mime, apps)| {
            let index = missing
                .iter()
                .position(|m| in_defaults && *m == mime.trim())?;
            missing.remove(index);
            Some(format!("{}={APP_ID}.desktop;{apps}", mime.trim()))
        });
        lines.push(ours.unwrap_or_else(|| line.to_owned()));
        if in_defaults && !line.trim().is_empty() {
            section_end = Some(lines.len());
        }
    }
    let added = missing.iter().map(|m| format!("{m}={APP_ID}.desktop;"));
    match section_end {
        Some(end) => {
            lines.splice(end..end, added);
        }
        None => lines.extend(iter::once(DEFAULTS.to_owned()).chain(added)),
    }
    lines.join("\n") + "\n"
}

/// Best effort. Desktops without these tools notice the new files by themselves.
fn refresh_desktop_caches(paths: &Paths) {
    let Some(applications) = paths.entry.parent() else {
        return;
    };
    let _ = Command::new("update-desktop-database")
        .arg(applications)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packages_bring_the_same_entry() {
        let packaged =
            include_str!("../../../packaging/linux/io.github.billblueinnit.albumen.desktop");
        assert_eq!(
            packaged,
            desktop_entry(Path::new("/usr/bin/albumen")).unwrap()
        );
    }

    #[test]
    fn exec_line_survives_special_characters() {
        let entry = desktop_entry(Path::new(r#"/opt/my app/50% "a$b\c"#)).unwrap();
        let line = |key| entry.lines().find_map(|l| l.strip_prefix(key)).unwrap();
        assert_eq!(line("Exec="), r#""/opt/my app/50%% \\"a\\$b\\\\c" %f"#);
        assert_eq!(unescape(line("TryExec=")), r#"/opt/my app/50% "a$b\c"#);
        assert!(desktop_entry(Path::new("/opt/a\nExec=evil")).is_err());
    }

    #[test]
    fn default_viewer_is_reversible() {
        let before = "# mine\n[Default Applications]\nimage/png=gimp.desktop;\ntext/plain=kate.desktop\n\n[Added Associations]\nimage/png=gimp.desktop;\n";
        let set = with_app_first(before);
        assert!(set.contains(&format!("image/png={APP_ID}.desktop;gimp.desktop;\n")));
        assert!(set.contains(&format!("image/avif={APP_ID}.desktop;\n")));
        let defaults = set.split("[Added Associations]").next().unwrap();
        assert_eq!(defaults.matches(APP_ID).count(), MIME_TYPES.len());
        assert_eq!(
            with_app_first(&set),
            set,
            "setting it twice changes nothing"
        );
        assert_eq!(without_app(&set), before);
        assert_eq!(without_app(&with_app_first("")), format!("{DEFAULTS}\n"));
    }

    #[test]
    fn install_and_uninstall_leave_no_files() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(&dir.path().join("data"), &dir.path().join("config"));
        install(&paths, Path::new("/opt/albumen")).unwrap();
        edit_mimeapps(&paths, with_app_first).unwrap();
        assert!(paths.entry.is_file() && paths.icon.is_file());
        uninstall(&paths).unwrap();
        assert!(!paths.entry.exists() && !paths.icon.exists() && !paths.symbolic_icon.exists());
        uninstall(&paths).unwrap();
    }
}
