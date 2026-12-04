use std::{
    collections::{BTreeMap, HashSet},
    convert::TryInto,
    env,
    fs::{self, OpenOptions},
    io::{self, Cursor, Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    sync::{mpsc, Arc, LazyLock, Mutex, MutexGuard},
    thread,
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;
use uuid::Uuid;
use zip::ZipArchive;

use crate::{atomic_file, discord_auth, download};

pub mod extras;
mod versions;

const APP_ID: &str = "dev.isogi.brick";
const FEED_OWNER: &str = "IsogiE";
const FEED_REPO: &str = "Brick-Releases";
const FEED_TAG: &str = "addon-feed-v3";
const PACKAGE_ID: &str = "AdvanceRaidTools";
const FEED_URL: &str =
    "https://github.com/IsogiE/Brick-Releases/releases/download/addon-feed-v3/addon-manifest.json";
const FEED_SIG_URL: &str =
    "https://github.com/IsogiE/Brick-Releases/releases/download/addon-feed-v3/addon-manifest.json.sig";
const APP_USER_AGENT: &str = "Brick/0.1 (+https://github.com/IsogiE/Brick-Releases)";
const FEED_UNAVAILABLE_MESSAGE: &str =
    "No signed addon feed is available yet. Brick will check again automatically.";
const SETTINGS_FILE: &str = "settings.json";
const LOG_FILE: &str = "logs.jsonl";
const MAX_LOG_ENTRIES: usize = 80;
const MAX_LOG_BYTES: u64 = 1024 * 1024;
const MAX_LOG_MESSAGE_BYTES: usize = 4096;
const SYNC_INTERVAL_SECS: u64 = 60;
const CLIENT_METADATA_REFRESH_INTERVAL_SECS: i64 = 300;
const PACKAGE_MAX_BYTES: u64 = 64 * 1024 * 1024;
const ZIP_MAX_EXPANDED_BYTES: u64 = 256 * 1024 * 1024;
const ZIP_MAX_ENTRIES: usize = 20_000;
const ALLOWED_FOLDERS: &[&str] = &[
    "AdvanceRaidTools",
    "AdvanceRaidTools_Libraries",
    "AdvanceRaidTools_Options",
];

// Serialize settings read/modify/write transactions, including recovery. Never
// hold this across downloads or addon installation: those merge their results
// into the latest settings after the slow work finishes.
static SETTINGS_LOCK: Mutex<()> = Mutex::new(());
static LOG_LOCK: Mutex<()> = Mutex::new(());
// Account erasure drains admitted sync work before touching local state. Keep
// this separate from SETTINGS_LOCK: downloads must not block ordinary settings.
static SYNC_WORK: Mutex<()> = Mutex::new(());

fn sync_admission<'a>(
    gate: &'a Mutex<()>,
    blocked: impl FnOnce() -> bool,
) -> Result<MutexGuard<'a, ()>, String> {
    let guard = gate
        .lock()
        .map_err(|_| "Brick sync lock was poisoned.".to_string())?;
    if blocked() {
        return Err("Account deletion is pending.".into());
    }
    Ok(guard)
}

fn ensure_sync_allowed() -> Result<(), String> {
    if crate::account_erasure::requests_blocked() {
        Err("Account deletion is pending.".into())
    } else {
        Ok(())
    }
}

/// Called on the erasure worker after confirmation has stopped new work.
/// An admitted installation finishes its current folder replacement; interrupting
/// it between removal and rename could damage the installed addon.
pub(crate) fn quiesce_for_erasure() -> Result<(), String> {
    if !crate::account_erasure::requests_blocked() {
        return Err("Confirm account deletion before stopping addon updates.".into());
    }
    let _guard = SYNC_WORK
        .lock()
        .map_err(|_| "Brick sync lock was poisoned.".to_string())?;
    Ok(())
}

fn settings_lock() -> Result<MutexGuard<'static, ()>, String> {
    SETTINGS_LOCK
        .lock()
        .map_err(|_| "Failed to access Brick settings: lock was poisoned.".to_string())
}

static HTTP_CLIENT: LazyLock<Result<reqwest::blocking::Client, String>> = LazyLock::new(|| {
    reqwest::blocking::Client::builder()
        .user_agent(APP_USER_AGENT)
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(180))
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        .map_err(|error| format!("Failed to create HTTP client: {error}"))
});

