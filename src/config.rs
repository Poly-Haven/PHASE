use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Who issued the tokens below. Empty in configs older than 1.11.0, whose tokens are Auth0's.
    #[serde(default)]
    pub auth_issuer: String,
    #[serde(default)]
    pub auth_access_token: String,
    #[serde(default)]
    pub auth_refresh_token: String,
    #[serde(default)]
    pub auth_expires_at: Option<u64>,
    #[serde(default = "default_open_notion_links_in_desktop_app")]
    pub open_notion_links_in_desktop_app: bool,
    #[serde(default = "default_prod_root")]
    pub prod_root: PathBuf,
    #[serde(default = "default_local_root")]
    pub local_root: PathBuf,
    /// Root of the archive drive. An asset's archived files live at
    /// `archive_root\{HDRIs|Textures}\{slug}` (note: no `Assets` segment,
    /// unlike `prod_root`).
    #[serde(default = "default_archive_root")]
    pub archive_root: PathBuf,
    /// Root for memory-card ingest. A card's files land at `ingest_root\{card}`, mirroring
    /// the card's own folder tree. Note this sits beside `prod_root`, not inside it.
    #[serde(default = "default_ingest_root")]
    pub ingest_root: PathBuf,
    /// Path to the Affinity Photo executable, used by the "Open Asset with
    /// Affinity" context-menu action. User-editable in Settings.
    #[serde(default = "default_affinity_path")]
    pub affinity_path: PathBuf,
    /// Last selected asset-type tab ("HDRIs" or "Textures").
    #[serde(default)]
    pub last_tab: String,
    /// Last selected asset-type labels. Replaces `last_tab` while keeping it for migration.
    #[serde(default)]
    pub last_asset_types: Vec<String>,
    /// Last selected author filter, shared across asset-type selections.
    #[serde(default)]
    pub last_author_filter: String,
    /// Last selected author filters, shared across asset-type selections.
    #[serde(default)]
    pub last_author_filters: Vec<String>,
    /// Last selected author filters per asset-type label.
    #[serde(default)]
    pub last_author_filters_by_type: std::collections::HashMap<String, Vec<String>>,
    /// Last author filter per asset-type label.
    #[serde(default)]
    pub last_filters: std::collections::HashMap<String, String>,
    #[serde(default)]
    pub window_size: Option<[f32; 2]>,
    #[serde(default)]
    pub window_pos: Option<[f32; 2]>,
    /// Last selected status group filters (e.g. ["InProgress", "ToDo"]).
    #[serde(default)]
    pub last_selected_status_groups: Vec<crate::notion::StatusGroup>,
    /// PHASE version the user was last shown release notes for. Drives the
    /// "What's new" dialog after an update installs itself.
    #[serde(default)]
    pub last_run_version: Option<String>,
}

