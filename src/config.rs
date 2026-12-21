//! Saves accounts, their settings and their Steam login tokens to config.json in the app's data
//! folder. Steam passwords are never written to disk.

use rand::Rng;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    /// How often card-farm games are closed and reopened.
    pub refresh_minutes: u32,
    /// How often the badge page is checked again for remaining drops.
    pub check_minutes: u32,
    /// Which games to farm first when more than the limit have drops: most, fewest, playtime.
    pub sort_order: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { refresh_minutes: 5, check_minutes: 10, sort_order: "most".into() }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct AccountRecord {
    pub id: String,
    pub account_name: String,
    pub steam_id: String,
    pub refresh_token: String,
    #[serde(rename = "logonID")]
    pub logon_id: u32,
    pub mode: String,
    pub idle_apps: Vec<u32>,
    pub persona: u8,
    pub settings: Settings,
}

impl Default for AccountRecord {
    fn default() -> Self {
        let mut rng = rand::rng();
        AccountRecord {
            id: format!("{:08x}", rng.random::<u32>()),
            account_name: String::new(),
            steam_id: String::new(),
            refresh_token: String::new(),
            logon_id: rng.random_range(1..0x7fff_ffff),
            mode: "farm".into(),
            idle_apps: Vec::new(),
            persona: 1, // Online
            settings: Settings::default(),
        }
    }
}

impl AccountRecord {
    /// Fix up values from an older or hand-edited file.
    pub fn normalize(&mut self) {
        if self.id.is_empty() {
            self.id = AccountRecord::default().id;
        }
        if self.logon_id == 0 {
            self.logon_id = AccountRecord::default().logon_id;
        }
        if self.mode != "farm" && self.mode != "idle" {
            self.mode = "farm".into();
        }
        if self.persona > 7 {
            self.persona = 1;
        }
        let mut seen = Vec::new();
        self.idle_apps.retain(|id| *id > 0 && !seen.contains(id) && {
            seen.push(*id);
            true
        });
        self.idle_apps.truncate(crate::hub::MAX_APPS);
        let s = &mut self.settings;
        s.refresh_minutes = s.refresh_minutes.clamp(1, 1440);
        s.check_minutes = s.check_minutes.clamp(2, 1440);
        if !["most", "fewest", "playtime"].contains(&s.sort_order.as_str()) {
            s.sort_order = "most".into();
        }
    }
}

#[derive(Serialize, Deserialize, Default)]
pub struct Config {
    #[serde(default)]
    pub accounts: Vec<AccountRecord>,
}

/// Where everything is stored. IDLER_DATA_DIR overrides it (used for tests).
/// Where the program, its saved accounts and its browser cache all live.
pub const HOME: &str = r"C:\SteamIdler";

/// Saved accounts and settings: C:\SteamIdler\data (IDLER_DATA_DIR overrides it for tests).
pub fn data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("IDLER_DATA_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    Path::new(HOME).join("data")
}

/// The window's browser cache (WebView2), kept beside the data instead of in AppData.
pub fn webview_dir() -> PathBuf {
    if std::env::var("IDLER_DATA_DIR").is_ok_and(|d| !d.is_empty()) {
        return data_dir().join("webview");
    }
    Path::new(HOME).join("webview")
}

/// Earlier 2.0 builds kept accounts in %APPDATA%\Steam Idler and the window cache in
/// %LOCALAPPDATA%\app.steamidler.desktop. Move the accounts over once and tidy both up.
fn migrate_from_appdata() {
    if std::env::var("IDLER_DATA_DIR").is_ok() {
        return;
    }
    let Some(base) = directories::BaseDirs::new() else { return };
    let old = base.data_dir().join("Steam Idler");
    if !old.join("config.json").exists() {
        return;
    }
    let new = data_dir();
    if fs::create_dir_all(&new).is_err() {
        return;
    }
    for name in ["config.json", "guard.json"] {
        let (from, to) = (old.join(name), new.join(name));
        if from.exists() && !to.exists() && fs::copy(&from, &to).is_err() {
            return; // leave the old copy alone if anything failed
        }
    }
    let _ = fs::remove_dir_all(&old);
    let _ = fs::remove_dir_all(base.data_local_dir().join("app.steamidler.desktop"));
}

fn config_file() -> PathBuf {
    data_dir().join("config.json")
}

fn read_config(path: &Path) -> Option<Config> {
    let raw = fs::read_to_string(path).ok()?;
    let mut cfg: Config = serde_json::from_str(&raw).ok()?;
    for a in &mut cfg.accounts {
        a.normalize();
    }
    Some(cfg)
}

/// Loads the saved accounts. On the very first run, accounts from the older browser-based
/// Steam Idler (data/config.json next to the program) are copied over. Returns a note to
/// show when that happened.
pub fn load() -> (Config, Option<String>) {
    let file = config_file();
    if !file.exists() {
        migrate_from_appdata();
    }
    if file.exists() {
        return (read_config(&file).unwrap_or_default(), None);
    }
    for candidate in legacy_candidates() {
        if let Some(cfg) = read_config(&candidate) {
            if cfg.accounts.is_empty() {
                continue;
            }
            save(&cfg);
            let n = cfg.accounts.len();
            let note = format!(
                "Imported {n} account{} from the browser version of Steam Idler.",
                if n == 1 { "" } else { "s" }
            );
            return (cfg, Some(note));
        }
    }
    (Config::default(), None)
}

fn legacy_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(p) = std::env::var("IDLER_IMPORT") {
        out.push(PathBuf::from(p));
        return out;
    }
    if std::env::var("IDLER_DATA_DIR").is_ok() {
        return out; // test runs never import
    }
    let mut roots = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        roots.extend(exe.ancestors().skip(1).take(6).map(Path::to_path_buf));
    }
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd);
    }
    for r in roots {
        let p = r.join("data").join("config.json");
        if p != config_file() && !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// Writes the file atomically (write a temp file, then rename it over the old one).
pub fn save(cfg: &Config) {
    let dir = data_dir();
    if let Err(e) = fs::create_dir_all(&dir) {
        eprintln!("Couldn't create {}: {e}", dir.display());
        return;
    }
    let file = config_file();
    let tmp = file.with_extension("json.tmp");
    match serde_json::to_string_pretty(cfg) {
        Ok(json) => {
            if fs::write(&tmp, json).and_then(|_| fs::rename(&tmp, &file)).is_err() {
                eprintln!("Couldn't save {}", file.display());
            }
        }
        Err(e) => eprintln!("Couldn't encode settings: {e}"),
    }
}

// --------------------------------------------------------------- Steam Guard data
// After an email code is accepted, Steam hands out "guard data" so the same PC isn't asked
// for a code again on the next password sign-in.

fn guard_file() -> PathBuf {
    data_dir().join("guard.json")
}

pub fn load_guard(account: &str) -> Option<String> {
    let raw = fs::read_to_string(guard_file()).ok()?;
    let map: HashMap<String, String> = serde_json::from_str(&raw).ok()?;
    map.get(&account.to_lowercase()).cloned()
}

pub fn store_guard(account: &str, data: &str) {
    let mut map: HashMap<String, String> = fs::read_to_string(guard_file())
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    map.insert(account.to_lowercase(), data.to_string());
    let _ = fs::create_dir_all(data_dir());
    if let Ok(json) = serde_json::to_string(&map) {
        let _ = fs::write(guard_file(), json);
    }
}
