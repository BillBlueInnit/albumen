//! XDG base directories and the file writes that share them.
#![forbid(unsafe_code)]

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// `$XDG_DATA_HOME`, or `~/.local/share`.
pub fn data_home() -> Option<PathBuf> {
    base_dir("XDG_DATA_HOME", ".local/share")
}

/// `$XDG_CONFIG_HOME`, or `~/.config`.
pub fn config_home() -> Option<PathBuf> {
    base_dir("XDG_CONFIG_HOME", ".config")
}

/// `$XDG_CACHE_HOME`, or `~/.cache`.
pub fn cache_home() -> Option<PathBuf> {
    base_dir("XDG_CACHE_HOME", ".cache")
}

/// `$XDG_RUNTIME_DIR`, which only this user can access. It has no safe fallback.
pub fn runtime_dir() -> Option<PathBuf> {
    absolute_env("XDG_RUNTIME_DIR").filter(|dir| dir.is_dir())
}

/// The user's folder for pictures (`xdg-user-dirs`), if it exists.
pub fn pictures_dir() -> Option<PathBuf> {
    let home = absolute_env("HOME")?;
    let config = fs::read_to_string(config_home()?.join("user-dirs.dirs")).unwrap_or_default();
    let dir = if config
        .lines()
        .any(|line| line.trim().starts_with("XDG_PICTURES_DIR="))
    {
        pictures_entry(&config, &home)?
    } else {
        home.join("Pictures")
    };
    // Desktops without such a folder point the entry at the home folder itself.
    (dir != home && dir.parent().is_some()).then_some(dir)
}

fn pictures_entry(config: &str, home: &Path) -> Option<PathBuf> {
    let value = config
        .lines()
        .find_map(|line| line.trim().strip_prefix("XDG_PICTURES_DIR="))?
        .trim()
        .trim_matches('"');
    match value.strip_prefix("$HOME") {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            Some(home.join(rest.trim_start_matches('/')))
        }
        Some(_) => None,
        None => Some(PathBuf::from(value)).filter(|dir| dir.is_absolute()),
    }
}

fn base_dir(variable: &str, below_home: &str) -> Option<PathBuf> {
    absolute_env(variable).or_else(|| Some(absolute_env("HOME")?.join(below_home)))
}

/// The specification tells applications to ignore relative paths.
fn absolute_env(variable: &str) -> Option<PathBuf> {
    std::env::var_os(variable)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

/// Replaces `path` in one step, so other programs never read a partial file.
pub(crate) fn write_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    // Dotfile managers keep configuration behind symlinks. Replace the real file.
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let parent = target
        .parent()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    fs::create_dir_all(parent)?;
    let mut name = target.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".albumen-tmp-{}", std::process::id()));
    let staged = parent.join(name);
    let result = File::create(&staged)
        .and_then(|mut file| {
            file.write_all(contents)?;
            file.sync_all()
        })
        .and_then(|()| fs::rename(&staged, &target));
    if result.is_err() {
        let _ = fs::remove_file(&staged);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_folder_follows_the_desktop() {
        let home = Path::new("/home/me");
        let entry = |line: &str| pictures_entry(line, home);
        let zh = "# comment\nXDG_PICTURES_DIR=\"$HOME/图片\"\n";
        assert_eq!(entry(zh), Some(home.join("图片")));
        assert_eq!(
            entry("XDG_PICTURES_DIR=\"$HOME/\""),
            Some(home.to_path_buf())
        );
        assert_eq!(
            entry("XDG_PICTURES_DIR=\"/mnt/fotos\""),
            Some("/mnt/fotos".into())
        );
        assert_eq!(entry("XDG_PICTURES_DIR=\"$HOMELESS/photos\""), None);
        assert_eq!(entry("XDG_MUSIC_DIR=\"$HOME/Music\""), None);
    }
}