const ADDON_PUBLIC_KEY_B64: &str = include_str!("../security/addon-public-key.b64");

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppView {
    pub settings: Settings,
    pub setup_required: bool,
    pub logs: Vec<LogEntry>,
    /// Installed TOC version of each extra addon found on a configured client.
    #[serde(default)]
    pub extra_addon_versions: std::collections::HashMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    pub schema: u32,
    // Keep writing this legacy field for older Brick versions, but never allow
    // saved settings to turn off automatic addon updates.
    #[serde(default = "default_true", skip_deserializing)]
    watcher_enabled: bool,
    pub startup_enabled: bool,
    #[serde(default = "default_true")]
    pub startup_minimized: bool,
    #[serde(default)]
    pub client_metadata_refreshed_at: Option<i64>,
    pub clients: Vec<WowClient>,
    /// The user's choices for `extras::CATALOG` ids. Addons without a choice
    /// follow their catalog default.
    #[serde(default)]
    pub extra_addons: std::collections::BTreeMap<String, bool>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            schema: 1,
            watcher_enabled: true,
            startup_enabled: true,
            startup_minimized: true,
            client_metadata_refreshed_at: None,
            clients: Vec::new(),
            extra_addons: Default::default(),
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WowClient {
    pub id: String,
    pub flavor: Flavor,
    pub path: String,
    #[serde(default)]
    pub game_version: Option<String>,
    pub last_installed_version: Option<String>,
    pub last_installed_sha256: Option<String>,
    pub last_sync_at: Option<String>,
}

impl WowClient {
    pub fn display_label(&self) -> String {
        let Some(version) = self.game_version.as_deref().and_then(short_game_version) else {
            return self.flavor.label().to_string();
        };

        format!("{} {version}", self.flavor.label())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Flavor {
    Retail,
    Ptr,
    Xptr,
    Beta,
    Classic,
    ClassicEra,
    ClassicPtr,
    ClassicBeta,
    Forever,
}

impl Flavor {
    pub fn label(self) -> &'static str {
        match self {
            Self::Retail => "Retail",
            Self::Ptr => "PTR",
            Self::Xptr => "PTR",
            Self::Beta => "Beta",
            Self::Classic => "Classic",
            Self::ClassicEra => "Classic Era",
            Self::ClassicPtr => "Classic PTR",
            Self::ClassicBeta => "Classic Beta",
            Self::Forever => "Forever",
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Retail => "retail",
            Self::Ptr => "ptr",
            Self::Xptr => "xptr",
            Self::Beta => "beta",
            Self::Classic => "classic",
            Self::ClassicEra => "classic-era",
            Self::ClassicPtr => "classic-ptr",
            Self::ClassicBeta => "classic-beta",
            Self::Forever => "forever",
        }
    }

    fn rank(self) -> usize {
        FLAVOR_INFOS
            .iter()
            .position(|info| info.flavor == self)
            .unwrap_or(usize::MAX)
    }
}

struct FlavorInfo {
    flavor: Flavor,
    directory: &'static str,
}

const FLAVOR_INFOS: &[FlavorInfo] = &[
    FlavorInfo {
        flavor: Flavor::Retail,
        directory: "_retail_",
    },
    FlavorInfo {
        flavor: Flavor::Ptr,
        directory: "_ptr_",
    },
    FlavorInfo {
        flavor: Flavor::Xptr,
        directory: "_xptr_",
    },
    FlavorInfo {
        flavor: Flavor::Beta,
        directory: "_beta_",
    },
    FlavorInfo {
        flavor: Flavor::Classic,
        directory: "_classic_",
    },
    FlavorInfo {
        flavor: Flavor::ClassicEra,
        directory: "_classic_era_",
    },
    FlavorInfo {
        flavor: Flavor::ClassicPtr,
        directory: "_classic_ptr_",
    },
    FlavorInfo {
        flavor: Flavor::ClassicBeta,
        directory: "_classic_beta_",
    },
    FlavorInfo {
        flavor: Flavor::Forever,
        directory: "_forever_",
    },
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    pub at: String,
    pub level: LogLevel,
    pub message: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncSummary {
    pub version: Option<String>,
    pub checked_at: String,
    pub installed: usize,
    pub skipped: usize,
    pub message: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AddonManifest {
    schema: u32,
    package_id: String,
    version: String,
    commit: String,
    built_at: String,
    artifact: ManifestArtifact,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ManifestArtifact {
    url: String,
    sha256: String,
    size: u64,
    folders: Vec<String>,
    #[serde(default)]
    flavors: Vec<Flavor>,
    /// Flavors added after `flavors` was frozen, as plain names. Releases up
    /// to 0.8.15 reject an unknown name in `flavors`, so a newer flavor such
    /// as `forever` is published here, where they ignore it.
    #[serde(default)]
    additional_flavors: Vec<String>,
}

pub fn load_view() -> Result<AppView, String> {
    let _guard = settings_lock()?;
    let mut settings = load_settings()?;
    maybe_auto_detect_clients(&mut settings)?;
    if refresh_client_metadata_if_due(&mut settings) {
        save_settings(&settings)?;
    }
    view_from_settings(settings)
}

pub fn startup_minimized_enabled() -> bool {
    let Ok(_guard) = settings_lock() else {
        return true;
    };
    load_settings()
        .map(|settings| settings.startup_minimized)
        .unwrap_or(true)
}

pub fn add_wow_paths(paths: &[PathBuf]) -> Result<AppView, String> {
    let mut new_clients = Vec::new();
    let mut seen = HashSet::new();
    let mut errors = Vec::new();

    for path in paths {
        match resolve_wow_clients(path) {
            Ok(clients) => {
                for client in clients {
                    if seen.insert(client.path.clone()) {
                        new_clients.push(client);
                    }
                }
            }
            Err(error) => errors.push(format!("{}: {error}", path.display())),
        }
    }

    if new_clients.is_empty() && !errors.is_empty() {
        return Err(errors.join("; "));
    }

    let _guard = settings_lock()?;
    let mut settings = load_settings()?;
    let mut added = 0;

    for client in new_clients {
        if settings
            .clients
            .iter()
            .any(|existing| same_path(&existing.path, &client.path))
        {
            continue;
        }

        settings.clients.push(client);
        added += 1;
    }

    refresh_client_metadata_now(&mut settings);
    sort_clients(&mut settings.clients);
    save_settings(&settings)?;

    if added > 0 {
        let _ = record_log(
            LogLevel::Info,
            format!("Added {added} World of Warcraft client path(s)."),
        );
    } else {
        let _ = record_log(
            LogLevel::Warn,
            "Selected WoW path(s) were already configured.".to_string(),
        );
    }

    if !errors.is_empty() {
        let _ = record_log(
            LogLevel::Warn,
            format!(
                "Some selected WoW path(s) were ignored: {}",
                errors.join("; ")
            ),
        );
    }

    view_from_settings(settings)
}

pub fn remove_client(id: &str) -> Result<AppView, String> {
    let _guard = settings_lock()?;
    let mut settings = load_settings()?;
    let before = settings.clients.len();
    settings.clients.retain(|client| client.id != id);
    save_settings(&settings)?;

    if settings.clients.len() != before {
        let _ = record_log(LogLevel::Info, "Removed WoW client path.".to_string());
    }

    view_from_settings(settings)
}

pub fn set_startup_enabled(enabled: bool) -> Result<AppView, String> {
    let _guard = settings_lock()?;
    let mut settings = load_settings()?;
    settings.startup_enabled = enabled;
    save_settings(&settings)?;
    let _ = record_log(
        LogLevel::Info,
        format!(
            "Brick open at login {}.",
            if enabled { "enabled" } else { "disabled" }
        ),
    );
    view_from_settings(settings)
}

pub fn set_startup_minimized(enabled: bool) -> Result<AppView, String> {
    let _guard = settings_lock()?;
    let mut settings = load_settings()?;
    settings.startup_minimized = enabled;
    save_settings(&settings)?;
    let _ = record_log(
        LogLevel::Info,
        format!(
            "Brick startup minimized {}.",
            if enabled { "enabled" } else { "disabled" }
        ),
    );
    view_from_settings(settings)
}

pub fn set_extra_addon_enabled(id: &str, enabled: bool) -> Result<AppView, String> {
    let addon = extras::find(id).ok_or_else(|| format!("Unknown extra addon {id}."))?;
    let _guard = settings_lock()?;
    let mut settings = load_settings()?;
    extras::set_enabled(&mut settings.extra_addons, addon, enabled);
    save_settings(&settings)?;
    let _ = record_log(
        LogLevel::Info,
        format!(
            "{} updates {}.",
            addon.name,
            if enabled { "enabled" } else { "disabled" }
        ),
    );
    view_from_settings(settings)
}

pub fn record_log(level: LogLevel, message: String) -> Result<(), String> {
    let _guard = LOG_LOCK
        .lock()
        .map_err(|_| "Failed to access Brick logs: lock was poisoned.".to_string())?;
    record_log_to(&logs_path()?, level, message)
}

fn record_log_to(path: &Path, level: LogLevel, mut message: String) -> Result<(), String> {
    let permit = crate::local_erasure::write_permit().map_err(|error| error.to_string())?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("Failed to create {}: {error}", parent.display()))?;
    }

    if message.len() > MAX_LOG_MESSAGE_BYTES {
        let mut end = MAX_LOG_MESSAGE_BYTES - '…'.len_utf8();
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        message.truncate(end);
        message.push('…');
    }
    let entry = LogEntry {
        at: now_stamp(),
        level,
        message,
    };
    let line = serde_json::to_string(&entry)
        .map_err(|error| format!("Failed to serialize log entry: {error}"))?;

    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)
        .map_err(|error| format!("Failed to open {}: {error}", path.display()))?;
    let length = file.metadata().map_err(|error| error.to_string())?.len();
    if length.saturating_add(line.len() as u64 + 2) > MAX_LOG_BYTES {
        // Close before atomic replacement so compaction also works on Windows.
        drop(file);
        drop(permit);
        let mut logs = read_logs_from(path)?;
        logs.push(entry);
        return rewrite_logs(path, &logs);
    }
    let mut write = || -> io::Result<()> {
        // A crash may have left the previous JSON record unfinished.
        if length > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut last = [0];
            file.read_exact(&mut last)?;
            if last[0] != b'\n' {
                file.write_all(b"\n")?;
            }
        }
        writeln!(file, "{line}")
    };
    write().map_err(|error| format!("Failed to write {}: {error}", path.display()))
}

pub fn run_sync_with_lock(sync_lock: &Arc<Mutex<()>>) -> Result<SyncSummary, String> {
    let _guard = sync_lock
        .lock()
        .map_err(|_| "Brick sync lock was poisoned.".to_string())?;
    let _admission = sync_admission(&SYNC_WORK, crate::account_erasure::requests_blocked)?;
    run_sync()
}

pub fn spawn_watcher(sync_lock: Arc<Mutex<()>>) {
    // A one-slot channel: wakes that arrive during a sync collapse into one
    // follow-up sync instead of queueing.
    let (wake, woken) = mpsc::sync_channel::<()>(1);
    versions::spawn(move || {
        let _ = wake.try_send(());
    });
    thread::spawn(move || loop {
        // The minute check stays as the fallback when the quick version check
        // is unavailable.
        let interval = Duration::from_secs(SYNC_INTERVAL_SECS);
        if let Err(mpsc::RecvTimeoutError::Disconnected) = woken.recv_timeout(interval) {
            // No quick checker runs (for example without a Brick API).
            thread::sleep(interval);
        }

        if crate::account_erasure::requests_blocked() {
            return;
        }

        if let Err(error) = run_sync_if_configured(&sync_lock) {
            if crate::account_erasure::requests_blocked() {
                return;
            }
            let _ = record_log(LogLevel::Error, error);
        }
    });
}

fn run_sync_if_configured(sync_lock: &Arc<Mutex<()>>) -> Result<(), String> {
    let _guard = sync_lock
        .lock()
        .map_err(|_| "Brick sync lock was poisoned.".to_string())?;
    let _admission = sync_admission(&SYNC_WORK, crate::account_erasure::requests_blocked)?;
    // Recovery and detection must also run while the window is hidden.
    let settings = load_view()?.settings;
    if settings.clients.is_empty() {
        return Ok(());
    }

    match discord_auth::current_or_refreshed_access_token() {
        Ok(Some(_)) => {}
        Ok(None) | Err(_) => return Ok(()),
    }

    run_sync().map(|_| ())
}

fn run_sync() -> Result<SyncSummary, String> {
    ensure_sync_allowed()?;
    let mut settings = load_view()?.settings;
    let checked_at = now_stamp();
    if settings.clients.is_empty() {
        let summary = SyncSummary {
            version: None,
            checked_at,
            installed: 0,
            skipped: 0,
            message: "No WoW install configured yet.".to_string(),
        };
        return Ok(summary);
    }

    // Extra addons come from a separate feed. Their failures are logged and
    // never block ART updates.
    extras::sync(&settings)?;

    ensure_sync_allowed()?;
    let manifest = match fetch_verified_manifest() {
        Ok(manifest) => manifest,
        Err(error) if error == FEED_UNAVAILABLE_MESSAGE => {
            let summary = SyncSummary {
                version: None,
                checked_at,
                installed: 0,
                skipped: settings.clients.len(),
                message: error,
            };
            return Ok(summary);
        }
        Err(error) => return Err(error),
    };
    validate_manifest(&manifest)?;
    ensure_sync_allowed()?;
    let package = if settings
        .clients
        .iter()
        .any(|client| client_needs_install(client, &manifest))
    {
        Some(fetch_verified_package(&manifest)?)
    } else {
        None
    };

    let mut installed = 0;
    let mut installed_clients = Vec::new();
    let mut skipped = 0;
    let mut errors = Vec::new();

    for client in &mut settings.clients {
        ensure_sync_allowed()?;
        if !client_supported_by_manifest(client, &manifest) {
            skipped += 1;
            continue;
        }

        if !client_needs_install(client, &manifest) {
            skipped += 1;
            continue;
        }

        let Some(package) = package.as_deref() else {
            errors.push(format!(
                "{}: package download was skipped unexpectedly",
                client.path
            ));
            continue;
        };

        match install_package_for_client(client, &manifest, package) {
            Ok(()) => {
                installed += 1;
                client.last_installed_version = Some(manifest.version.clone());
                client.last_installed_sha256 = Some(manifest.artifact.sha256.clone());
                client.last_sync_at = Some(checked_at.clone());
                installed_clients.push(client.clone());
            }
            Err(error) => {
                errors.push(format!("{}: {error}", client.path));
            }
        }
    }

    if !installed_clients.is_empty() {
        let _guard = settings_lock()?;
        ensure_sync_allowed()?;
        let mut latest = load_settings()?;
        if merge_installed_clients(&mut latest, &installed_clients) {
            save_settings(&latest)?;
        }
    }

    let mut message = if installed > 0 {
        format!(
            "Installed {} on {installed} client(s).",
            manifest.version.trim()
        )
    } else {
        format!("{} is already installed.", manifest.version.trim())
    };

    if !errors.is_empty() {
        let joined = errors.join("; ");
        message = format!("{message} {joined}");
        if ensure_sync_allowed().is_ok() {
            let _ = record_log(LogLevel::Error, message.clone());
        }
    } else if installed > 0 {
        if ensure_sync_allowed().is_ok() {
            let _ = record_log(LogLevel::Info, message.clone());
        }
    }

    Ok(SyncSummary {
        version: Some(manifest.version),
        checked_at,
        installed,
        skipped,
        message,
    })
}

fn merge_installed_clients(settings: &mut Settings, installed: &[WowClient]) -> bool {
    let mut changed = false;
    for result in installed {
        if let Some(client) = settings
            .clients
            .iter_mut()
            .find(|client| client.id == result.id && same_path(&client.path, &result.path))
        {
            client
                .last_installed_version
                .clone_from(&result.last_installed_version);
            client
                .last_installed_sha256
                .clone_from(&result.last_installed_sha256);
            client.last_sync_at.clone_from(&result.last_sync_at);
            changed = true;
        }
    }
    changed
}

fn view_from_settings(settings: Settings) -> Result<AppView, String> {
    Ok(AppView {
        setup_required: settings.clients.is_empty(),
        extra_addon_versions: extras::installed_versions(&settings.clients),
        settings,
        logs: read_logs().unwrap_or_default(),
    })
}

// Callers hold SETTINGS_LOCK for the entire read/modify/write transaction.
fn load_settings() -> Result<Settings, String> {
    let (settings, warning) = load_settings_from(&settings_path()?)?;
    if let Some(warning) = warning {
        let _ = record_log(LogLevel::Warn, warning);
    }
    Ok(settings)
}

fn load_settings_from(path: &Path) -> Result<(Settings, Option<String>), String> {
    let contents = match fs::read(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok((Settings::default(), None))
        }
        Err(error) => {
            return Err(format!(
                "Failed to read Brick settings at {}: {error}",
                path.display()
            ))
        }
    };
    if contents.iter().all(u8::is_ascii_whitespace) {
        return Ok((Settings::default(), None));
    }
    let mut settings: Settings = match serde_json::from_slice(&contents) {
        Ok(settings) => settings,
        Err(error) => {
            // Retain damaged nonempty files for manual recovery, including
            // truncated JSON and invalid UTF-8 from an interrupted legacy save.
            let mut name = path.as_os_str().to_os_string();
            name.push(format!(".corrupt-{}", Uuid::new_v4()));
            let preserved = PathBuf::from(name);
            fs::rename(path, &preserved).map_err(|rename_error| format!(
                "Failed to recover Brick settings at {}: {error}; could not preserve the damaged file: {rename_error}", path.display()))?;
            return Ok((Settings::default(), Some(format!(
                "Recovered damaged Brick settings using defaults. Previous contents kept at {}: {error}", preserved.display()))));
        }
    };
    if settings.schema == 0 {
        settings.schema = 1;
    }
    repair_client_paths(&mut settings);
    Ok((settings, None))
}

