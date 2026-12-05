use serde::Deserialize;
use std::{
    collections::HashMap,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

use crate::{error::ManndError, safe_fs::SafeDir};

/// Location of the configuration directory relative to the home directory
pub const CONFIG_DIR: &str = ".config/mannd";
/// Location of default settings in mannd repo since we run from target/debug/tui
const DEFAULT_SETTINGS: &str = include_str!("../../etc/settings.conf");

#[derive(Debug, Deserialize)]
pub struct AppConfig {
    pub storage: StorageConfig,
    pub debug: DebugConfig,
    pub theme: ThemeConfig,
    pub keybinds: HashMap<String, String>,
}

#[derive(Debug, Deserialize)]
pub struct StorageConfig {
    pub path: String,
}

#[derive(Debug, Deserialize)]
pub struct DebugConfig {
    pub max_log_level: String,
}

#[derive(Debug, Deserialize)]
pub struct ThemeConfig {
    pub selected: String,
    pub palettes: HashMap<String, ThemePalette>,
}

#[derive(Debug, Deserialize)]
pub struct ThemePalette {
    pub background: String,
    pub foreground: String,
    pub muted: String,
    pub error: String,
    pub warning: String,
    pub success: String,
    pub info: String,
    pub primary: String,
    pub secondary: String,
    pub tertiary: String,
    pub accent: String,
}

impl AppConfig {
    /// Loads `settings.conf` from the configuration directory under `home`.
    ///
    /// Loads settings without letting the root daemon create files for the user.
    pub fn load(home: &Path, uid: u32) -> Result<Self, ManndError> {
        let raw = load_raw_settings(home, uid)?;
        let path = home.join(CONFIG_DIR).join("settings.conf");
        let mut conf: Self = ron::from_str(&raw)
            .map_err(|e| ManndError::InvalidPropertyFormat(format!("{}: {e}", path.display())))?;
        conf.storage.path = resolve_storage_path(home, &conf.storage.path)?
            .to_string_lossy()
            .into_owned();
        Ok(conf)
    }
}

fn load_raw_settings(home: &Path, uid: u32) -> Result<String, ManndError> {
    const MAX_CONFIG_SIZE: usize = 1024 * 1024;
    let home_dir = SafeDir::open_home(home, uid)?;
    let running_as_user = unsafe { libc::geteuid() } == uid;
    let config_dir = if running_as_user {
        Some(home_dir.ensure_relative(Path::new(CONFIG_DIR), uid)?)
    } else {
        match home_dir.open_relative(Path::new(CONFIG_DIR)) {
            Ok(dir) => Some(dir),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        }
    };
    let Some(dir) = config_dir else {
        return Ok(DEFAULT_SETTINGS.to_owned());
    };

    match dir.read_to_string("settings.conf", MAX_CONFIG_SIZE) {
        Ok(raw) => Ok(raw),
        Err(e) if e.kind() == ErrorKind::NotFound && !running_as_user => {
            Ok(DEFAULT_SETTINGS.to_owned())
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            match dir.create_user_file("settings.conf", DEFAULT_SETTINGS.as_bytes(), uid) {
                Ok(()) => Ok(DEFAULT_SETTINGS.to_owned()),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                    Ok(dir.read_to_string("settings.conf", MAX_CONFIG_SIZE)?)
                }
                Err(e) => Err(e.into()),
            }
        }
        Err(e) => Err(e.into()),
    }
}

fn resolve_storage_path(home: &Path, configured: &str) -> Result<PathBuf, ManndError> {
    let invalid =
        || ManndError::OperationFailed("Storage path must be within the user's home".into());
    if configured.is_empty() || configured.as_bytes().contains(&0) || !home.is_absolute() {
        return Err(invalid());
    }

    let candidate = if let Some(rest) = configured.strip_prefix("${HOME}") {
        if !rest.is_empty() && !rest.starts_with('/') {
            return Err(invalid());
        }
        home.join(rest.trim_start_matches('/'))
    } else {
        PathBuf::from(configured)
    };
    if !candidate.is_absolute()
        || !candidate.starts_with(home)
        || candidate
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(invalid());
    }

    Ok(candidate.join("mannd"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn uid() -> u32 {
        unsafe { libc::geteuid() }
    }

    #[test]
    fn missing_file_is_created_from_defaults() {
        let home = tempfile::tempdir().unwrap();

        let conf = AppConfig::load(home.path(), uid()).unwrap();

        let written = fs::read_to_string(home.path().join(CONFIG_DIR).join("settings.conf"));
        assert_eq!(written.unwrap(), DEFAULT_SETTINGS);
        assert_eq!(
            conf.storage.path,
            format!("{}/.local/state/mannd", home.path().display())
        );
    }

    #[test]
    fn malformed_file_is_an_error() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(CONFIG_DIR);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("settings.conf"), "(storage: (path: 3").unwrap();

        let err = AppConfig::load(home.path(), uid()).unwrap_err();

        assert!(matches!(err, ManndError::InvalidPropertyFormat(_)), "{err}");
        assert!(err.to_string().contains("settings.conf"), "{err}");
    }

    #[test]
    fn embedded_default_binds_backspace() {
        let conf: AppConfig = ron::from_str(DEFAULT_SETTINGS).unwrap();

        assert_eq!(conf.keybinds["<BS>"], "backspace");
        assert!(conf.theme.palettes.contains_key(&conf.theme.selected));
    }
}
