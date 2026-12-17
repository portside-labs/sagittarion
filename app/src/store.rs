//! What the app keeps between launches: settings, saved connections and SSH profiles (JSON files in the
//! config folder), their secrets (in the OS keychain, never on disk), and the open tabs.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use sag_core::{ConnectionConfig, Secrets, SshProfile};
use serde::{Deserialize, Serialize};

use crate::theme::{Appearance, CodeFont, SyntaxId, ThemeId};

/// Interface preferences.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Light, dark, or as the system is. Settings saved before there was a choice were dark, and stay so.
    #[serde(default = "dark")]
    pub appearance: Appearance,
    /// The theme used when dark.
    pub theme: ThemeId,
    /// The theme used when light.
    pub light_theme: ThemeId,
    /// Code colours chosen over the theme's.
    pub syntax: Option<SyntaxId>,
    pub accent: String,
    pub code_font: CodeFont,
    pub ui_size: f32,
    pub code_size: f32,
    /// Open connections down the left instead of across the top.
    pub tabs_vertical: bool,
    pub autocomplete: bool,
    /// How SQL keywords are written as they are typed.
    pub keyword_case: sag_core::dialect::KeywordCase,
    /// Rows a query keeps per result; 0 for no limit.
    pub default_limit: u64,
    /// Rows per page in a table tab.
    pub page_size: u64,
    /// Results to the right of the editor instead of below it.
    pub results_right: bool,
    pub restore_workspace: bool,
    pub sidebar_width: f32,
    /// Colour of each connection group, `#rrggbb`.
    pub group_colors: BTreeMap<String, String>,
    pub collapsed_groups: BTreeSet<String>,
    pub collapsed_tab_groups: BTreeSet<String>,
}

fn dark() -> Appearance {
    Appearance::Dark
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            appearance: Appearance::System,
            theme: ThemeId::Charcoal,
            light_theme: ThemeId::Paper,
            syntax: None,
            accent: "#ffffff".into(),
            code_font: CodeFont::JetbrainsMono,
            ui_size: 13.0,
            code_size: 12.5,
            tabs_vertical: false,
            autocomplete: true,
            keyword_case: sag_core::dialect::KeywordCase::Upper,
            default_limit: 10_000,
            page_size: 500,
            results_right: false,
            restore_workspace: true,
            sidebar_width: 260.0,
            group_colors: BTreeMap::new(),
            collapsed_groups: BTreeSet::new(),
            collapsed_tab_groups: BTreeSet::new(),
        }
    }
}

/// Row limits offered for queries (0 = no limit).
pub const LIMITS: [u64; 7] = [200, 1_000, 10_000, 100_000, 1_000_000, 10_000_000, 0];
/// Page sizes offered for table tabs.
pub const PAGE_SIZES: [u64; 8] = [100, 200, 500, 1_000, 5_000, 10_000, 50_000, 100_000];

pub fn limit_label(n: u64) -> String {
    if n == 0 { "No limit".into() } else { format!("{} rows", sag_core::format::group_digits(n)) }
}

/// The tabs that were open, to bring back on the next launch.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Workspace {
    pub connections: Vec<OpenConnection>,
    pub active: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenConnection {
    pub connection_id: String,
    pub tabs: Vec<SavedTab>,
    pub active_tab: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum SavedTab {
    Query {
        title: String,
        sql: String,
        limit: u64,
        /// The saved query the tab is linked to.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        saved: Option<String>,
        /// The object whose definition the tab holds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        definition: Option<sag_core::schema::ObjectRef>,
    },
    Table {
        schema: Option<String>,
        name: String,
    },
}

/// Which secrets are saved in the keychain (names only), so forms can say "saved" without reading them.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct SecretIndex {
    saved: BTreeSet<String>,
}

pub struct Store {
    dir: PathBuf,
    index: SecretIndex,
}

fn read_json<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> T {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            tracing::warn!("ignoring unreadable {}: {e}", path.display());
            // Keep the unreadable file for the user rather than overwriting it silently.
            let _ = std::fs::copy(path, path.with_extension("json.bad"));
            T::default()
        }),
        Err(_) => T::default(),
    }
}