fn save_settings(settings: &Settings) -> Result<(), String> {
    save_settings_to(&settings_path()?, settings)
}

fn save_settings_to(path: &Path, settings: &Settings) -> Result<(), String> {
    let json = serde_json::to_vec_pretty(settings)
        .map_err(|error| format!("Failed to serialize Brick settings: {error}"))?;
    atomic_file::write(path, &json).map_err(|error| {
        format!(
            "Failed to save Brick settings at {}: {error}",
            path.display()
        )
    })
}

fn read_logs() -> Result<Vec<LogEntry>, String> {
    let _guard = LOG_LOCK
        .lock()
        .map_err(|_| "Failed to access Brick logs: lock was poisoned.".to_string())?;
    read_logs_from(&logs_path()?)
}

fn read_logs_from(path: &Path) -> Result<Vec<LogEntry>, String> {
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("Failed to read {}: {error}", path.display())),
    };
    let (bytes, truncated) = read_log_tail(&mut file)
        .map_err(|error| format!("Failed to read {}: {error}", path.display()))?;
    drop(file);
    let contents = String::from_utf8_lossy(&bytes);
    let mut logs = Vec::new();
    let mut compact = truncated;

    for line in contents
        .lines()
        .rev()
        .filter(|line| !line.trim().is_empty())
    {
        if logs.len() == MAX_LOG_ENTRIES {
            compact = true;
            break;
        }
        if let Ok(entry) = serde_json::from_str::<LogEntry>(line) {
            logs.push(entry);
        }
    }
    logs.reverse();
    if compact {
        let _ = rewrite_logs(path, &logs);
    }

    Ok(logs)
}

fn read_log_tail(file: &mut (impl Read + Seek)) -> io::Result<(Vec<u8>, bool)> {
    let length = file.seek(SeekFrom::End(0))?;
    let offset = length.saturating_sub(MAX_LOG_BYTES);
    file.seek(SeekFrom::Start(offset.saturating_sub(1)))?;
    let mut bytes = Vec::new();
    if offset > 0 {
        let mut preceding = [0];
        file.read_exact(&mut preceding)?;
        file.take(MAX_LOG_BYTES).read_to_end(&mut bytes)?;
        if preceding[0] != b'\n' {
            let start = bytes
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(bytes.len(), |index| index + 1);
            bytes.drain(..start);
        }
    } else {
        file.take(MAX_LOG_BYTES).read_to_end(&mut bytes)?;
    }
    Ok((bytes, offset > 0))
}

fn rewrite_logs(path: &Path, logs: &[LogEntry]) -> Result<(), String> {
    let mut lines = Vec::new();
    let mut length = 0;
    for entry in logs.iter().rev().take(MAX_LOG_ENTRIES) {
        let mut line = serde_json::to_vec(entry)
            .map_err(|error| format!("Failed to serialize log entry: {error}"))?;
        line.push(b'\n');
        if length + line.len() > MAX_LOG_BYTES as usize {
            break;
        }
        length += line.len();
        lines.push(line);
    }
    let mut contents = Vec::with_capacity(length);
    for line in lines.into_iter().rev() {
        contents.extend_from_slice(&line);
    }
    atomic_file::write(path, &contents)
        .map_err(|error| format!("Failed to compact {}: {error}", path.display()))
}

fn settings_path() -> Result<PathBuf, String> {
    Ok(config_dir()?.join(SETTINGS_FILE))
}

fn logs_path() -> Result<PathBuf, String> {
    Ok(config_dir()?.join(LOG_FILE))
}

pub(crate) fn config_dir() -> Result<PathBuf, String> {
    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = env::var_os("APPDATA").or_else(|| env::var_os("LOCALAPPDATA")) {
            return Ok(PathBuf::from(appdata).join(APP_ID));
        }
        return Err("APPDATA/LOCALAPPDATA is not set.".to_string());
    }

    #[cfg(not(target_os = "windows"))]
    {
        if let Some(config_home) = env::var_os("XDG_CONFIG_HOME") {
            return Ok(PathBuf::from(config_home).join(APP_ID));
        }
        if let Some(home) = env::var_os("HOME") {
            return Ok(PathBuf::from(home).join(".config").join(APP_ID));
        }
        Err("HOME/XDG_CONFIG_HOME is not set.".to_string())
    }
}

fn maybe_auto_detect_clients(settings: &mut Settings) -> Result<(), String> {
    if !settings.clients.is_empty() {
        return Ok(());
    }

    let detected = discover_default_wow_clients();
    if detected.is_empty() {
        return Ok(());
    }

    settings.clients = detected;
    sort_clients(&mut settings.clients);
    save_settings(settings)?;
    let _ = record_log(
        LogLevel::Info,
        format!(
            "Detected {} World of Warcraft client path(s).",
            settings.clients.len()
        ),
    );
    Ok(())
}

fn discover_default_wow_clients() -> Vec<WowClient> {
    let mut clients = Vec::new();
    let mut seen = HashSet::new();

    for root in candidate_wow_roots() {
        if let Ok(found) = resolve_wow_clients(&root) {
            for client in found {
                if seen.insert(client.path.clone()) {
                    clients.push(client);
                }
            }
        }
    }

    clients
}

fn candidate_wow_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();

    if let Ok(program_files_x86) = env::var("ProgramFiles(x86)") {
        roots.push(PathBuf::from(program_files_x86).join("World of Warcraft"));
    }
    if let Ok(program_files) = env::var("ProgramFiles") {
        roots.push(PathBuf::from(program_files).join("World of Warcraft"));
    }
    if let Ok(home) = env::var("HOME") {
        let home = PathBuf::from(home);
        roots.push(home.join("Games/battlenet/drive_c/Program Files (x86)/World of Warcraft"));
        roots.push(home.join(".wine/drive_c/Program Files (x86)/World of Warcraft"));
        roots.push(home.join(
            ".local/share/lutris/runners/wine/drive_c/Program Files (x86)/World of Warcraft",
        ));
    }

    roots.push(PathBuf::from(r"C:\Program Files (x86)\World of Warcraft"));
    roots.push(PathBuf::from(r"C:\Program Files\World of Warcraft"));

    roots
}

fn resolve_wow_clients(selected: &Path) -> Result<Vec<WowClient>, String> {
    let selected = normalize_path(selected);
    let mut roots = Vec::new();
    roots.push(selected.clone());

    if selected.file_name().and_then(|name| name.to_str()) == Some("AddOns") {
        if let Some(interface_dir) = selected.parent() {
            if interface_dir.file_name().and_then(|name| name.to_str()) == Some("Interface") {
                if let Some(flavor_root) = interface_dir.parent() {
                    roots.push(flavor_root.to_path_buf());
                }
            }
        }
    }

    if selected.file_name().and_then(|name| name.to_str()) == Some("Interface") {
        if let Some(flavor_root) = selected.parent() {
            roots.push(flavor_root.to_path_buf());
        }
    }

    let mut clients = Vec::new();
    let mut seen = HashSet::new();

    for root in roots {
        if let Some(info) = flavor_info_from_path(&root) {
            let client = client_from_flavor_dir(info, &root);
            if seen.insert(client.path.clone()) {
                clients.push(client);
            }
            continue;
        }

        for info in FLAVOR_INFOS {
            let flavor_root = root.join(info.directory);
            if flavor_root.is_dir() {
                let client = client_from_flavor_dir(info, &flavor_root);
                if seen.insert(client.path.clone()) {
                    clients.push(client);
                }
            }
        }
    }

    sort_clients(&mut clients);

    if clients.is_empty() {
        return Err(
            "Could not find a supported WoW client folder. Select the World of Warcraft folder or a _retail_/_ptr_ client folder."
                .to_string(),
        );
    }

    Ok(clients)
}

fn client_from_flavor_dir(info: &FlavorInfo, flavor_root: &Path) -> WowClient {
    let path = normalize_path(flavor_root);
    let game_version = detect_game_version(&path, info.flavor);
    WowClient {
        id: stable_client_id(info.flavor, &path),
        flavor: info.flavor,
        path: path.to_string_lossy().to_string(),
        game_version,
        last_installed_version: None,
        last_installed_sha256: None,
        last_sync_at: None,
    }
}

fn stable_client_id(flavor: Flavor, path: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(flavor.as_str().as_bytes());
    hasher.update([0]);
    hasher.update(path.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    format!("{}-{}", flavor.as_str(), &hex::encode(digest)[..12])
}

fn flavor_info_from_path(path: &Path) -> Option<&'static FlavorInfo> {
    let name = path.file_name()?.to_str()?;
    FLAVOR_INFOS.iter().find(|info| info.directory == name)
}

fn sort_clients(clients: &mut [WowClient]) {
    clients.sort_by_key(|client| (client.flavor.rank(), client.path.clone()));
}

fn refresh_client_metadata_if_due(settings: &mut Settings) -> bool {
    if settings.clients.is_empty() {
        return false;
    }

    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let Some(last_refresh) = settings.client_metadata_refreshed_at else {
        return refresh_client_metadata_at(settings, now);
    };

    if now.saturating_sub(last_refresh) < CLIENT_METADATA_REFRESH_INTERVAL_SECS {
        return false;
    }

    refresh_client_metadata_at(settings, now)
}

fn refresh_client_metadata_now(settings: &mut Settings) -> bool {
    refresh_client_metadata_at(settings, time::OffsetDateTime::now_utc().unix_timestamp())
}

fn refresh_client_metadata_at(settings: &mut Settings, refreshed_at: i64) -> bool {
    let metadata_changed = refresh_client_metadata(&mut settings.clients);
    let timestamp_changed = settings.client_metadata_refreshed_at != Some(refreshed_at);
    settings.client_metadata_refreshed_at = Some(refreshed_at);
    metadata_changed || timestamp_changed
}

fn refresh_client_metadata(clients: &mut [WowClient]) -> bool {
    let mut changed = false;

    for client in clients {
        let game_version = detect_game_version(Path::new(&client.path), client.flavor);
        if client.game_version != game_version {
            client.game_version = game_version;
            changed = true;
        }
    }

    changed
}