fn default_prod_root() -> PathBuf {
    PathBuf::from(r"P:\Assets")
}
fn default_local_root() -> PathBuf {
    PathBuf::from(r"C:\PHASE")
}
fn default_archive_root() -> PathBuf {
    PathBuf::from(r"A:\")
}
fn default_ingest_root() -> PathBuf {
    PathBuf::from(r"P:\_INGEST")
}
fn default_affinity_path() -> PathBuf {
    // Per-user install location under %LOCALAPPDATA%\Microsoft\WindowsApps.
    dirs::data_local_dir()
        .map(|dir| dir.join(r"Microsoft\WindowsApps\AffinityPhoto2.exe"))
        .unwrap_or_else(|| {
            PathBuf::from(r"C:\Users\gregz\AppData\Local\Microsoft\WindowsApps\AffinityPhoto2.exe")
        })
}
fn default_open_notion_links_in_desktop_app() -> bool {
    false
}

impl Default for Config {
    fn default() -> Self {
        Self {
            auth_issuer: String::new(),
            auth_access_token: String::new(),
            auth_refresh_token: String::new(),
            auth_expires_at: None,
            open_notion_links_in_desktop_app: default_open_notion_links_in_desktop_app(),
            prod_root: default_prod_root(),
            local_root: default_local_root(),
            archive_root: default_archive_root(),
            ingest_root: default_ingest_root(),
            affinity_path: default_affinity_path(),
            last_tab: String::new(),
            last_asset_types: Vec::new(),
            last_author_filter: String::new(),
            last_author_filters: Vec::new(),
            last_author_filters_by_type: std::collections::HashMap::new(),
            last_filters: std::collections::HashMap::new(),
            last_selected_status_groups: Vec::new(),
            window_size: None,
            window_pos: None,
            last_run_version: None,
        }
    }
}

impl Config {
    pub fn can_refresh_access_token(&self) -> bool {
        !self.auth_refresh_token.trim().is_empty()
    }

    pub fn has_access_token(&self) -> bool {
        !self.auth_access_token.trim().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    #[test]
    fn a_debug_build_never_touches_the_installed_copys_config() {
        // Sharing it means sharing the rotating refresh token, which logs the real
        // app out from under whoever is using it.
        let name = super::config_path()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        if cfg!(debug_assertions) {
            assert_eq!(name, "config.debug.toml");
        } else {
            assert_eq!(name, "config.toml");
        }
    }

    #[test]
    fn auth_tokens_default_to_empty_and_legacy_notion_token_is_ignored() {
        let cfg: super::Config = toml::from_str(
            r#"
notion_token = "legacy-secret-that-must-not-be-used"
auth_access_token = "access"
auth_refresh_token = "refresh"
auth_expires_at = 12345
local_root = "C:\\PHASE"
"#,
        )
        .unwrap();

        assert_eq!(cfg.auth_access_token, "access");
        assert_eq!(cfg.auth_refresh_token, "refresh");
        assert_eq!(cfg.auth_expires_at, Some(12345));
        assert!(!cfg.open_notion_links_in_desktop_app);
        assert_eq!(
            toml::to_string(&cfg).unwrap().contains("notion_token"),
            false
        );

        let default_cfg = super::Config::default();
        assert!(default_cfg.auth_access_token.is_empty());
        assert!(default_cfg.auth_refresh_token.is_empty());
        assert_eq!(default_cfg.auth_expires_at, None);
    }

    /// A new field without `#[serde(default)]` would make every existing config.toml fail
    /// to parse, and `main`'s `unwrap_or_default()` would then silently boot with blank
    /// auth tokens and reset roots — which `on_exit` would save back over the real file.
    #[test]
    fn a_config_written_before_ingest_existed_still_loads() {
        let cfg: super::Config = toml::from_str(
            r#"
auth_access_token = "access"
auth_refresh_token = "refresh"
local_root = "C:\\PHASE"
"#,
        )
        .unwrap();
        assert_eq!(cfg.auth_access_token, "access");
        assert_eq!(cfg.ingest_root, PathBuf::from(r"P:\_INGEST"));
    }

    #[test]
    fn stored_credentials_are_recognised_as_refreshable() {
        let cfg = super::Config {
            auth_access_token: "access".into(),
            auth_refresh_token: "refresh".into(),
            auth_expires_at: Some(1_000),
            ..Default::default()
        };

        assert!(cfg.has_access_token());
        assert!(cfg.can_refresh_access_token());
        assert!(!super::Config::default().can_refresh_access_token());
    }

    #[test]
    fn saving_refreshed_tokens_leaves_the_other_settings_alone() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("config.toml");
        let cfg = super::Config {
            auth_refresh_token: "spent".into(),
            local_root: PathBuf::from(r"D:\elsewhere"),
            ..Default::default()
        };
        super::save_to_path(&path, &cfg).unwrap();

        let tokens = crate::auth::AuthTokens {
            access_token: "access".into(),
            refresh_token: "fresh".into(),
            expires_at: Some(1),
        };
        super::save_tokens(&path, &tokens).unwrap();

        let saved = super::load_from_path(&path).unwrap();
        assert_eq!(saved.auth_refresh_token, "fresh");
        assert_eq!(saved.auth_issuer, crate::auth::ISSUER);
        assert_eq!(saved.local_root, PathBuf::from(r"D:\elsewhere"));
    }

    #[test]
    fn load_recovers_from_a_corrupted_primary_config_using_the_backup() {
        let temp = tempfile::tempdir().unwrap();

        let mut cfg = super::Config::default();
        cfg.auth_access_token = "access".into();
        cfg.auth_refresh_token = "refresh".into();
        cfg.auth_expires_at = Some(12345);
        cfg.local_root = PathBuf::from(r"C:\PHASE");
        let config_path = temp.path().join("config.toml");
        super::save_to_path(&config_path, &cfg).unwrap();

        let mut updated = cfg.clone();
        updated.local_root = PathBuf::from(r"C:\PHASE\changed");
        super::save_to_path(&config_path, &updated).unwrap();

        std::fs::write(&config_path, "this is not valid toml").unwrap();

        let loaded = super::load_from_path(&config_path).unwrap();
        assert_eq!(loaded.auth_access_token, "access");
        assert_eq!(loaded.auth_refresh_token, "refresh");
        assert_eq!(loaded.auth_expires_at, Some(12345));
        assert_eq!(loaded.local_root, PathBuf::from(r"C:\PHASE"));
    }
}

/// Returns `%APPDATA%\phase`, creating it if missing.
pub fn app_dir() -> Result<PathBuf> {
    let base = dirs::config_dir().context("could not locate %APPDATA%")?;
    let dir = base.join("phase");
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

/// Where settings and login tokens live.
///
/// Debug builds get their own file. They already talk to a different backend
/// (`auth::phase_api_base_url`), but the sharp edge is the tokens: the issuer rotates the
/// refresh token on every use, so a developer's build and the installed copy sharing one
/// file means whichever refreshes second presents a token the other already spent, gets a
/// 403, and throws an unasked-for browser login at whoever is using the real app — which
/// then fails its callback when the developer's build is closed. Same reasoning as
/// `AUTO_UPDATE_ENABLED`: a build from `cargo run` must not reach into the installation's
/// state. The cost is logging the debug build in once, separately.
pub fn config_path() -> Result<PathBuf> {
    let name = if cfg!(debug_assertions) {
        "config.debug.toml"
    } else {
        "config.toml"
    };
    Ok(app_dir()?.join(name))
}

pub fn log_path() -> Result<PathBuf> {
    Ok(app_dir()?.join("phase.log"))
}

/// Returns `%APPDATA%\phase\cache`, creating it if missing.
pub fn cache_dir() -> Result<PathBuf> {
    let dir = app_dir()?.join("cache");
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

pub fn load() -> Result<Config> {
    let path = config_path()?;
    match load_from_path(&path) {
        Ok(cfg) => Ok(cfg),
        Err(primary_err) => {
            let backup = backup_path(&path);
            if backup.exists() {
                match load_from_path(&backup) {
                    Ok(cfg) => Ok(cfg),
                    Err(_) => Err(primary_err),
                }
            } else if !path.exists() {
                Ok(Config::default())
            } else {
                Err(primary_err)
            }
        }
    }
}

pub fn save(cfg: &Config) -> Result<()> {
    let path = config_path()?;
    save_to_path(&path, cfg)
}

/// Put new credentials in the saved config, leaving every other setting as it is on disk.
pub fn save_tokens(path: &Path, tokens: &crate::auth::AuthTokens) -> Result<()> {
    let mut cfg = if path.exists() {
        load_from_path(path)?
    } else {
        Config::default()
    };
    crate::auth::apply_tokens(&mut cfg, tokens);
    save_to_path(path, &cfg)
}

fn load_from_path(path: &Path) -> Result<Config> {
    if !path.exists() {
        return Err(anyhow::anyhow!("missing {}", path.display()));
    }
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    match toml::from_str::<Config>(&text) {
        Ok(cfg) => Ok(cfg),
        Err(primary_err) => {
            let backup = backup_path(path);
            if !backup.exists() {
                return Err(primary_err).with_context(|| format!("parsing {}", path.display()));
            }
            let backup_text = fs::read_to_string(&backup)
                .with_context(|| format!("reading {}", backup.display()))?;
            let backup_cfg: Config = toml::from_str(&backup_text)
                .with_context(|| format!("parsing {}", backup.display()))?;
            Ok(backup_cfg)
        }
    }
}

fn save_to_path(path: &Path, cfg: &Config) -> Result<()> {
    let text = toml::to_string_pretty(cfg).context("serialising config")?;
    save_text_atomically(path, &text)
}

pub(crate) fn save_text_atomically(path: &Path, text: &str) -> Result<()> {
    let temp = temp_path(path);
    let backup = backup_path(path);
    let _ = fs::remove_file(&temp);
    let _ = fs::remove_file(&backup);

    fs::write(&temp, text).with_context(|| format!("writing {}", temp.display()))?;
    if path.exists() {
        fs::rename(path, &backup)
            .with_context(|| format!("backing up {} -> {}", path.display(), backup.display()))?;
    }

    match fs::rename(&temp, path) {
        Ok(()) => Ok(()),
        Err(err) => {
            if backup.exists() {
                let _ = fs::rename(&backup, path);
            }
            let _ = fs::remove_file(&temp);
            Err(err).with_context(|| format!("replacing {}", path.display()))
        }
    }
}

fn backup_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".bak");
    PathBuf::from(s)
}

fn temp_path(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".tmp");
    PathBuf::from(s)
}