/// Writes through a temporary file, so a crash never leaves a half-written file behind.
fn write_json<T: Serialize>(path: &Path, value: &T) -> anyhow::Result<()> {
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(value)?;
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

impl Store {
    pub fn open() -> Store {
        let dir = directories::ProjectDirs::from("io", "Portside Labs", "Sagittarion")
            .map(|d| d.config_dir().to_path_buf())
            .unwrap_or_else(|| std::env::temp_dir().join("sagittarion"));
        Store::at(dir)
    }

    pub fn at(dir: PathBuf) -> Store {
        let _ = std::fs::create_dir_all(&dir);
        let index = read_json(&dir.join("secrets.json"));
        Store { dir, index }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn known_hosts_path(&self) -> PathBuf {
        self.dir.join("known_hosts.json")
    }

    pub fn load_settings(&self) -> Settings {
        read_json(&self.dir.join("settings.json"))
    }

    pub fn save_settings(&self, s: &Settings) {
        if let Err(e) = write_json(&self.dir.join("settings.json"), s) {
            tracing::error!("saving settings: {e}");
        }
    }

    pub fn load_connections(&self) -> Vec<ConnectionConfig> {
        read_json(&self.dir.join("connections.json"))
    }

    pub fn save_connections(&self, list: &[ConnectionConfig]) -> anyhow::Result<()> {
        write_json(&self.dir.join("connections.json"), &list)
    }

    pub fn load_profiles(&self) -> Vec<SshProfile> {
        read_json(&self.dir.join("ssh_profiles.json"))
    }

    pub fn save_profiles(&self, list: &[SshProfile]) -> anyhow::Result<()> {
        write_json(&self.dir.join("ssh_profiles.json"), &list)
    }

    pub fn load_library(&self) -> Vec<crate::library::SavedQuery> {
        read_json(&self.dir.join("queries.json"))
    }

    pub fn save_library(&self, items: &[crate::library::SavedQuery]) -> anyhow::Result<()> {
        write_json(&self.dir.join("queries.json"), &items)
    }

    pub fn load_workspace(&self) -> Workspace {
        read_json(&self.dir.join("workspace.json"))
    }

    pub fn save_workspace(&self, w: &Workspace) {
        if let Err(e) = write_json(&self.dir.join("workspace.json"), w) {
            tracing::error!("saving workspace: {e}");
        }
    }

    // --- Secrets --------------------------------------------------------------------------------------------

    pub fn has_secret(&self, owner: &str, field: &str) -> bool {
        self.index.saved.contains(&format!("{owner}:{field}"))
    }

    fn set_saved(&mut self, key: String, saved: bool) {
        let changed = if saved { self.index.saved.insert(key) } else { self.index.saved.remove(&key) };
        if changed {
            let _ = write_json(&self.dir.join("secrets.json"), &self.index);
        }
    }

    /// Saves (or, for `None`/empty, removes) one secret.
    pub fn put_secret(&mut self, owner: &str, field: &str, value: Option<&str>) -> anyhow::Result<()> {
        let key = format!("{owner}:{field}");
        let value = value.filter(|v| !v.is_empty());
        crate::keychain::set(&key, value)?;
        self.set_saved(key, value.is_some());
        Ok(())
    }

    /// Reads a secret of a connection (or SSH profile). Blocking: call off the UI thread.
    pub fn read_secret(owner: &str, field: &str) -> Option<String> {
        crate::keychain::get(&format!("{owner}:{field}"))
    }

    pub fn remove_secrets(&mut self, owner: &str) {
        for f in SECRET_FIELDS {
            if self.has_secret(owner, f) {
                let _ = self.put_secret(owner, f, None);
            }
        }
    }
}

pub const SECRET_FIELDS: [&str; 5] = ["password", "token", "key_passphrase", "ssh_password", "ssh_passphrase"];

/// Fills the secrets the user did not type this time from the keychain. Blocking.
pub fn fill_secrets(owner: &str, s: &mut Secrets, saved: &[&str]) {
    let get = |field: &str, slot: &mut Option<String>| {
        if slot.as_deref().is_none_or(str::is_empty) && saved.contains(&field) {
            *slot = Store::read_secret(owner, field);
        }
    };
    get("password", &mut s.password);
    get("token", &mut s.token);
    get("key_passphrase", &mut s.key_passphrase);
    get("ssh_password", &mut s.ssh_password);
    get("ssh_passphrase", &mut s.ssh_passphrase);
}

pub fn secret_value<'a>(s: &'a Secrets, field: &str) -> Option<&'a str> {
    match field {
        "password" => s.password.as_deref(),
        "token" => s.token.as_deref(),
        "key_passphrase" => s.key_passphrase.as_deref(),
        "ssh_password" => s.ssh_password.as_deref(),
        "ssh_passphrase" => s.ssh_passphrase.as_deref(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_and_defaults() {
        let dir = std::env::temp_dir().join(format!("sag-store-test-{}", std::process::id()));
        let store = Store::at(dir.clone());
        let mut s = store.load_settings();
        assert_eq!(s, Settings::default());
        assert_eq!(s.appearance, Appearance::System);
        s.theme = ThemeId::Moss;
        s.light_theme = ThemeId::Sand;
        s.appearance = Appearance::Light;
        s.default_limit = 0;
        store.save_settings(&s);
        assert_eq!(store.load_settings(), s);
        // Unknown fields and missing fields are fine.
        std::fs::write(dir.join("settings.json"), r#"{"theme":"plum","future":1}"#).unwrap();
        let s2 = store.load_settings();
        assert_eq!(s2.theme, ThemeId::Plum);
        assert_eq!(s2.page_size, 500);
        // Settings from before there was a light mode stay dark.
        assert_eq!(s2.appearance, Appearance::Dark);
        assert_eq!(s2.light_theme, ThemeId::Paper);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn connections_never_store_secrets() {
        let dir = std::env::temp_dir().join(format!("sag-store-test2-{}", std::process::id()));
        let store = Store::at(dir.clone());
        let mut c = ConnectionConfig::new(sag_core::DbKind::Postgres);
        c.secrets.password = Some("hunter2".into());
        store.save_connections(&[c]).unwrap();
        let text = std::fs::read_to_string(dir.join("connections.json")).unwrap();
        assert!(!text.contains("hunter2"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