fn detect_game_version(flavor_root: &Path, flavor: Flavor) -> Option<String> {
    let wow_root = flavor_root.parent()?;
    let build_versions = read_build_versions(wow_root)?;
    let mut products = Vec::new();

    if let Some(product) = read_product_flavor(flavor_root) {
        products.push(product);
    }
    products.extend(
        product_candidates(flavor)
            .iter()
            .map(|product| product.to_string()),
    );

    for product in products {
        if let Some(version) = build_versions
            .iter()
            .find_map(|(build_product, version)| (build_product == &product).then_some(version))
        {
            return Some(version.clone());
        }
    }

    None
}

fn read_product_flavor(flavor_root: &Path) -> Option<String> {
    let contents = fs::read_to_string(flavor_root.join(".flavor.info")).ok()?;
    contents
        .lines()
        .skip(1)
        .find_map(|line| line.split('|').next())
        .map(str::trim)
        .filter(|product| !product.is_empty())
        .map(str::to_string)
}

fn read_build_versions(wow_root: &Path) -> Option<Vec<(String, String)>> {
    let contents = fs::read_to_string(wow_root.join(".build.info")).ok()?;
    let mut lines = contents.lines();
    let headers = lines.next()?.split('|').collect::<Vec<_>>();
    let product_index = headers
        .iter()
        .position(|header| header.split('!').next() == Some("Product"))?;
    let version_index = headers
        .iter()
        .position(|header| header.split('!').next() == Some("Version"))?;
    let mut versions = Vec::new();

    for line in lines {
        let columns = line.split('|').collect::<Vec<_>>();
        let Some(product) = columns.get(product_index).map(|value| value.trim()) else {
            continue;
        };
        let Some(version) = columns.get(version_index).map(|value| value.trim()) else {
            continue;
        };
        if !product.is_empty() && !version.is_empty() {
            versions.push((product.to_string(), version.to_string()));
        }
    }

    Some(versions)
}

fn product_candidates(flavor: Flavor) -> &'static [&'static str] {
    match flavor {
        Flavor::Retail => &["wow"],
        Flavor::Ptr => &["wowt", "wow_ptr", "wowptr"],
        Flavor::Xptr => &["wowxptr", "wow_xptr", "wowt", "wow_ptr", "wowptr"],
        Flavor::Beta => &["wow_beta", "wowbeta"],
        Flavor::Classic => &["wow_classic", "wow_classic_ptr"],
        Flavor::ClassicEra => &["wow_classic_era", "wow_classic_era_ptr"],
        Flavor::ClassicPtr => &["wow_classic_ptr"],
        Flavor::ClassicBeta => &["wow_classic_beta"],
        Flavor::Forever => &["wowf"],
    }
}

fn short_game_version(value: &str) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }

    let parts = value.split('.').collect::<Vec<_>>();
    if parts.len() >= 3 {
        Some(parts[..3].join("."))
    } else {
        Some(value.to_string())
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    PathBuf::from(without_verbatim_prefix(&canonical.to_string_lossy()))
}

/// Windows canonicalization returns `\\?\C:\...` paths. They work, but show
/// the prefix to users and never compare equal to the same folder saved
/// without it, so keep the ordinary form.
fn without_verbatim_prefix(path: &str) -> String {
    if let Some(share) = path.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{share}");
    }
    match path.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest.to_string(),
        _ => path.to_string(),
    }
}

/// Clients added by 0.8.16 and older may be saved with the verbatim prefix,
/// possibly next to the same folder without it.
fn repair_client_paths(settings: &mut Settings) {
    let mut kept: Vec<WowClient> = Vec::with_capacity(settings.clients.len());
    for mut client in settings.clients.drain(..) {
        client.path = without_verbatim_prefix(&client.path);
        if !kept
            .iter()
            .any(|existing| same_path(&existing.path, &client.path))
        {
            kept.push(client);
        }
    }
    settings.clients = kept;
}

fn same_path(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn fetch_verified_manifest() -> Result<AddonManifest, String> {
    let manifest_bytes = fetch_signed_manifest(FEED_URL, FEED_SIG_URL, "addon manifest")?
        .ok_or_else(|| FEED_UNAVAILABLE_MESSAGE.to_string())?;
    serde_json::from_slice(&manifest_bytes)
        .map_err(|error| format!("Failed to parse signed addon manifest: {error}"))
}

/// Downloads a manifest and its detached signature. `None` means the feed has
/// not been published yet.
fn fetch_signed_manifest(url: &str, sig_url: &str, label: &str) -> Result<Option<Vec<u8>>, String> {
    let client = http_client()?;
    let manifest_response = client
        .get(cache_busted_url(url)?)
        .timeout(Duration::from_secs(30))
        .send()
        .map_err(|error| format!("Failed to download {label}: {error}"))?;
    if manifest_response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let manifest_bytes = download::read_response(
        manifest_response
            .error_for_status()
            .map_err(|error| format!("{} request failed: {error}", capitalized(label)))?,
        download::MANIFEST_MAX_BYTES,
        label,
    )?;

    let sig_label = format!("{label} signature");
    let sig_response = client
        .get(cache_busted_url(sig_url)?)
        .timeout(Duration::from_secs(30))
        .send()
        .map_err(|error| format!("Failed to download {sig_label}: {error}"))?;
    if sig_response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let sig_bytes = download::read_response(
        sig_response
            .error_for_status()
            .map_err(|error| format!("{} request failed: {error}", capitalized(&sig_label)))?,
        download::SIGNATURE_MAX_BYTES,
        &sig_label,
    )?;

    verify_manifest_signature(&manifest_bytes, &sig_bytes)?;
    Ok(Some(manifest_bytes))
}

fn capitalized(label: &str) -> String {
    let mut chars = label.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

fn fetch_verified_package(manifest: &AddonManifest) -> Result<Vec<u8>, String> {
    validate_github_release_url(&manifest.artifact.url)?;
    download_verified(
        &manifest.artifact.url,
        manifest.artifact.size,
        &manifest.artifact.sha256,
        PACKAGE_MAX_BYTES,
        "Addon package",
        true,
    )
}

/// Downloads exactly `size` bytes and checks them against a signed SHA-256.
fn download_verified(
    url: &str,
    size: u64,
    sha256: &str,
    max_bytes: u64,
    label: &str,
    cache_bust: bool,
) -> Result<Vec<u8>, String> {
    download::validate_size(size, max_bytes, label)?;
    let url = if cache_bust {
        cache_busted_url(url)?
    } else {
        url.to_string()
    };
    let response = http_client()?
        .get(url)
        .send()
        .map_err(|error| format!("Failed to download {}: {error}", label.to_lowercase()))?
        .error_for_status()
        .map_err(|error| format!("{label} request failed: {error}"))?;
    let package = download::read_exact_response(response, size, max_bytes, label)?;

    let actual_hash = sha256_hex(&package);
    if actual_hash != sha256 {
        return Err(format!(
            "{label} SHA-256 mismatch: expected {sha256}, got {actual_hash}."
        ));
    }

    Ok(package)
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn http_client() -> Result<reqwest::blocking::Client, String> {
    match &*HTTP_CLIENT {
        Ok(client) => Ok(client.clone()),
        Err(error) => Err(error.clone()),
    }
}

fn cache_busted_url(value: &str) -> Result<String, String> {
    let mut url = Url::parse(value).map_err(|error| format!("Invalid download URL: {error}"))?;
    url.query_pairs_mut()
        .append_pair("brickCache", &Uuid::new_v4().to_string());
    Ok(url.to_string())
}

fn verify_manifest_signature(
    manifest_bytes: &[u8],
    signature_response: &[u8],
) -> Result<(), String> {
    if ADDON_PUBLIC_KEY_B64.is_empty() {
        return Err("Brick was built without BRICK_ADDON_PUBLIC_KEY_B64.".to_string());
    }

    let public_key_bytes = B64
        .decode(ADDON_PUBLIC_KEY_B64.trim())
        .map_err(|error| format!("Invalid embedded addon public key: {error}"))?;
    let public_key: [u8; 32] = public_key_bytes
        .as_slice()
        .try_into()
        .map_err(|_| "Embedded addon public key must be 32 bytes.".to_string())?;
    let verifying_key = VerifyingKey::from_bytes(&public_key)
        .map_err(|error| format!("Invalid embedded addon public key: {error}"))?;

    let signature_text = String::from_utf8_lossy(signature_response);
    let signature_bytes = B64
        .decode(signature_text.trim())
        .map_err(|error| format!("Invalid addon manifest signature encoding: {error}"))?;
    let signature: [u8; 64] = signature_bytes
        .as_slice()
        .try_into()
        .map_err(|_| "Addon manifest signature must be 64 bytes.".to_string())?;
    let signature = Signature::from_bytes(&signature);

    verifying_key
        .verify(manifest_bytes, &signature)
        .map_err(|error| format!("Addon manifest signature verification failed: {error}"))
}

fn validate_manifest(manifest: &AddonManifest) -> Result<(), String> {
    if manifest.schema != 1 {
        return Err(format!(
            "Unsupported addon manifest schema {}.",
            manifest.schema
        ));
    }
    if manifest.package_id != PACKAGE_ID {
        return Err(format!(
            "Unexpected addon package id {}.",
            manifest.package_id
        ));
    }
    if manifest.version.trim().is_empty() {
        return Err("Addon manifest version is empty.".to_string());
    }
    if manifest.commit.trim().is_empty() || manifest.built_at.trim().is_empty() {
        return Err("Addon manifest is missing build metadata.".to_string());
    }
    if manifest.artifact.folders.is_empty() {
        return Err("Addon manifest does not list addon folders.".to_string());
    }
    download::validate_size(manifest.artifact.size, PACKAGE_MAX_BYTES, "Addon package")?;
    if !is_sha256_hex(&manifest.artifact.sha256) {
        return Err("Addon manifest contains an invalid SHA-256 hash.".to_string());
    }
    for folder in &manifest.artifact.folders {
        if !ALLOWED_FOLDERS.contains(&folder.as_str()) {
            return Err(format!(
                "Addon manifest contains unsupported folder {folder}."
            ));
        }
    }
    validate_github_release_url(&manifest.artifact.url)
}

fn validate_github_release_url(value: &str) -> Result<(), String> {
    let url = Url::parse(value).map_err(|error| format!("Invalid artifact URL: {error}"))?;
    if url.scheme() != "https" {
        return Err("Artifact URL must use HTTPS.".to_string());
    }
    if url.host_str() != Some("github.com") {
        return Err("Artifact URL must be hosted on github.com.".to_string());
    }

    let expected_prefix = format!("/{FEED_OWNER}/{FEED_REPO}/releases/download/{FEED_TAG}/");
    if !url.path().starts_with(&expected_prefix) {
        return Err("Artifact URL is outside the Brick addon feed release.".to_string());
    }

    Ok(())
}

fn addon_toc_matches_version(addons_dir: &Path, folder: &str, expected_version: &str) -> bool {
    let toc_path = addons_dir.join(folder).join(format!("{folder}.toc"));
    let Ok(contents) = fs::read_to_string(toc_path) else {
        return false;
    };

    contents
        .trim_start_matches('\u{feff}')
        .lines()
        .find_map(|line| {
            let metadata = line.trim().strip_prefix("##")?;
            let (key, value) = metadata.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case("Version")
                .then_some(value.trim())
        })
        .is_some_and(|version| !version.is_empty() && version == expected_version.trim())
}

fn installed_addons_match_version(client: &WowClient, manifest: &AddonManifest) -> bool {
    let addons_dir = addons_dir_for_client(client);
    manifest
        .artifact
        .folders
        .iter()
        .all(|folder| addon_toc_matches_version(&addons_dir, folder, &manifest.version))
}

fn client_supported_by_manifest(client: &WowClient, manifest: &AddonManifest) -> bool {
    let artifact = &manifest.artifact;
    artifact.flavors.is_empty()
        || artifact.flavors.contains(&client.flavor)
        || artifact
            .additional_flavors
            .iter()
            .any(|flavor| flavor == client.flavor.as_str())
}

fn client_needs_install(client: &WowClient, manifest: &AddonManifest) -> bool {
    client_supported_by_manifest(client, manifest)
        && (client.last_installed_sha256.as_deref() != Some(manifest.artifact.sha256.as_str())
            || !installed_addons_match_version(client, manifest))
}

fn install_package_for_client(
    client: &WowClient,
    manifest: &AddonManifest,
    package: &[u8],
) -> Result<(), String> {
    install_owned_folders(
        &manifest.package_id,
        &addons_dir_for_client(client),
        &manifest.version,
        &manifest.artifact.folders,
        package,
    )
}

/// Installs like `install_folders`, and keeps a record per addon (`owner`) of
/// the folders and version Brick installed for it. A folder of the last install
/// that the new release no longer lists is removed, as an addon manager does,
/// so it does not stay loaded beside what replaced it. Only a folder Brick
/// itself wrote is ever removed: it is in Brick's record for this addon, and
/// its TOC still carries the version Brick installed, so a copy that anything
/// else has replaced since is left alone. Anything unclear leaves the folder.
fn install_owned_folders(
    owner: &str,
    addons_dir: &Path,
    version: &str,
    folders: &[String],
    package: &[u8],
) -> Result<(), String> {
    install_folders(addons_dir, version, folders, package)?;
    let record_path = addons_dir.join(INSTALLED_RECORD);
    let mut record: BTreeMap<String, InstalledRecord> = fs::read(&record_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    if let Some(last) = record.get(owner) {
        for dropped in &last.folders {
            let listed = folders.iter().any(|f| f.eq_ignore_ascii_case(dropped));
            // one folder directly inside AddOns, never a path
            let plain = Path::new(dropped).file_name().and_then(|n| n.to_str())
                == Some(dropped.as_str())
                && !dropped.starts_with('.');
            let taken = record.iter().any(|(other, theirs)| {
                other != owner && theirs.folders.iter().any(|f| f.eq_ignore_ascii_case(dropped))
            });
            if !listed
                && plain
                && !taken
                && addon_toc_matches_version(addons_dir, dropped, &last.version)
            {
                let _ = fs::remove_dir_all(addons_dir.join(dropped));
            }
        }
    }
    record.insert(
        owner.to_string(),
        InstalledRecord {
            version: version.to_string(),
            folders: folders.to_vec(),
        },
    );
    if let Ok(json) = serde_json::to_vec_pretty(&record) {
        let _ = fs::write(&record_path, json);
    }
    Ok(())
}

const INSTALLED_RECORD: &str = ".brick-installed.json";

#[derive(Serialize, Deserialize)]
struct InstalledRecord {
    version: String,
    folders: Vec<String>,
}

/// Replaces `folders` in `addons_dir` with the package contents after every
/// folder's TOC matches `version`. Other addon folders are never touched.
fn install_folders(
    addons_dir: &Path,
    version: &str,
    folders: &[String],
    package: &[u8],
) -> Result<(), String> {
    ensure_sync_allowed()?;
    fs::create_dir_all(addons_dir)
        .map_err(|error| format!("Failed to create {}: {error}", addons_dir.display()))?;

    let tx_id = format!("{}-{}", safe_version(version), Uuid::new_v4());
    let staging_dir = addons_dir.join(".brick-staging").join(&tx_id);
    if staging_dir.exists() {
        fs::remove_dir_all(&staging_dir)
            .map_err(|error| format!("Failed to clean {}: {error}", staging_dir.display()))?;
    }
    fs::create_dir_all(&staging_dir)
        .map_err(|error| format!("Failed to create {}: {error}", staging_dir.display()))?;
    let _staging_cleanup = StagingCleanup(&staging_dir);

    extract_package(package, &staging_dir, folders)?;

    for folder in folders {
        if !staging_dir.join(folder).is_dir() {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(format!("Addon package did not contain folder {folder}."));
        }
        if !addon_toc_matches_version(&staging_dir, folder, version) {
            return Err(format!(
                "Addon package TOC version mismatch for {folder}; expected {}.",
                version.trim()
            ));
        }
    }

    // Cancellation before destructive replacement leaves the old addon intact.
    // After this boundary, the admission guard drains the complete replacement.
    ensure_sync_allowed()?;
    for folder in folders {
        let target = addons_dir.join(folder);
        if target.exists() {
            fs::remove_dir_all(&target)
                .map_err(|error| format!("Failed to delete {}: {error}", target.display()))?;
        }
    }

    for folder in folders {
        let source = staging_dir.join(folder);
        let target = addons_dir.join(folder);
        move_dir(&source, &target).map_err(|error| {
            format!(
                "Failed to install {} to {}: {error}",
                source.display(),
                target.display()
            )
        })?;
    }

    let _ = fs::remove_dir_all(&staging_dir);
    prune_old_transactions(&addons_dir.join(".brick-staging"), 2);
    Ok(())
}

fn addons_dir_for_client(client: &WowClient) -> PathBuf {
    PathBuf::from(&client.path).join("Interface").join("AddOns")
}

struct StagingCleanup<'a>(&'a Path);

impl Drop for StagingCleanup<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.0);
    }
}

fn extract_package(
    package: &[u8],
    staging_dir: &Path,
    allowed_folders: &[String],
) -> Result<(), String> {
    extract_package_with_limits(
        package,
        staging_dir,
        allowed_folders,
        ZIP_MAX_ENTRIES,
        ZIP_MAX_EXPANDED_BYTES,
    )
}

fn extract_package_with_limits(
    package: &[u8],
    staging_dir: &Path,
    allowed_folders: &[String],
    max_entries: usize,
    max_expanded_bytes: u64,
) -> Result<(), String> {
    let mut archive = ZipArchive::new(Cursor::new(package))
        .map_err(|error| format!("Failed to open addon zip: {error}"))?;
    if archive.len() > max_entries {
        return Err(format!("Addon zip exceeds the {max_entries}-entry limit."));
    }
    let mut expanded_bytes = 0_u64;

    for index in 0..archive.len() {
        let mut file = archive
            .by_index(index)
            .map_err(|error| format!("Failed to read addon zip entry {index}: {error}"))?;
        let Some(enclosed_name) = file.enclosed_name() else {
            return Err(format!("Addon zip entry {index} has an unsafe path."));
        };

        let relative_path = validate_zip_path(&enclosed_name, allowed_folders)?;
        let output_path = staging_dir.join(relative_path);
        let entry_size = file.size();
        if entry_size > max_expanded_bytes.saturating_sub(expanded_bytes) {
            return Err(format!(
                "Addon zip exceeds the {max_expanded_bytes}-byte expanded size limit."
            ));
        }

        if file.is_dir() {
            fs::create_dir_all(&output_path).map_err(|error| {
                format!(
                    "Failed to create directory {}: {error}",
                    output_path.display()
                )
            })?;
        } else {
            if let Some(parent) = output_path.parent() {
                fs::create_dir_all(parent).map_err(|error| {
                    format!("Failed to create directory {}: {error}", parent.display())
                })?;
            }

            let mut output = fs::File::create(&output_path)
                .map_err(|error| format!("Failed to create {}: {error}", output_path.display()))?;
            let copied = io::copy(&mut file.by_ref().take(entry_size + 1), &mut output)
                .map_err(|error| format!("Failed to extract {}: {error}", output_path.display()))?;
            if copied != entry_size {
                return Err(format!(
                    "Addon zip entry {} has an unexpected expanded size.",
                    output_path.display()
                ));
            }
            expanded_bytes += copied;
        }
    }

    Ok(())
}

fn validate_zip_path(path: &Path, allowed_folders: &[String]) -> Result<PathBuf, String> {
    let mut components = path.components();
    let first = components
        .next()
        .ok_or_else(|| "Addon zip contains an empty path.".to_string())?;

    let Component::Normal(first_name) = first else {
        return Err("Addon zip contains a non-normal top-level path.".to_string());
    };

    let first_name = first_name.to_string_lossy().to_string();
    if !allowed_folders.iter().any(|folder| folder == &first_name) {
        return Err(format!(
            "Addon zip contains unsupported top-level folder {first_name}."
        ));
    }

    for component in path.components() {
        let Component::Normal(part) = component else {
            return Err(format!(
                "Addon zip entry {} contains an unsafe path component.",
                path.display()
            ));
        };

        validate_zip_component(&part.to_string_lossy())?;
    }

    Ok(path.to_path_buf())
}

fn validate_zip_component(component: &str) -> Result<(), String> {
    if component.is_empty()
        || component == "."
        || component == ".."
        || component.contains(':')
        || component.contains('\\')
        || component.contains('\0')
    {
        return Err(format!(
            "Addon zip contains unsafe path component {component}."
        ));
    }

    Ok(())
}

fn move_dir(source: &Path, target: &Path) -> io::Result<()> {
    if target.exists() {
        fs::remove_dir_all(target)?;
    }

    match fs::rename(source, target) {
        Ok(()) => Ok(()),
        Err(_) => {
            copy_dir_all(source, target)?;
            fs::remove_dir_all(source)
        }
    }
}

fn copy_dir_all(source: &Path, target: &Path) -> io::Result<()> {
    fs::create_dir_all(target)?;

    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let destination = target.join(entry.file_name());

        if file_type.is_dir() {
            copy_dir_all(&entry.path(), &destination)?;
        } else {
            fs::copy(entry.path(), destination)?;
        }
    }

    Ok(())
}

fn prune_old_transactions(parent: &Path, keep: usize) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };

    let mut dirs: Vec<_> = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_type()
                .map(|file_type| file_type.is_dir())
                .unwrap_or(false)
        })
        .collect();
    dirs.sort_by_key(|entry| entry.file_name());

    let remove_count = dirs.len().saturating_sub(keep);
    for entry in dirs.into_iter().take(remove_count) {
        let _ = fs::remove_dir_all(entry.path());
    }
}

fn safe_version(version: &str) -> String {
    let cleaned: String = version
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
        .collect();

    if cleaned.is_empty() {
        "unknown".to_string()
    } else {
        cleaned
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

fn now_stamp() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "unknown".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zip::{write::SimpleFileOptions, CompressionMethod, ZipWriter};

    #[test]
    fn deletion_drains_active_sync_and_rejects_work_queued_before_confirmation() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            mpsc,
        };
        let gate = Arc::new(Mutex::new(()));
        let blocked = Arc::new(AtomicBool::new(false));
        let (active_tx, active_rx) = mpsc::channel();
        let (finish_tx, finish_rx) = mpsc::channel();
        let active_gate = gate.clone();
        let active_blocked = blocked.clone();
        let active = thread::spawn(move || {
            let _admission =
                sync_admission(&active_gate, || active_blocked.load(Ordering::SeqCst)).unwrap();
            active_tx.send(()).unwrap();
            finish_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        active_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            gate.try_lock().is_err(),
            "active installation must remain drainable"
        );

        let (queued_tx, queued_rx) = mpsc::channel();
        let queued_gate = gate.clone();
        let queued_blocked = blocked.clone();
        let queued = thread::spawn(move || {
            queued_tx.send(()).unwrap();
            // This represents watcher load/autodetect and manual sync alike.
            let rejected =
                sync_admission(&queued_gate, || queued_blocked.load(Ordering::SeqCst)).is_err();
            rejected
        });
        queued_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        blocked.store(true, Ordering::SeqCst);

        let (drained_tx, drained_rx) = mpsc::channel();
        let draining_gate = gate.clone();
        let drain = thread::spawn(move || {
            let _guard = draining_gate.lock().unwrap();
            drained_tx.send(()).unwrap();
        });
        assert!(drained_rx.try_recv().is_err());
        finish_tx.send(()).unwrap();
        drained_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        active.join().unwrap();
        assert!(
            queued.join().unwrap(),
            "queued work must not inspect or rewrite user settings"
        );
        drain.join().unwrap();
        assert!(sync_admission(&gate, || blocked.load(Ordering::SeqCst)).is_err());
    }

    fn package(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (name, contents) in entries {
            writer.start_file(*name, options).unwrap();
            writer.write_all(contents).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn test_directory() -> PathBuf {
        let path = env::temp_dir().join(format!("brick-archive-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn forever_client_folder_is_recognized_with_its_game_version() {
        let root = test_directory();
        let _cleanup = StagingCleanup(&root);
        let forever = root.join("_forever_");
        fs::create_dir_all(forever.join("Interface").join("AddOns")).unwrap();
        fs::create_dir_all(root.join("_retail_")).unwrap();
        fs::write(
            forever.join(".flavor.info"),
            "Product Flavor!STRING:0\nwowf\n",
        )
        .unwrap();
        fs::write(
            root.join(".build.info"),
            "Branch!STRING:0|Version!STRING:0|Product!STRING:0\n\
             eu|12.1.5.70783|wow\n\
             eu|1.60.1.70938|wowf\n",
        )
        .unwrap();

        for selected in [
            forever.clone(),
            forever.join("Interface"),
            forever.join("Interface").join("AddOns"),
        ] {
            let clients = resolve_wow_clients(&selected).unwrap();
            assert_eq!(clients.len(), 1, "{}", selected.display());
            assert_eq!(clients[0].flavor, Flavor::Forever);
            assert_eq!(clients[0].game_version.as_deref(), Some("1.60.1.70938"));
            assert!(clients[0].id.starts_with("forever-"));
        }

        let clients = resolve_wow_clients(&root).unwrap();
        let flavors: Vec<_> = clients.iter().map(|client| client.flavor).collect();
        assert_eq!(flavors, vec![Flavor::Retail, Flavor::Forever]);

        let saved: Flavor = serde_json::from_str("\"forever\"").unwrap();
        assert_eq!(saved, Flavor::Forever);
    }

    #[test]
    fn verbatim_windows_paths_are_shown_and_matched_in_their_ordinary_form() {
        let forever = r"C:\Program Files (x86)\World of Warcraft\_forever_";
        assert_eq!(
            without_verbatim_prefix(r"\\?\C:\Program Files (x86)\World of Warcraft\_forever_"),
            forever
        );
        assert_eq!(
            without_verbatim_prefix(r"\\?\UNC\nas\games\World of Warcraft\_retail_"),
            r"\\nas\games\World of Warcraft\_retail_"
        );
        for unchanged in [
            forever,
            "/home/user/Games/_retail_",
            r"\\?\Volume{abc}\_retail_",
        ] {
            assert_eq!(without_verbatim_prefix(unchanged), unchanged);
        }

        let root = test_directory();
        let _cleanup = StagingCleanup(&root);
        let path = root.join(SETTINGS_FILE);
        let retail = r"C:\Program Files (x86)\World of Warcraft\_retail_";
        let settings = serde_json::json!({
            "schema": 1,
            "startupEnabled": true,
            "clients": [
                { "id": "retail-a", "flavor": "retail", "path": retail },
                { "id": "forever-b", "flavor": "forever", "path": format!(r"\\?\{forever}") },
                { "id": "retail-c", "flavor": "retail", "path": format!(r"\\?\{retail}") }
            ]
        });
        fs::write(&path, settings.to_string()).unwrap();
        let (settings, warning) = load_settings_from(&path).unwrap();
        assert!(warning.is_none(), "{warning:?}");
        let paths: Vec<_> = settings
            .clients
            .iter()
            .map(|client| client.path.as_str())
            .collect();
        assert_eq!(paths, vec![retail, forever]);
        assert_eq!(settings.clients[1].id, "forever-b");
    }

    fn allowed_folders() -> Vec<String> {
        vec!["AdvanceRaidTools".to_string()]
    }

    fn installed_addon_fixture(root: &Path) -> (WowClient, AddonManifest, Vec<u8>) {
        let version = "v1.7.11-12-g4b579c2";
        let tocs: Vec<_> = ALLOWED_FOLDERS
            .iter()
            .map(|folder| {
                (
                    format!("{folder}/{folder}.toc"),
                    format!("## Interface: 120100\n## Version: {version}\n"),
                )
            })
            .collect();
        let entries: Vec<_> = tocs
            .iter()
            .map(|(path, contents)| (path.as_str(), contents.as_bytes()))
            .collect();
        let zip = package(&entries);
        let manifest = AddonManifest {
            schema: 1,
            package_id: PACKAGE_ID.to_string(),
            version: version.to_string(),
            commit: "test".to_string(),
            built_at: "test".to_string(),
            artifact: ManifestArtifact {
                url: String::new(),
                sha256: sha256_hex(&zip),
                size: zip.len() as u64,
                folders: ALLOWED_FOLDERS
                    .iter()
                    .map(|folder| folder.to_string())
                    .collect(),
                flavors: vec![Flavor::Retail, Flavor::Ptr],
                additional_flavors: Vec::new(),
            },
        };
        let mut client = client_from_flavor_dir(&FLAVOR_INFOS[0], root);
        install_package_for_client(&client, &manifest, &zip).unwrap();
        client.last_installed_version = Some(manifest.version.clone());
        client.last_installed_sha256 = Some(manifest.artifact.sha256.clone());
        (client, manifest, zip)
    }

    #[test]
    fn toc_check_repairs_overwritten_builds_despite_matching_saved_hash() {
        let root = test_directory();
        let _cleanup = StagingCleanup(&root);
        let (client, manifest, zip) = installed_addon_fixture(&root.join("_retail_"));
        let (healthy_client, _, _) = installed_addon_fixture(&root.join("_ptr_"));
        let addons_dir = addons_dir_for_client(&client);
        let unrelated = addons_dir.join("OtherAddon");
        fs::create_dir(&unrelated).unwrap();
        fs::write(unrelated.join("keep.lua"), "keep").unwrap();
        assert!(!client_needs_install(&client, &manifest));

        for folder in &manifest.artifact.folders {
            for version in [
                "v1.7.11-11-g2615914-dirty-local-20260906-164519",
                "v1.7.11-12-gabcdef0",
                "v99.0.0-local",
            ] {
                let installed = addons_dir.join(folder);
                fs::write(
                    installed.join(format!("{folder}.toc")),
                    format!("## Version: {version}\n"),
                )
                .unwrap();
                fs::write(installed.join("local-only.lua"), "test build").unwrap();
                assert!(
                    client_needs_install(&client, &manifest),
                    "{folder}: {version}"
                );
                assert!(!client_needs_install(&healthy_client, &manifest));

                install_package_for_client(&client, &manifest, &zip).unwrap();
                assert!(!client_needs_install(&client, &manifest));
                assert!(!installed.join("local-only.lua").exists());
                assert_eq!(fs::read(unrelated.join("keep.lua")).unwrap(), b"keep");
            }
        }
    }

    #[test]
    fn toc_check_detects_missing_unreadable_and_invalid_tocs_in_every_folder() {
        let root = test_directory();
        let _cleanup = StagingCleanup(&root);
        let (client, manifest, zip) = installed_addon_fixture(&root);
        let addons_dir = addons_dir_for_client(&client);
        for folder in &manifest.artifact.folders {
            let installed = addons_dir.join(folder);
            let toc = installed.join(format!("{folder}.toc"));
            for contents in [
                b"".as_slice(),
                b"## Title: Advance Raid Tools\n",
                b"## Version:  \r\n",
                b"## Version: @project-version@\n",
                b"# Version: v1.7.11-12-g4b579c2\n",
                b"## Version: \xff\n",
            ] {
                fs::write(&toc, contents).unwrap();
                assert!(
                    client_needs_install(&client, &manifest),
                    "{folder}: {contents:?}"
                );
            }
            fs::remove_file(&toc).unwrap();
            assert!(client_needs_install(&client, &manifest));
            // A directory in place of a TOC fails reads on Windows and Unix,
            // independent of the permissions of the user running the test.
            fs::create_dir(&toc).unwrap();
            assert!(client_needs_install(&client, &manifest));
            fs::remove_dir_all(&installed).unwrap();
            assert!(client_needs_install(&client, &manifest));

            install_package_for_client(&client, &manifest, &zip).unwrap();
            assert!(!client_needs_install(&client, &manifest));
        }
    }

    #[test]
    fn matching_tocs_skip_install_but_still_require_saved_hash_and_supported_flavor() {
        let root = test_directory();
        let _cleanup = StagingCleanup(&root);
        let (mut client, mut manifest, _) = installed_addon_fixture(&root);
        for folder in &manifest.artifact.folders {
            fs::write(
                addons_dir_for_client(&client)
                    .join(folder)
                    .join(format!("{folder}.toc")),
                format!(
                    "\u{feff}## Interface: 120100\r\n  ## version : \t{} \r\nmain.lua\r\n",
                    manifest.version
                ),
            )
            .unwrap();
        }
        assert!(!client_needs_install(&client, &manifest));
        client.last_installed_sha256 = Some("different package hash".into());
        assert!(client_needs_install(&client, &manifest));
        client.last_installed_sha256 = None;
        assert!(client_needs_install(&client, &manifest));
        client.flavor = Flavor::Classic;
        assert!(!client_needs_install(&client, &manifest));
        client.flavor = Flavor::Forever;
        assert!(!client_needs_install(&client, &manifest));
        manifest.artifact.additional_flavors = vec!["future".into(), "forever".into()];
        assert!(client_needs_install(&client, &manifest));
    }

    #[test]
    fn manifest_names_forever_where_older_releases_ignore_it() {
        let json = r#"{"url":"u","sha256":"s","size":1,"folders":[],
            "flavors":["retail","classic"],"additionalFlavors":["forever","not-yet-known"]}"#;
        let artifact: ManifestArtifact = serde_json::from_str(json).unwrap();
        assert_eq!(artifact.flavors, vec![Flavor::Retail, Flavor::Classic]);
        assert_eq!(
            artifact.additional_flavors,
            vec!["forever", "not-yet-known"]
        );
        // The frozen field still rejects names a release does not know, which
        // is why newer flavors must not be published there.
        let strict = r#"{"url":"u","sha256":"s","size":1,"folders":[],"flavors":["forever","x"]}"#;
        assert!(serde_json::from_str::<ManifestArtifact>(strict).is_err());
    }

    #[test]
    fn package_toc_mismatch_preserves_all_installed_folders_and_cleans_staging() {
        let root = test_directory();
        let _cleanup = StagingCleanup(&root);
        let (client, manifest, _) = installed_addon_fixture(&root);
        let addons_dir = addons_dir_for_client(&client);
        for contents in ["## Version: wrong\n", "## Title: Missing version\n"] {
            let zip = package(&[
                (
                    "AdvanceRaidTools/AdvanceRaidTools.toc",
                    b"## Version: v1.7.11-12-g4b579c2\n",
                ),
                (
                    "AdvanceRaidTools_Libraries/AdvanceRaidTools_Libraries.toc",
                    b"## Version: v1.7.11-12-g4b579c2\n",
                ),
                (
                    "AdvanceRaidTools_Options/AdvanceRaidTools_Options.toc",
                    contents.as_bytes(),
                ),
            ]);
            let error = install_package_for_client(&client, &manifest, &zip).unwrap_err();
            assert!(error.contains("TOC version mismatch for AdvanceRaidTools_Options"));
            for folder in &manifest.artifact.folders {
                assert_eq!(
                    fs::read_to_string(addons_dir.join(folder).join(format!("{folder}.toc")))
                        .unwrap(),
                    format!("## Interface: 120100\n## Version: {}\n", manifest.version)
                );
            }
            assert!(!client_needs_install(&client, &manifest));
            assert_eq!(
                fs::read_dir(addons_dir.join(".brick-staging"))
                    .unwrap()
                    .count(),
                0
            );
        }
    }

    #[test]
    fn missing_empty_and_whitespace_settings_load_defaults() {
        let root = test_directory();
        let _cleanup = StagingCleanup(&root);
        let path = root.join(SETTINGS_FILE);
        let defaults = serde_json::to_value(Settings::default()).unwrap();
        assert_eq!(
            serde_json::to_value(load_settings_from(&path).unwrap().0).unwrap(),
            defaults
        );
        for contents in ["", " \r\n\t"] {
            fs::write(&path, contents).unwrap();
            let (settings, warning) = load_settings_from(&path).unwrap();
            assert_eq!(serde_json::to_value(settings).unwrap(), defaults);
            assert!(warning.is_none(), "{warning:?}");
            save_settings_to(&path, &Settings::default()).unwrap();
            assert_eq!(
                serde_json::to_value(load_settings_from(&path).unwrap().0).unwrap(),
                defaults
            );
        }
    }

    #[test]
    fn damaged_settings_are_preserved_before_recovery() {
        for contents in [
            b"{\"schema\":1,".as_slice(),
            b"\xff\x00broken",
            b"null",
            b"{\"clients\":false}",
        ] {
            let root = test_directory();
            let _cleanup = StagingCleanup(&root);
            let path = root.join(SETTINGS_FILE);
            fs::write(&path, contents).unwrap();
            let (settings, warning) = load_settings_from(&path).unwrap();
            assert!(settings.clients.is_empty());
            assert!(warning
                .unwrap()
                .contains("Recovered damaged Brick settings"));
            assert!(!path.exists());
            let preserved = fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
            assert!(preserved
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("settings.json.corrupt-"));
            assert_eq!(fs::read(&preserved).unwrap(), contents);
            save_settings_to(&path, &settings).unwrap();
            assert!(load_settings_from(&path).unwrap().1.is_none());
            assert_eq!(fs::read(preserved).unwrap(), contents);
        }
    }

    #[test]
    fn settings_io_errors_are_not_treated_as_missing_or_corrupt() {
        let root = test_directory();
        let _cleanup = StagingCleanup(&root);
        let path = root.join(SETTINGS_FILE);
        fs::create_dir(&path).unwrap();
        assert!(load_settings_from(&path)
            .unwrap_err()
            .contains("Failed to read Brick settings"));
        assert!(path.is_dir());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    }

    #[test]
    fn installed_results_preserve_concurrent_preferences_and_client_changes() {
        let root = test_directory();
        let _cleanup = StagingCleanup(&root);
        let retail = client_from_flavor_dir(&FLAVOR_INFOS[0], &root.join("_retail_"));
        let ptr = client_from_flavor_dir(&FLAVOR_INFOS[1], &root.join("_ptr_"));
        let added = client_from_flavor_dir(&FLAVOR_INFOS[3], &root.join("_beta_"));
        let mut result = retail.clone();
        result.last_installed_version = Some("new version".into());
        result.last_installed_sha256 = Some("new sha".into());
        result.last_sync_at = Some("now".into());

        let mut latest = Settings {
            startup_enabled: false,
            startup_minimized: false,
            clients: vec![retail, added.clone()],
            ..Settings::default()
        };
        latest.clients[0].game_version = Some("new game version".into());
        assert!(merge_installed_clients(&mut latest, &[result, ptr]));
        assert!(!latest.startup_enabled);
        assert!(!latest.startup_minimized);
        assert_eq!(latest.clients.len(), 2);
        assert_eq!(
            latest.clients[0].last_installed_sha256.as_deref(),
            Some("new sha")
        );
        assert_eq!(
            latest.clients[0].game_version.as_deref(),
            Some("new game version")
        );
        assert_eq!(
            serde_json::to_value(&latest.clients[1]).unwrap(),
            serde_json::to_value(added).unwrap()
        );
    }

    #[test]
    fn recovery_and_unwritable_logs_do_not_block_detection_or_preferences() {
        // A child process isolates the real config/detection environment from
        // both the user's profile and concurrently running unit tests.
        const PROFILE_ENV: &str = "BRICK_RECOVERY_TEST_PROFILE";
        if let Some(root) = env::var_os(PROFILE_ENV) {
            let root = PathBuf::from(root);
            assert!(config_dir().unwrap().starts_with(&root));
            // Windows replaces ProgramFiles while creating a process. Set the
            // fixture path inside this isolated, single-test child instead.
            // Environment mutation is thread-safe on Windows.
            #[cfg(windows)]
            env::set_var("ProgramFiles", root.join("program-files"));
            let expected = normalize_path(
                &root
                    .join("program-files")
                    .join("World of Warcraft")
                    .join("_retail_"),
            );
            let view = load_view().unwrap();
            assert!(!view.setup_required);
            assert!(view
                .settings
                .clients
                .iter()
                .any(|client| same_path(&client.path, &expected.to_string_lossy())));
            // A directory at the log filename makes logging unreadable and
            // unwritable on Windows and Unix, without privilege-dependent tests.
            assert!(logs_path().unwrap().is_dir());
            let view = set_startup_minimized(false).unwrap();
            assert!(!view.settings.startup_minimized);
            assert!(!startup_minimized_enabled());
            assert!(!load_view().unwrap().setup_required);
            return;
        }
        for contents in ["", "  \r\n", "{broken"] {
            let root = test_directory();
            let _cleanup = StagingCleanup(&root);
            let config = root.join(APP_ID);
            fs::create_dir_all(config.join(LOG_FILE)).unwrap();
            fs::write(config.join(SETTINGS_FILE), contents).unwrap();
            fs::create_dir_all(root.join("program-files/World of Warcraft/_retail_")).unwrap();
            let output = std::process::Command::new(env::current_exe().unwrap())
                .args(["--exact", "addon::tests::recovery_and_unwritable_logs_do_not_block_detection_or_preferences", "--nocapture"])
                .env(PROFILE_ENV, &root)
                .env("APPDATA", &root)
                .env("LOCALAPPDATA", &root)
                .env("XDG_CONFIG_HOME", &root)
                .env("ProgramFiles", root.join("program-files"))
                .output().unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    fn interrupted_log_lines_do_not_hide_valid_entries() {
        let root = test_directory();
        let _cleanup = StagingCleanup(&root);
        let path = root.join(LOG_FILE);
        let entry = LogEntry {
            at: "now".into(),
            level: LogLevel::Info,
            message: "valid".into(),
        };
        let mut bytes = b"invalid\xff\n".to_vec();
        serde_json::to_writer(&mut bytes, &entry).unwrap();
        bytes.extend_from_slice(b"\n{truncated");
        fs::write(&path, bytes).unwrap();
        let logs = read_logs_from(&path).unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].message, "valid");
        record_log_to(&path, LogLevel::Info, "after interrupted write".into()).unwrap();
        let logs = read_logs_from(&path).unwrap();
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[1].message, "after interrupted write");
    }

    #[test]
    fn oversized_legacy_logs_read_only_a_bounded_tail_and_keep_the_latest_entries() {
        struct MeasuredReader {
            file: fs::File,
            bytes_read: usize,
        }
        impl Read for MeasuredReader {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                let count = self.file.read(buffer)?;
                self.bytes_read += count;
                Ok(count)
            }
        }
        impl Seek for MeasuredReader {
            fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
                self.file.seek(position)
            }
        }
        let root = test_directory();
        let _cleanup = StagingCleanup(&root);
        let path = root.join(LOG_FILE);
        let mut file = fs::File::create(&path).unwrap();
        file.set_len(64 * MAX_LOG_BYTES).unwrap();
        file.seek(SeekFrom::End(0)).unwrap();
        file.write_all(b"\n").unwrap();
        for index in 0..100 {
            let entry = LogEntry {
                at: "now".into(),
                level: LogLevel::Info,
                message: index.to_string(),
            };
            serde_json::to_writer(&mut file, &entry).unwrap();
            file.write_all(b"\n").unwrap();
        }
        file.write_all(b"{interrupted").unwrap();
        drop(file);
        let mut reader = MeasuredReader {
            file: fs::File::open(&path).unwrap(),
            bytes_read: 0,
        };
        let (_, truncated) = read_log_tail(&mut reader).unwrap();
        assert!(truncated);
        assert!(reader.bytes_read <= MAX_LOG_BYTES as usize + 1);
        drop(reader);
        let logs = read_logs_from(&path).unwrap();
        assert_eq!(logs.len(), MAX_LOG_ENTRIES);
        assert_eq!(logs.first().unwrap().message, "20");
        assert_eq!(logs.last().unwrap().message, "99");
        assert!(fs::metadata(&path).unwrap().len() < MAX_LOG_BYTES);
        assert_eq!(read_logs_from(&path).unwrap().len(), MAX_LOG_ENTRIES);
    }

    #[test]
    fn bounded_log_tail_distinguishes_complete_lines_from_partial_first_records() {
        let line = b"{\"at\":\"now\",\"level\":\"info\",\"message\":\"boundary\"}\n";
        for preceding in [b'\n', b'x'] {
            let mut bytes = vec![preceding];
            bytes.extend_from_slice(line);
            bytes.resize(MAX_LOG_BYTES as usize + 1, b'\n');
            let (tail, truncated) = read_log_tail(&mut Cursor::new(bytes)).unwrap();
            assert!(truncated);
            assert_eq!(tail.starts_with(line), preceding == b'\n');
        }
    }

    #[test]
    fn recording_without_loading_a_view_bounds_legacy_files_and_utf8_messages() {
        let root = test_directory();
        let _cleanup = StagingCleanup(&root);
        let path = root.join(LOG_FILE);
        fs::File::create(&path)
            .unwrap()
            .set_len(MAX_LOG_BYTES * 2)
            .unwrap();
        record_log_to(&path, LogLevel::Warn, "😀".repeat(MAX_LOG_MESSAGE_BYTES)).unwrap();
        assert!(fs::metadata(&path).unwrap().len() <= MAX_LOG_BYTES);
        let logs = read_logs_from(&path).unwrap();
        assert_eq!(logs.len(), 1);
        assert!(logs[0].message.len() <= MAX_LOG_MESSAGE_BYTES);
        assert!(logs[0].message.ends_with('…'));
        // Repeated verbose appends remain bounded even without any view reads.
        for _ in 0..45 {
            record_log_to(&path, LogLevel::Info, "\0".repeat(MAX_LOG_MESSAGE_BYTES)).unwrap();
            assert!(fs::metadata(&path).unwrap().len() <= MAX_LOG_BYTES);
        }
        record_log_to(&path, LogLevel::Info, "latest entry".into()).unwrap();
        let logs = read_logs_from(&path).unwrap();
        assert!(logs.len() <= MAX_LOG_ENTRIES);
        assert_eq!(logs.last().unwrap().message, "latest entry");
    }

    #[test]
    fn legacy_paused_settings_resume_updates_without_changing_preferences_or_clients() {
        for startup_enabled in [false, true] {
            let legacy = serde_json::json!({
                "schema": 1,
                "watcherEnabled": false,
                "startupEnabled": startup_enabled,
                "startupMinimized": false,
                "clients": [{
                    "id": "retail",
                    "flavor": "retail",
                    "path": "World of Warcraft/_retail_",
                    "gameVersion": "12.0.0",
                    "lastInstalledVersion": "1.7.1",
                    "lastInstalledSha256": "abc123",
                    "lastSyncAt": "2026-09-05T13:00:00Z"
                }]
            });
            let settings: Settings = serde_json::from_value(legacy.clone()).unwrap();
            assert!(settings.watcher_enabled);
            assert_eq!(settings.startup_enabled, startup_enabled);
            assert!(!settings.startup_minimized);

            let saved = serde_json::to_value(settings).unwrap();
            assert_eq!(saved["watcherEnabled"], true);
            assert_eq!(saved["clients"], legacy["clients"]);
            assert_eq!(saved["startupEnabled"], legacy["startupEnabled"]);
            assert_eq!(saved["startupMinimized"], legacy["startupMinimized"]);
        }
    }

    #[test]
    fn extracts_a_managed_package_at_the_resource_limits() {
        let root = test_directory();
        let _cleanup = StagingCleanup(&root);
        let zip = package(&[
            ("AdvanceRaidTools/a.lua", b"abc"),
            ("AdvanceRaidTools/b.lua", b"de"),
        ]);
        extract_package_with_limits(&zip, &root, &allowed_folders(), 2, 5).unwrap();
        assert_eq!(
            fs::read(root.join("AdvanceRaidTools/a.lua")).unwrap(),
            b"abc"
        );
        assert_eq!(
            fs::read(root.join("AdvanceRaidTools/b.lua")).unwrap(),
            b"de"
        );
    }

    #[test]
    fn archive_symlinks_are_extracted_as_regular_data_without_touching_the_target() {
        let root = test_directory();
        let _cleanup = StagingCleanup(&root);
        let staging = root.join("staging");
        let outside = root.join("outside.lua");
        fs::write(&outside, b"keep").unwrap();
        let mut zip = package(&[("AdvanceRaidTools/link.lua", b"../../outside.lua")]);
        let central = zip
            .windows(4)
            .position(|bytes| bytes == b"PK\x01\x02")
            .unwrap();
        zip[central + 5] = 3; // Unix creator, with a symlink in external attributes.
        zip[central + 38..central + 42].copy_from_slice(&(0o120777_u32 << 16).to_le_bytes());
        assert_eq!(
            ZipArchive::new(Cursor::new(&zip))
                .unwrap()
                .by_index(0)
                .unwrap()
                .unix_mode()
                .unwrap()
                & 0o170000,
            0o120000
        );

        extract_package(&zip, &staging, &allowed_folders()).unwrap();
        let extracted = staging.join("AdvanceRaidTools/link.lua");
        assert!(fs::symlink_metadata(&extracted)
            .unwrap()
            .file_type()
            .is_file());
        assert_eq!(fs::read(&extracted).unwrap(), b"../../outside.lua");
        assert_eq!(fs::read(&outside).unwrap(), b"keep");
    }

    #[cfg(unix)]
    #[test]
    fn archive_permissions_cannot_create_privileged_files() {
        use std::os::unix::fs::PermissionsExt;
        let root = test_directory();
        let _cleanup = StagingCleanup(&root);
        let mut zip = package(&[("AdvanceRaidTools/a.lua", b"data")]);
        let central = zip
            .windows(4)
            .position(|bytes| bytes == b"PK\x01\x02")
            .unwrap();
        zip[central + 5] = 3;
        zip[central + 38..central + 42].copy_from_slice(&(0o107777_u32 << 16).to_le_bytes());
        // zip 9 already masks setuid, setgid and sticky bits from unix_mode();
        // the archive still carries them, and extraction must never apply them.
        assert_eq!(
            u32::from_le_bytes(zip[central + 38..central + 42].try_into().unwrap()) >> 16 & 0o7000,
            0o7000
        );

        extract_package(&zip, &root, &allowed_folders()).unwrap();
        let extracted = root.join("AdvanceRaidTools/a.lua");
        assert_eq!(
            fs::metadata(&extracted).unwrap().permissions().mode() & 0o7000,
            0
        );
        assert_eq!(fs::read(&extracted).unwrap(), b"data");
    }

    #[test]
    fn rejects_too_many_entries_and_combined_archive_expansion() {
        let root = test_directory();
        let _cleanup = StagingCleanup(&root);
        let zip = package(&[
            ("AdvanceRaidTools/a.lua", b"abc"),
            ("AdvanceRaidTools/b.lua", b"de"),
        ]);
        let error = extract_package_with_limits(&zip, &root, &allowed_folders(), 1, 5).unwrap_err();
        assert!(error.contains("entry limit"));
        assert!(!root.join("AdvanceRaidTools").exists());

        let error = extract_package_with_limits(&zip, &root, &allowed_folders(), 2, 4).unwrap_err();
        assert!(error.contains("expanded size limit"));
        assert!(!root.join("AdvanceRaidTools/b.lua").exists());
    }

    #[test]
    fn rejects_an_entry_that_lies_about_its_expanded_size() {
        let root = test_directory();
        let _cleanup = StagingCleanup(&root);
        let mut zip = package(&[("AdvanceRaidTools/a.lua", b"abcde")]);
        let central = zip
            .windows(4)
            .position(|bytes| bytes == b"PK\x01\x02")
            .unwrap();
        zip[central + 24..central + 28].copy_from_slice(&1_u32.to_le_bytes());
        assert!(extract_package_with_limits(&zip, &root, &allowed_folders(), 1, 4).is_err());
    }

    #[test]
    fn failed_extraction_preserves_installed_addons_and_cleans_staging() {
        let root = test_directory();
        let _cleanup = StagingCleanup(&root);
        let client = WowClient {
            id: "test".to_string(),
            flavor: Flavor::Retail,
            path: root.to_string_lossy().to_string(),
            game_version: None,
            last_installed_version: None,
            last_installed_sha256: None,
            last_sync_at: None,
        };
        let addons_dir = addons_dir_for_client(&client);
        let installed = addons_dir.join("AdvanceRaidTools");
        fs::create_dir_all(&installed).unwrap();
        fs::write(installed.join("existing.lua"), b"keep").unwrap();
        let zip = package(&[
            ("AdvanceRaidTools/new.lua", b"new"),
            ("../outside.lua", b"unsafe"),
        ]);
        let manifest = AddonManifest {
            schema: 1,
            package_id: PACKAGE_ID.to_string(),
            version: "1.0.0".to_string(),
            commit: "test".to_string(),
            built_at: "test".to_string(),
            artifact: ManifestArtifact {
                url: String::new(),
                sha256: sha256_hex(&zip),
                size: zip.len() as u64,
                folders: allowed_folders(),
                flavors: Vec::new(),
                additional_flavors: Vec::new(),
            },
        };

        assert!(install_package_for_client(&client, &manifest, &zip).is_err());
        assert_eq!(fs::read(installed.join("existing.lua")).unwrap(), b"keep");
        assert!(!installed.join("new.lua").exists());
        assert_eq!(
            fs::read_dir(addons_dir.join(".brick-staging"))
                .unwrap()
                .count(),
            0
        );
        assert!(!addons_dir.join("outside.lua").exists());
    }
}
