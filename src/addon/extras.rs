//! Optional addons.
//!
//! Third-party addons belong to their authors and are not redistributed by
//! Brick. CI signs a small manifest that pins each addon's official download
//! by URL, size and SHA-256: the author's GitHub release zip, or the files of
//! the newest tag in the author's public CurseForge repository. Brick
//! downloads from those sources and installs only after the bytes match.
//!
//! AdvanceWigs, the guild's own BigWigs build, is private to the guild and
//! never appears in the public manifest. The Brick API serves it to signed-in
//! members, and Brick installs it only after the bytes match the hash the API
//! announced.

use std::{
    collections::{BTreeMap, HashMap},
    io::{Cursor, Write},
    path::Path,
};

use serde::Deserialize;
use url::Url;

use super::{
    addon_toc_matches_version, addons_dir_for_client, download_verified, ensure_sync_allowed,
    fetch_signed_manifest, http_client, install_owned_folders_with, is_sha256_hex, record_log,
    recorded_version, sha256_hex, validate_zip_path, Flavor, LogLevel, Settings, WowClient,
};

const FEED_URL: &str =
    "https://github.com/IsogiE/Brick-Releases/releases/download/addon-feed-v3/extra-addons-manifest.json";
const FEED_SIG_URL: &str =
    "https://github.com/IsogiE/Brick-Releases/releases/download/addon-feed-v3/extra-addons-manifest.json.sig";
const MANIFEST_KIND: &str = "brick-extra-addons";
const PACKAGE_MAX_BYTES: u64 = 16 * 1024 * 1024;
const SOURCE_MAX_FILES: usize = 2_000;
const CURSEFORGE_REPOS: &str = "https://repos.curseforge.com/wow/";
/// The BigWigs packager replaces this token with the tag when it builds a
/// release; files read straight from a tag still contain it.
const VERSION_TOKEN: &[u8] = b"@project-version@";

#[derive(Clone, Copy)]
enum Source {
    /// The packaged zip attached to the author's newest GitHub release.
    GitHubRelease { repo: &'static str },
    /// The files of the newest version tag in the author's CurseForge
    /// Subversion repository, which is readable without an API key.
    CurseForgeTag { project: &'static str },
    /// A private build served by the Brick API under the selected guild to
    /// signed-in members, at `path` and `{path}/package`.
    Guild { path: &'static str },
}

/// Guild builds are made for the current retail raids.
const GUILD_FLAVORS: &[Flavor] = &[Flavor::Retail, Flavor::Ptr, Flavor::Xptr, Flavor::Beta];
const GUILD_STATUS_MAX_BYTES: u64 = 64 * 1024;

/// Which panel an addon is listed under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
    Troubleshooting,
    BossMods,
    Media,
}

impl Group {
    pub const ALL: [Group; 3] = [Group::Troubleshooting, Group::BossMods, Group::Media];

    pub fn title(self) -> &'static str {
        match self {
            Self::Troubleshooting => "Troubleshooting",
            Self::BossMods => "Boss mods",
            Self::Media => "Media",
        }
    }
}

pub struct ExtraAddon {
    pub id: &'static str,
    pub group: Group,
    pub name: &'static str,
    pub author: &'static str,
    pub project_url: &'static str,
    /// The main folder; its TOC version identifies the installed release.
    folder: &'static str,
    /// Extra top-level folders a package may ship, such as BigWigs' per-raid
    /// modules, which change every tier.
    folder_prefix: Option<&'static str>,
    source: Source,
    requires: &'static [&'static str],
    default_enabled: bool,
    /// A retired catalog id whose saved choice carries over to this addon.
    replaces: Option<&'static str>,
    /// False for an addon whose TOC has no `## Version` line. Brick then
    /// knows its installed release only from its own install record, so a
    /// copy from another addon manager is replaced once with the same
    /// release and left alone after that.
    toc_version: bool,
    /// Part of Advance Raid Tools itself, as its own folders are: always
    /// installed and kept up to date, with no switch to turn it off.
    pub always: bool,
}

pub const CATALOG: &[ExtraAddon] = &[
    ExtraAddon {
        id: "buggrabber",
        group: Group::Troubleshooting,
        name: "BugGrabber",
        author: "Funkeh",
        project_url: "https://www.curseforge.com/wow/addons/bug-grabber",
        folder: "!BugGrabber",
        folder_prefix: None,
        source: Source::CurseForgeTag {
            project: "bug-grabber",
        },
        requires: &[],
        default_enabled: true,
        replaces: None,
        toc_version: true,
        always: false,
    },
    ExtraAddon {
        id: "bugsack",
        group: Group::Troubleshooting,
        name: "BugSack",
        author: "Funkeh",
        project_url: "https://github.com/funkydude/BugSack",
        folder: "BugSack",
        folder_prefix: None,
        source: Source::GitHubRelease {
            repo: "funkydude/BugSack",
        },
        requires: &["buggrabber"],
        default_enabled: true,
        replaces: None,
        toc_version: true,
        always: false,
    },
    ExtraAddon {
        id: "addon-profiler",
        group: Group::Troubleshooting,
        name: "AddOn Profiler",
        author: "Numy",
        project_url: "https://github.com/NumyAddon/AddonProfiler",
        folder: "!!AddonProfiler",
        folder_prefix: None,
        source: Source::GitHubRelease {
            repo: "NumyAddon/AddonProfiler",
        },
        requires: &[],
        default_enabled: true,
        replaces: None,
        toc_version: true,
        always: false,
    },
    // Off by default: raiders who use another boss mod should not get a
    // second one.
    ExtraAddon {
        id: "advancewigs",
        group: Group::BossMods,
        name: "AdvanceWigs",
        author: "Advance",
        project_url: "https://forge.lusaggo.com",
        folder: "BigWigs",
        folder_prefix: Some("BigWigs_"),
        source: Source::Guild {
            path: "/v1/addons/advancewigs",
        },
        requires: &[],
        default_enabled: false,
        replaces: Some("bigwigs"),
        toc_version: true,
        always: false,
    },
    // Sounds, fonts and textures that used to ship with WeakAuras. Forge's
    // debuff sounds can use its sounds, so every raider should have it.
    ExtraAddon {
        id: "weakauras-sharedmedia",
        group: Group::Media,
        name: "WeakAuras SharedMedia",
        author: "The WeakAuras Team",
        project_url: "https://www.curseforge.com/wow/addons/weakauras-sharedmedia",
        folder: "WeakAuras_SharedMedia",
        folder_prefix: None,
        source: Source::GitHubRelease {
            repo: "WeakAuras/WeakAuras_SharedMedia",
        },
        requires: &[],
        default_enabled: true,
        replaces: None,
        toc_version: false,
        always: false,
    },
    ExtraAddon {
        id: "art-media",
        group: Group::Media,
        name: "Advance Raid Tools Media",
        author: "Isogi",
        project_url: "https://github.com/IsogiE/AdvanceRaidTools_Media",
        folder: "AdvanceRaidTools_Media",
        folder_prefix: None,
        source: Source::GitHubRelease {
            repo: "IsogiE/AdvanceRaidTools_Media",
        },
        requires: &[],
        default_enabled: true,
        replaces: None,
        toc_version: true,
        always: true,
    },
];

pub fn find(id: &str) -> Option<&'static ExtraAddon> {
    CATALOG.iter().find(|addon| addon.id == id)
}

pub fn is_enabled(settings: &Settings, id: &str) -> bool {
    let Some(addon) = find(id) else {
        return false;
    };
    addon.always || saved_choice(&settings.extra_addons, addon).unwrap_or(addon.default_enabled)
}

fn saved_choice(choices: &BTreeMap<String, bool>, addon: &ExtraAddon) -> Option<bool> {
    choices
        .get(addon.id)
        .or_else(|| addon.replaces.and_then(|old| choices.get(old)))
        .copied()
}

/// Turning an addon on also turns its dependencies on.
pub(super) fn set_enabled(choices: &mut BTreeMap<String, bool>, addon: &ExtraAddon, enabled: bool) {
    for other in CATALOG {
        if let Some(choice) = saved_choice(choices, other) {
            choices.insert(other.id.to_string(), choice);
        }
    }
    choices.insert(addon.id.to_string(), enabled);
    if enabled {
        for id in addon.requires {
            choices.insert(id.to_string(), true);
        }
    }
    // Drop ids from older or newer catalogs so settings stay tidy.
    choices.retain(|id, _| find(id).is_some());
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Manifest {
    schema: u32,
    kind: String,
    addons: Vec<ManifestAddon>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ManifestAddon {
    id: String,
    version: String,
    artifact: Artifact,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Artifact {
    /// Set for a release zip.
    #[serde(default)]
    url: String,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    size: u64,
    /// Set for an addon assembled from individual source files.
    #[serde(default)]
    files: Vec<SourceFile>,
    folders: Vec<String>,
    #[serde(default)]
    flavors: Vec<Flavor>,
    /// Flavors 0.8.16 and older cannot parse in `flavors`, as plain names.
    #[serde(default)]
    additional_flavors: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SourceFile {
    /// Install path, starting with the addon folder.
    path: String,
    url: String,
    sha256: String,
    size: u64,
}

/// Installs or updates every enabled extra addon. Failures are logged and
/// returned as `Ok`; only a pending account erasure stops the caller.
pub(super) fn sync(settings: &Settings) -> Result<(), String> {
    let wanted: Vec<_> = CATALOG
        .iter()
        .filter(|addon| is_enabled(settings, addon.id))
        .collect();
    if wanted.is_empty() || settings.clients.is_empty() {
        return Ok(());
    }

    ensure_sync_allowed()?;
    let manifest = if wanted
        .iter()
        .any(|addon| !matches!(addon.source, Source::Guild { .. }))
    {
        match fetch_manifest() {
            Ok(manifest) => manifest,
            Err(error) => {
                ensure_sync_allowed()?;
                let _ = record_log(LogLevel::Warn, format!("Extra addons: {error}"));
                None
            }
        }
    } else {
        None
    };

    let mut errors = Vec::new();
    let mut installed = Vec::new();
    for addon in wanted {
        ensure_sync_allowed()?;
        let entry = match addon.source {
            Source::Guild { path } => match fetch_guild_entry(addon, path) {
                Ok(Some(entry)) => entry,
                Ok(None) => continue,
                Err(error) => {
                    errors.push(format!("{}: {error}", addon.name));
                    continue;
                }
            },
            _ => {
                let Some(entry) = manifest
                    .as_ref()
                    .and_then(|manifest| manifest.addons.iter().find(|entry| entry.id == addon.id))
                else {
                    continue;
                };
                entry.clone()
            }
        };
        let entry = &entry;
        if let Err(error) = validate_entry(addon, entry) {
            errors.push(format!("{}: {error}", addon.name));
            continue;
        }
        match sync_addon(&settings.clients, addon, entry) {
            Ok(0) => {}
            Ok(count) => installed.push(format!(
                "{} {} on {count} client(s)",
                addon.name,
                entry.version.trim()
            )),
            Err(error) => errors.push(error),
        }
        ensure_sync_allowed()?;
        let removed = remove_dropped_folders(&settings.clients, addon, entry);
        if !removed.is_empty() {
            let _ = record_log(
                LogLevel::Info,
                format!(
                    "Removed {} folder(s) the release no longer ships: {}.",
                    addon.name,
                    removed.join(", ")
                ),
            );
        }
    }

    ensure_sync_allowed()?;
    if !installed.is_empty() {
        let _ = record_log(
            LogLevel::Info,
            format!("Installed {}.", installed.join(", ")),
        );
    }
    if !errors.is_empty() {
        let _ = record_log(
            LogLevel::Error,
            format!("Extra addons: {}", errors.join("; ")),
        );
    }
    Ok(())
}

fn fetch_manifest() -> Result<Option<Manifest>, String> {
    let Some(bytes) = fetch_signed_manifest(FEED_URL, FEED_SIG_URL, "extra addon manifest")? else {
        return Ok(None);
    };
    let manifest: Manifest = serde_json::from_slice(&bytes)
        .map_err(|error| format!("Failed to parse signed extra addon manifest: {error}"))?;
    if manifest.schema != 1 || manifest.kind != MANIFEST_KIND {
        return Err(format!(
            "Unsupported extra addon manifest {} v{}.",
            manifest.kind, manifest.schema
        ));
    }
    Ok(Some(manifest))
}

/// Returns how many clients were updated.
fn sync_addon(
    clients: &[WowClient],
    addon: &ExtraAddon,
    entry: &ManifestAddon,
) -> Result<usize, String> {
    let targets: Vec<_> = clients
        .iter()
        .filter(|client| needs_install(client, addon, entry))
        .collect();
    if targets.is_empty() {
        return Ok(0);
    }

    let package = match addon.source {
        Source::GitHubRelease { .. } => download_verified(
            &entry.artifact.url,
            entry.artifact.size,
            &entry.artifact.sha256,
            PACKAGE_MAX_BYTES,
            &format!("{} package", addon.name),
            true,
        ),
        Source::CurseForgeTag { .. } => download_source_package(entry),
        Source::Guild { path } => download_guild_package(addon, path, entry),
    }
    .map_err(|error| format!("{}: {error}", addon.name))?;

    let mut installed = 0;
    let mut errors = Vec::new();
    for client in targets {
        ensure_sync_allowed()?;
        match install_owned_folders_with(
            addon.id,
            &addons_dir_for_client(client),
            &entry.version,
            &entry.artifact.folders,
            &package,
            addon.toc_version,
        ) {
            Ok(()) => installed += 1,
            Err(error) => errors.push(format!("{} on {}: {error}", addon.name, client.path)),
        }
    }
    if errors.is_empty() {
        Ok(installed)
    } else {
        Err(errors.join("; "))
    }
}

/// For installs made before Brick kept its record of installed folders (see
/// `install_owned_folders`): a folder an earlier release of the addon installed
/// and the current release no longer ships is removed, so it does not stay
/// loaded beside what replaced it. Only on a client whose install is the
/// current release, and only a
/// folder that is the addon's own: it carries the addon's prefix and its TOC
/// version names the addon, which the guild's packaging writes into every
/// folder it ships. Another author's addon with the same prefix never has that.
fn remove_dropped_folders(
    clients: &[WowClient],
    addon: &ExtraAddon,
    entry: &ManifestAddon,
) -> Vec<String> {
    let Some(prefix) = addon.folder_prefix else {
        return Vec::new();
    };
    let folders = &entry.artifact.folders;
    let mut removed = Vec::new();
    for client in clients {
        let addons_dir = addons_dir_for_client(client);
        if !folders
            .iter()
            .all(|folder| addon_toc_matches_version(&addons_dir, folder, &entry.version))
        {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&addons_dir) else {
            continue;
        };
        for dir in entries.flatten() {
            let Ok(name) = dir.file_name().into_string() else {
                continue;
            };
            let shipped = folders
                .iter()
                .any(|folder| folder.eq_ignore_ascii_case(&name));
            let own = name.starts_with(prefix)
                && dir.file_type().is_ok_and(|kind| kind.is_dir())
                && installed_version(&addons_dir, &name).is_some_and(|version| {
                    version.split_whitespace().any(|word| word == addon.name)
                });
            if shipped || !own {
                continue;
            }
            if std::fs::remove_dir_all(dir.path()).is_ok() {
                removed.push(format!("{name} on {}", client.path));
            }
        }
    }
    removed
}

/// A copy from another addon manager at the same version is left alone, so
/// Brick and that manager never take turns replacing each other's files.
fn needs_install(client: &WowClient, addon: &ExtraAddon, entry: &ManifestAddon) -> bool {
    let artifact = &entry.artifact;
    let supported = artifact.flavors.is_empty()
        || artifact.flavors.contains(&client.flavor)
        || artifact
            .additional_flavors
            .iter()
            .any(|flavor| flavor == client.flavor.as_str());
    let addons_dir = addons_dir_for_client(client);
    let current = if addon.toc_version {
        entry
            .artifact
            .folders
            .iter()
            .all(|folder| addon_toc_matches_version(&addons_dir, folder, &entry.version))
    } else {
        recorded_version(&addons_dir, addon.id).as_deref() == Some(entry.version.as_str())
            && entry
                .artifact
                .folders
                .iter()
                .all(|folder| addons_dir.join(folder).is_dir())
    };
    supported && !current
}

fn validate_entry(addon: &ExtraAddon, entry: &ManifestAddon) -> Result<(), String> {
    let version = entry.version.trim();
    if version.is_empty()
        || version != entry.version
        || version.len() > 64
        || !version.chars().all(|ch| {
            ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | '+' | ' ' | '(' | ')')
        })
    {
        return Err(format!("invalid version {:?}", entry.version));
    }
    validate_folders(addon, &entry.artifact.folders)?;
    match addon.source {
        Source::GitHubRelease { repo } => {
            if !entry.artifact.files.is_empty() {
                return Err("release entries cannot list source files".into());
            }
            if !is_sha256_hex(&entry.artifact.sha256) {
                return Err("invalid SHA-256 hash".into());
            }
            crate::download::validate_size(entry.artifact.size, PACKAGE_MAX_BYTES, "package")?;
            validate_release_url(&entry.artifact.url, repo)
        }
        Source::CurseForgeTag { project } => {
            if !entry.artifact.url.is_empty() {
                return Err("source entries cannot point at a package".into());
            }
            validate_source_files(addon.folder, project, &entry.version, &entry.artifact.files)
        }
        Source::Guild { .. } => {
            if !entry.artifact.url.is_empty() || !entry.artifact.files.is_empty() {
                return Err("guild builds come only from the Brick API".into());
            }
            if !is_sha256_hex(&entry.artifact.sha256) {
                return Err("invalid SHA-256 hash".into());
            }
            crate::download::validate_size(entry.artifact.size, PACKAGE_MAX_BYTES, "package")
        }
    }
}

/// The main folder must be present, and any other folder must carry the
/// addon's prefix, so a package can never replace another addon.
fn validate_folders(addon: &ExtraAddon, folders: &[String]) -> Result<(), String> {
    if !folders.iter().any(|folder| folder == addon.folder) {
        return Err(format!("manifest folders do not include {}", addon.folder));
    }
    let mut seen = std::collections::HashSet::new();
    for folder in folders {
        let allowed = folder == addon.folder
            || addon.folder_prefix.is_some_and(|prefix| {
                folder.len() > prefix.len()
                    && folder.starts_with(prefix)
                    && folder
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            });
        if !allowed || !seen.insert(folder) {
            return Err(format!(
                "manifest folder {folder} is not part of {}",
                addon.name
            ));
        }
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GuildStatus {
    build: Option<GuildBuild>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GuildBuild {
    version: String,
    sha256: String,
    size: u64,
    folders: Vec<String>,
}

/// Asks the Brick API for the guild's current build. `None` means the guild
/// has none, or nothing has been published yet.
fn fetch_guild_entry(addon: &ExtraAddon, path: &str) -> Result<Option<ManifestAddon>, String> {
    let Some(access) = crate::discord_auth::current_or_refreshed_access_token()? else {
        return Ok(None);
    };
    let response = http_client()?
        .get(access.endpoint(path)?)
        .bearer_auth(access.secret())
        .send()
        .map_err(|error| format!("request failed: {error}"))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let response = response
        .error_for_status()
        .map_err(|error| format!("request failed: {error}"))?;
    let bytes = crate::download::read_response(response, GUILD_STATUS_MAX_BYTES, "build status")?;
    access.check()?;
    guild_entry(addon, &bytes)
}

fn guild_entry(addon: &ExtraAddon, bytes: &[u8]) -> Result<Option<ManifestAddon>, String> {
    let status: GuildStatus =
        serde_json::from_slice(bytes).map_err(|error| format!("invalid build status: {error}"))?;
    Ok(status.build.map(|build| ManifestAddon {
        id: addon.id.to_string(),
        version: build.version,
        artifact: Artifact {
            url: String::new(),
            sha256: build.sha256.to_ascii_lowercase(),
            size: build.size,
            files: Vec::new(),
            folders: build.folders,
            flavors: GUILD_FLAVORS.to_vec(),
            additional_flavors: Vec::new(),
        },
    }))
}

fn download_guild_package(
    addon: &ExtraAddon,
    path: &str,
    entry: &ManifestAddon,
) -> Result<Vec<u8>, String> {
    let label = format!("{} package", addon.name);
    let access = crate::discord_auth::current_or_refreshed_access_token()?
        .ok_or("Please sign in with Discord.")?;
    let mut url = access.endpoint(&format!("{path}/package"))?;
    url.query_pairs_mut()
        .append_pair("sha256", &entry.artifact.sha256);
    let response = http_client()?
        .get(url)
        .bearer_auth(access.secret())
        .send()
        .map_err(|error| format!("Failed to download {}: {error}", label.to_lowercase()))?
        .error_for_status()
        .map_err(|error| format!("{label} request failed: {error}"))?;
    let package = crate::download::read_exact_response(
        response,
        entry.artifact.size,
        PACKAGE_MAX_BYTES,
        &label,
    )?;
    access.check()?;
    let actual = sha256_hex(&package);
    if actual != entry.artifact.sha256 {
        return Err(format!(
            "{label} SHA-256 mismatch: expected {}, got {actual}.",
            entry.artifact.sha256
        ));
    }
    Ok(package)
}

/// Every file must come from the pinned tag of the author's repository and
/// install inside the addon's own folder.
fn validate_source_files(
    folder: &str,
    project: &str,
    version: &str,
    files: &[SourceFile],
) -> Result<(), String> {
    if files.is_empty() || files.len() > SOURCE_MAX_FILES {
        return Err(format!("source must list 1 to {SOURCE_MAX_FILES} files"));
    }
    let toc = format!("{folder}/{folder}.toc");
    if !files.iter().any(|file| file.path == toc) {
        return Err(format!("source does not include {toc}"));
    }
    let base = Url::parse(&format!("{CURSEFORGE_REPOS}{project}/tags/{version}/"))
        .map_err(|error| format!("invalid source URL: {error}"))?;
    let folder_list = [folder.to_string()];
    let mut total = 0_u64;
    for file in files {
        validate_zip_path(Path::new(&file.path), &folder_list)?;
        let relative = file
            .path
            .strip_prefix(folder)
            .and_then(|rest| rest.strip_prefix('/'))
            .filter(|rest| !rest.is_empty())
            .ok_or_else(|| format!("source path {} is outside {folder}", file.path))?;
        let expected = base
            .join(relative)
            .map_err(|error| format!("invalid source path {}: {error}", file.path))?;
        let actual =
            Url::parse(&file.url).map_err(|error| format!("invalid source URL: {error}"))?;
        if actual != expected || actual.query().is_some() || actual.fragment().is_some() {
            return Err(format!(
                "source URL for {} is outside the pinned tag",
                file.path
            ));
        }
        if !is_sha256_hex(&file.sha256) {
            return Err(format!("invalid SHA-256 hash for {}", file.path));
        }
        if file.size > PACKAGE_MAX_BYTES {
            return Err(format!("{} is too large", file.path));
        }
        total += file.size;
    }
    if total > PACKAGE_MAX_BYTES {
        return Err("source files exceed the package size limit".into());
    }
    Ok(())
}

/// Downloads each pinned file and packs them into a zip so installation uses
/// the same staged, validated replacement as release packages. The version
/// token is filled in after each file's hash has been verified.
fn download_source_package(entry: &ManifestAddon) -> Result<Vec<u8>, String> {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for file in &entry.artifact.files {
        ensure_sync_allowed()?;
        let mut bytes = if file.size == 0 {
            if !is_empty_sha256(&file.sha256) {
                return Err(format!("{} SHA-256 mismatch.", file.path));
            }
            Vec::new()
        } else {
            download_verified(
                &file.url,
                file.size,
                &file.sha256,
                PACKAGE_MAX_BYTES,
                &file.path,
                false,
            )?
        };
        if is_text_source(&file.path) {
            bytes = replace_all(&bytes, VERSION_TOKEN, entry.version.as_bytes());
        }
        writer
            .start_file(file.path.as_str(), options)
            .and_then(|()| writer.write_all(&bytes).map_err(Into::into))
            .map_err(|error| format!("Failed to stage {}: {error}", file.path))?;
    }
    writer
        .finish()
        .map(Cursor::into_inner)
        .map_err(|error| format!("Failed to stage source files: {error}"))
}

fn is_empty_sha256(value: &str) -> bool {
    value.eq_ignore_ascii_case("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
}

fn is_text_source(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [".toc", ".lua", ".xml"]
        .iter()
        .any(|extension| lower.ends_with(extension))
}

fn replace_all(haystack: &[u8], needle: &[u8], replacement: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(haystack.len());
    let mut rest = haystack;
    while let Some(index) = rest
        .windows(needle.len())
        .position(|window| window == needle)
    {
        out.extend_from_slice(&rest[..index]);
        out.extend_from_slice(replacement);
        rest = &rest[index + needle.len()..];
    }
    out.extend_from_slice(rest);
    out
}

/// Only the author's own release downloads are accepted.
fn validate_release_url(value: &str, repo: &str) -> Result<(), String> {
    let url = Url::parse(value).map_err(|error| format!("invalid URL: {error}"))?;
    if url.scheme() != "https" || url.host_str() != Some("github.com") {
        return Err("package URL must be an https://github.com release asset".into());
    }
    let expected_prefix = format!("/{repo}/releases/download/");
    let path = url.path();
    let rest = path
        .strip_prefix(&expected_prefix)
        .ok_or_else(|| format!("package URL is outside {repo} releases"))?;
    let parts: Vec<_> = rest.split('/').collect();
    if parts.len() != 2
        || parts.iter().any(|part| part.is_empty() || *part == "..")
        || !parts[1].to_ascii_lowercase().ends_with(".zip")
    {
        return Err("package URL must point at a release zip".into());
    }
    Ok(())
}

/// Installed version per extra addon on the first client that has it, for the
/// settings panel.
pub fn installed_versions(clients: &[WowClient]) -> HashMap<String, String> {
    let mut versions = HashMap::new();
    for addon in CATALOG {
        for client in clients {
            let addons_dir = addons_dir_for_client(client);
            let version = if addon.toc_version {
                installed_version(&addons_dir, addon.folder)
            } else {
                recorded_version(&addons_dir, addon.id)
            };
            if let Some(version) = version {
                versions.insert(addon.id.to_string(), version);
                break;
            }
        }
    }
    versions
}

fn installed_version(addons_dir: &std::path::Path, folder: &str) -> Option<String> {
    let contents =
        std::fs::read_to_string(addons_dir.join(folder).join(format!("{folder}.toc"))).ok()?;
    contents
        .trim_start_matches('\u{feff}')
        .lines()
        .find_map(|line| {
            let (key, value) = line.trim().strip_prefix("##")?.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case("Version")
                .then(|| value.trim().to_string())
        })
        .filter(|version| !version.is_empty() && !version.starts_with('@'))
}

#[cfg(test)]
mod tests {
    use super::super::{install_folders, install_owned_folders};
    use super::*;
    use std::{fs, io::Write, path::PathBuf};
    use zip::{write::SimpleFileOptions, ZipWriter};

    fn bugsack() -> &'static ExtraAddon {
        find("bugsack").unwrap()
    }

    fn entry(url: &str, folders: &[&str]) -> ManifestAddon {
        ManifestAddon {
            id: "bugsack".into(),
            version: "v12.1.9".into(),
            artifact: Artifact {
                url: url.into(),
                sha256: "a".repeat(64),
                size: 71193,
                files: vec![],
                folders: folders.iter().map(|folder| folder.to_string()).collect(),
                flavors: vec![],
                additional_flavors: vec![],
            },
        }
    }

    const BUGSACK_URL: &str =
        "https://github.com/funkydude/BugSack/releases/download/v12.1.9/BugSack-v12.1.9.zip";

    #[test]
    fn accepts_only_the_authors_release_zip_for_its_own_folder() {
        assert!(validate_entry(bugsack(), &entry(BUGSACK_URL, &["BugSack"])).is_ok());

        for url in [
            "http://github.com/funkydude/BugSack/releases/download/v12.1.9/BugSack-v12.1.9.zip",
            "https://evil.example/funkydude/BugSack/releases/download/v12.1.9/BugSack.zip",
            "https://github.com/someone/BugSack/releases/download/v12.1.9/BugSack.zip",
            "https://github.com/funkydude/BugSack/archive/refs/tags/v12.1.9.zip",
            "https://github.com/funkydude/BugSack/releases/download/v12.1.9/release.json",
            "https://github.com/IsogiE/Brick-Releases/releases/download/addon-feed-v3/BugSack.zip",
        ] {
            assert!(
                validate_entry(bugsack(), &entry(url, &["BugSack"])).is_err(),
                "{url}"
            );
        }
        for folders in [
            &["AdvanceRaidTools"][..],
            &["BugSack", "!BugGrabber"][..],
            &[][..],
        ] {
            assert!(validate_entry(bugsack(), &entry(BUGSACK_URL, folders)).is_err());
        }

        let mut bad = entry(BUGSACK_URL, &["BugSack"]);
        bad.version = "v1/../../x".into();
        assert!(validate_entry(bugsack(), &bad).is_err());
        let mut bad = entry(BUGSACK_URL, &["BugSack"]);
        bad.artifact.size = PACKAGE_MAX_BYTES + 1;
        assert!(validate_entry(bugsack(), &bad).is_err());
    }

    fn grabber_entry(files: Vec<SourceFile>) -> ManifestAddon {
        ManifestAddon {
            id: "buggrabber".into(),
            version: "v12.1.1".into(),
            artifact: Artifact {
                url: String::new(),
                sha256: String::new(),
                size: 0,
                files,
                folders: vec!["!BugGrabber".into()],
                flavors: vec![],
                additional_flavors: vec![],
            },
        }
    }

    fn source_file(path: &str, url: &str) -> SourceFile {
        SourceFile {
            path: path.into(),
            url: url.into(),
            sha256: "b".repeat(64),
            size: 10,
        }
    }

    const TAG: &str = "https://repos.curseforge.com/wow/bug-grabber/tags/v12.1.1/";

    #[test]
    fn source_files_must_come_from_the_pinned_tag_and_stay_in_the_folder() {
        let grabber = find("buggrabber").unwrap();
        let good = || {
            vec![
                source_file(
                    "!BugGrabber/!BugGrabber.toc",
                    &format!("{TAG}!BugGrabber.toc"),
                ),
                source_file(
                    "!BugGrabber/BugGrabber.lua",
                    &format!("{TAG}BugGrabber.lua"),
                ),
            ]
        };
        assert!(validate_entry(grabber, &grabber_entry(good())).is_ok());

        let bad_files = [
            (
                "!BugGrabber/BugGrabber.lua",
                "https://repos.curseforge.com/wow/bug-grabber/trunk/BugGrabber.lua",
            ),
            (
                "!BugGrabber/BugGrabber.lua",
                "https://repos.curseforge.com/wow/bug-grabber/tags/v12.1.0/BugGrabber.lua",
            ),
            (
                "!BugGrabber/BugGrabber.lua",
                "https://repos.curseforge.com/wow/other/tags/v12.1.1/BugGrabber.lua",
            ),
            (
                "!BugGrabber/BugGrabber.lua",
                "http://repos.curseforge.com/wow/bug-grabber/tags/v12.1.1/BugGrabber.lua",
            ),
            (
                "!BugGrabber/BugGrabber.lua",
                "https://evil.example/wow/bug-grabber/tags/v12.1.1/BugGrabber.lua",
            ),
            (
                "!BugGrabber/BugGrabber.lua",
                "https://repos.curseforge.com/wow/bug-grabber/tags/v12.1.1/Other.lua",
            ),
            (
                "!BugGrabber/BugGrabber.lua",
                "https://repos.curseforge.com/wow/bug-grabber/tags/v12.1.1/BugGrabber.lua?p=1",
            ),
            (
                "AdvanceRaidTools/x.lua",
                "https://repos.curseforge.com/wow/bug-grabber/tags/v12.1.1/x.lua",
            ),
            (
                "!BugGrabber/../x.lua",
                "https://repos.curseforge.com/wow/bug-grabber/tags/v12.1.1/../x.lua",
            ),
            (
                "!BugGrabber",
                "https://repos.curseforge.com/wow/bug-grabber/tags/v12.1.1/",
            ),
        ];
        for (path, url) in bad_files {
            let mut files = good();
            files.push(source_file(path, url));
            assert!(
                validate_entry(grabber, &grabber_entry(files)).is_err(),
                "{path} {url}"
            );
        }

        assert!(validate_entry(grabber, &grabber_entry(good()[1..].to_vec())).is_err());
        let mut with_zip = grabber_entry(good());
        with_zip.artifact.url = BUGSACK_URL.into();
        assert!(validate_entry(grabber, &with_zip).is_err());
        let mut oversized = good();
        oversized[1].size = PACKAGE_MAX_BYTES;
        assert!(validate_entry(grabber, &grabber_entry(oversized)).is_err());
        // A release entry cannot smuggle in loose files either.
        let mut mixed = entry(BUGSACK_URL, &["BugSack"]);
        mixed.artifact.files = good();
        assert!(validate_entry(bugsack(), &mixed).is_err());
    }

    #[test]
    fn every_group_has_addons_and_advancewigs_is_not_a_troubleshooting_addon() {
        for group in Group::ALL {
            assert!(CATALOG.iter().any(|addon| addon.group == group));
        }
        assert_eq!(find("advancewigs").unwrap().group, Group::BossMods);
        assert_eq!(find("weakauras-sharedmedia").unwrap().group, Group::Media);
        assert_eq!(find("art-media").unwrap().group, Group::Media);
        assert!(find("bigwigs").is_none());
        for id in ["buggrabber", "bugsack", "addon-profiler"] {
            assert_eq!(find(id).unwrap().group, Group::Troubleshooting);
        }
    }

    fn advancewigs(body: &str) -> Result<Option<ManifestAddon>, String> {
        guild_entry(find("advancewigs").unwrap(), body.as_bytes())
    }

    const ADVANCEWIGS_BUILD: &str = r#"{"build":{"version":"v427.8 AdvanceWigs 2 (3355cf8)","release":2,"sha256":"ABABABABABABABABABABABABABABABABABABABABABABABABABABABABABABABAB","size":4096,"folders":["BigWigs","BigWigs_Core","BigWigs_VenomousAbyss"]}}"#;

    #[test]
    fn advancewigs_comes_only_from_the_guild_api_and_its_own_folders() {
        let addon = find("advancewigs").unwrap();
        assert!(advancewigs(r#"{"build":null}"#).unwrap().is_none());
        assert!(advancewigs(r#"{"build":null,"url":"https://x"}"#).is_err());
        let build = advancewigs(ADVANCEWIGS_BUILD).unwrap().unwrap();
        assert_eq!(build.artifact.sha256, "ab".repeat(32));
        assert!(build.artifact.flavors.contains(&Flavor::Retail));
        assert!(!build.artifact.flavors.contains(&Flavor::ClassicEra));
        assert!(validate_entry(addon, &build).is_ok());

        let mut with_url = build.clone();
        with_url.artifact.url =
            "https://github.com/BigWigsMods/BigWigs/releases/download/v427.8/BigWigs-v427.8.zip"
                .into();
        assert!(validate_entry(addon, &with_url).is_err());
        let mut bad_hash = build.clone();
        bad_hash.artifact.sha256 = "zz".repeat(32);
        assert!(validate_entry(addon, &bad_hash).is_err());
        let mut too_big = build.clone();
        too_big.artifact.size = PACKAGE_MAX_BYTES + 1;
        assert!(validate_entry(addon, &too_big).is_err());
        for version in ["", " v1", "v1;x", "v1/../x", &"v".repeat(65)] {
            let mut bad = build.clone();
            bad.version = version.into();
            assert!(validate_entry(addon, &bad).is_err(), "{version:?}");
        }
        for folders in [
            &["BigWigs_Core"][..],
            &["BigWigs", "BigWigs_"][..],
            &["BigWigs", "LittleWigs"][..],
            &["BigWigs", "AdvanceRaidTools"][..],
            &["BigWigs", "BigWigs_Core", "BigWigs_Core"][..],
            &["BigWigs", "BigWigs_../x"][..],
        ] {
            let mut bad = build.clone();
            bad.artifact.folders = folders.iter().map(|folder| folder.to_string()).collect();
            assert!(validate_entry(addon, &bad).is_err(), "{folders:?}");
        }
        // Other addons stay limited to their single folder.
        assert!(validate_entry(bugsack(), &entry(BUGSACK_URL, &["BugSack", "BugSack_x"])).is_err());
    }

    #[test]
    fn version_token_is_filled_only_in_text_sources() {
        assert_eq!(
            replace_all(
                b"## Version: @project-version@\n@project-version@",
                VERSION_TOKEN,
                b"v1"
            ),
            b"## Version: v1\nv1"
        );
        assert_eq!(replace_all(b"none", VERSION_TOKEN, b"v1"), b"none");
        assert!(is_text_source("!BugGrabber/!BugGrabber.toc"));
        assert!(is_text_source("!BugGrabber/BugGrabber.lua"));
        assert!(!is_text_source("!BugGrabber/icon.tga"));
    }

    #[test]
    fn extras_are_on_by_default_and_turning_one_on_restores_its_dependencies() {
        let mut settings = Settings::default();
        let legacy: Settings =
            serde_json::from_str(r#"{"schema":1,"startupEnabled":true,"clients":[]}"#).unwrap();
        for addon in CATALOG {
            let expected = addon.id != "advancewigs";
            assert_eq!(is_enabled(&settings, addon.id), expected, "{}", addon.id);
            assert_eq!(is_enabled(&legacy, addon.id), expected, "{}", addon.id);
        }
        set_enabled(
            &mut settings.extra_addons,
            find("advancewigs").unwrap(),
            true,
        );
        assert!(is_enabled(&settings, "advancewigs"));

        let choices = &mut settings.extra_addons;
        choices.insert("retired-addon".into(), true);
        set_enabled(choices, find("buggrabber").unwrap(), false);
        set_enabled(choices, bugsack(), false);
        assert!(!is_enabled(&settings, "buggrabber"));
        assert!(!is_enabled(&settings, "bugsack"));
        assert!(!settings.extra_addons.contains_key("retired-addon"));
        set_enabled(&mut settings.extra_addons, bugsack(), true);
        assert!(is_enabled(&settings, "buggrabber"));
        assert!(is_enabled(&settings, "bugsack"));
    }

    #[test]
    fn art_media_is_part_of_art_and_cannot_be_turned_off() {
        let mut settings = Settings::default();
        let media = find("art-media").unwrap();
        assert!(media.always);
        assert!(CATALOG
            .iter()
            .filter(|addon| addon.always)
            .all(|addon| addon.id == "art-media"));
        set_enabled(&mut settings.extra_addons, media, false);
        assert!(is_enabled(&settings, "art-media"));
    }

    #[test]
    fn a_bigwigs_choice_carries_over_to_advancewigs() {
        for choice in [true, false] {
            let mut settings = Settings::default();
            settings.extra_addons.insert("bigwigs".into(), choice);
            assert_eq!(is_enabled(&settings, "advancewigs"), choice);
            set_enabled(&mut settings.extra_addons, bugsack(), false);
            assert!(!settings.extra_addons.contains_key("bigwigs"));
            assert_eq!(is_enabled(&settings, "advancewigs"), choice);
        }
        let mut settings = Settings::default();
        settings.extra_addons.insert("bigwigs".into(), true);
        settings.extra_addons.insert("advancewigs".into(), false);
        assert!(!is_enabled(&settings, "advancewigs"));
    }

    #[test]
    fn manifest_kind_keeps_the_art_feed_and_extras_feed_apart() {
        let art = br#"{"schema":1,"packageId":"AdvanceRaidTools","version":"v1","commit":"c","builtAt":"t","artifact":{"url":"u","sha256":"s","size":1,"folders":[]}}"#;
        assert!(serde_json::from_slice::<Manifest>(art).is_err());
        let extras = br#"{"schema":1,"kind":"brick-extra-addons","addons":[]}"#;
        assert!(serde_json::from_slice::<super::super::AddonManifest>(extras).is_err());
    }

    fn client(root: &std::path::Path) -> WowClient {
        super::super::client_from_flavor_dir(&super::super::FLAVOR_INFOS[0], root)
    }

    fn write_toc(addons: &std::path::Path, folder: &str, version: &str) {
        fs::create_dir_all(addons.join(folder)).unwrap();
        fs::write(
            addons.join(folder).join(format!("{folder}.toc")),
            format!("## Interface: 120105\n## Version: {version}\n"),
        )
        .unwrap();
    }

    #[test]
    fn same_version_from_another_manager_is_left_alone() {
        let root = std::env::temp_dir().join(format!("brick-extras-{}", uuid::Uuid::new_v4()));
        let _cleanup = super::super::StagingCleanup(&root);
        let retail = root.join("_retail_");
        let client = client(&retail);
        let addons = addons_dir_for_client(&client);
        let entry = entry(BUGSACK_URL, &["BugSack"]);

        assert!(needs_install(&client, bugsack(), &entry));
        write_toc(&addons, "BugSack", "v12.1.8");
        assert!(needs_install(&client, bugsack(), &entry));
        assert_eq!(
            installed_versions(std::slice::from_ref(&client)).get("bugsack"),
            Some(&"v12.1.8".to_string())
        );
        write_toc(&addons, "BugSack", "v12.1.9");
        assert!(!needs_install(&client, bugsack(), &entry));

        let mut classic_only = entry;
        classic_only.artifact.flavors = vec![Flavor::ClassicEra];
        write_toc(&addons, "BugSack", "v12.1.8");
        assert!(!needs_install(&client, bugsack(), &classic_only));

        let mut forever = client.clone();
        forever.flavor = Flavor::Forever;
        let mut entry = classic_only;
        entry.artifact.flavors = vec![Flavor::Retail, Flavor::Classic];
        assert!(!needs_install(&forever, bugsack(), &entry));
        entry.artifact.additional_flavors = vec!["forever".into()];
        assert!(needs_install(&forever, bugsack(), &entry));
    }

    #[test]
    fn installs_a_release_zip_without_touching_other_addons() {
        let root = std::env::temp_dir().join(format!("brick-extras-{}", uuid::Uuid::new_v4()));
        let _cleanup = super::super::StagingCleanup(&root);
        let client = client(&root.join("_retail_"));
        let addons: PathBuf = addons_dir_for_client(&client);
        write_toc(&addons, "AdvanceRaidTools", "v1.7.11");
        write_toc(&addons, "!!AddonProfiler", "v1.4.37");
        fs::write(addons.join("!!AddonProfiler").join("stale.lua"), "old").unwrap();

        let mut writer = ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = SimpleFileOptions::default();
        writer
            .start_file("!!AddonProfiler/!!AddonProfiler.toc", options)
            .unwrap();
        writer
            .write_all(b"## Title: AddonProfiler\n## Version: v1.4.38\n")
            .unwrap();
        writer
            .start_file("!!AddonProfiler/AddonProfiler.lua", options)
            .unwrap();
        writer.write_all(b"-- profiler").unwrap();
        let zip = writer.finish().unwrap().into_inner();

        install_folders(&addons, "v1.4.38", &["!!AddonProfiler".to_string()], &zip).unwrap();
        assert!(addon_toc_matches_version(
            &addons,
            "!!AddonProfiler",
            "v1.4.38"
        ));
        assert!(!addons.join("!!AddonProfiler").join("stale.lua").exists());
        assert!(addon_toc_matches_version(
            &addons,
            "AdvanceRaidTools",
            "v1.7.11"
        ));

        // A zip that smuggles in another folder is rejected before any change.
        let mut writer = ZipWriter::new(std::io::Cursor::new(Vec::new()));
        writer
            .start_file("AdvanceRaidTools/AdvanceRaidTools.toc", options)
            .unwrap();
        writer.write_all(b"## Version: evil\n").unwrap();
        let zip = writer.finish().unwrap().into_inner();
        assert!(
            install_folders(&addons, "v1.4.39", &["!!AddonProfiler".to_string()], &zip).is_err()
        );
        assert!(addon_toc_matches_version(
            &addons,
            "AdvanceRaidTools",
            "v1.7.11"
        ));
        assert!(addon_toc_matches_version(
            &addons,
            "!!AddonProfiler",
            "v1.4.38"
        ));
    }

    fn zip_of(folders: &[&str], version: &str) -> Vec<u8> {
        let mut writer = ZipWriter::new(std::io::Cursor::new(Vec::new()));
        for folder in folders {
            writer
                .start_file(
                    format!("{folder}/{folder}.toc"),
                    SimpleFileOptions::default(),
                )
                .unwrap();
            writer
                .write_all(format!("## Version: {version}\n").as_bytes())
                .unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    // WeakAuras SharedMedia's TOC has no `## Version` line: Brick installs it
    // anyway and knows the release from its own record.
    #[test]
    fn an_addon_without_a_toc_version_is_tracked_by_brick_s_record() {
        let root = std::env::temp_dir().join(format!("brick-extras-{}", uuid::Uuid::new_v4()));
        let _cleanup = super::super::StagingCleanup(&root);
        let client = client(&root.join("_retail_"));
        let addons = addons_dir_for_client(&client);
        let media = find("weakauras-sharedmedia").unwrap();
        assert!(!media.toc_version);
        let folder = "WeakAuras_SharedMedia";
        let url = concat!(
            "https://github.com/WeakAuras/WeakAuras_SharedMedia/releases/download/",
            "1.0.3/WeakAuras_SharedMedia-1.0.3.zip"
        );
        let mut entry = entry(url, &[folder]);
        entry.version = "1.0.3".into();
        assert!(validate_entry(media, &entry).is_ok());

        let mut writer = ZipWriter::new(std::io::Cursor::new(Vec::new()));
        writer
            .start_file(
                format!("{folder}/{folder}.toc"),
                SimpleFileOptions::default(),
            )
            .unwrap();
        writer
            .write_all(b"## Interface: 120105\n## Title: WeakAuras SharedMedia\n")
            .unwrap();
        let zip = writer.finish().unwrap().into_inner();

        // a copy from another manager has no record, so Brick installs once
        fs::create_dir_all(addons.join(folder)).unwrap();
        assert!(needs_install(&client, media, &entry));
        assert_eq!(
            installed_versions(std::slice::from_ref(&client)).get(media.id),
            None
        );
        // a TOC-checked addon would refuse this package
        assert!(install_folders(&addons, "1.0.3", &[folder.to_string()], &zip).is_err());
        install_owned_folders_with(
            media.id,
            &addons,
            "1.0.3",
            &[folder.to_string()],
            &zip,
            false,
        )
        .unwrap();
        assert!(addons.join(folder).join(format!("{folder}.toc")).is_file());
        assert!(!needs_install(&client, media, &entry));
        assert_eq!(
            installed_versions(std::slice::from_ref(&client)).get(media.id),
            Some(&"1.0.3".to_string())
        );

        // a new release, or the folder deleted by hand, installs again
        entry.version = "1.0.4".into();
        assert!(needs_install(&client, media, &entry));
        entry.version = "1.0.3".into();
        fs::remove_dir_all(addons.join(folder)).unwrap();
        assert!(needs_install(&client, media, &entry));
    }

    // Any addon: a folder Brick installed for it and the next release no longer
    // lists is removed; folders Brick did not install for it stay.
    #[test]
    fn the_next_install_removes_folders_the_release_dropped() {
        let root = std::env::temp_dir().join(format!("brick-extras-{}", uuid::Uuid::new_v4()));
        let _cleanup = super::super::StagingCleanup(&root);
        let client = client(&root.join("_retail_"));
        let addons: PathBuf = addons_dir_for_client(&client);
        let list = |folders: &[&str]| folders.iter().map(|f| f.to_string()).collect::<Vec<_>>();
        write_toc(&addons, "Tool_Other", "v9");

        let first = ["Tool", "Tool_Media", "Tool_Old", "Tool_Swapped"];
        install_owned_folders("tool", &addons, "v1", &list(&first), &zip_of(&first, "v1")).unwrap();
        let other = ["Thing", "Thing_Extra"];
        install_owned_folders("thing", &addons, "v5", &list(&other), &zip_of(&other, "v5"))
            .unwrap();
        assert!(addons.join("Tool_Old").is_dir());
        // something else has replaced this one since Brick installed it
        write_toc(&addons, "Tool_Swapped", "someone-elses");

        let second = ["Tool", "Tool_Media"];
        install_owned_folders(
            "tool",
            &addons,
            "v2",
            &list(&second),
            &zip_of(&second, "v2"),
        )
        .unwrap();
        assert!(!addons.join("Tool_Old").exists());
        for folder in [
            "Tool",
            "Tool_Media",
            "Tool_Swapped",
            "Tool_Other",
            "Thing",
            "Thing_Extra",
        ] {
            assert!(addons.join(folder).is_dir(), "{folder}");
        }
        assert!(addon_toc_matches_version(&addons, "Tool", "v2"));
        assert!(addon_toc_matches_version(&addons, "Thing_Extra", "v5"));
    }

    // Folder names and versions as seen on a PTR client on 4 Dec 2026: release
    // 30 dropped the two packs that release 29 still shipped.
    #[test]
    fn folders_a_release_dropped_are_removed_and_nothing_else() {
        let root = std::env::temp_dir().join(format!("brick-extras-{}", uuid::Uuid::new_v4()));
        let _cleanup = super::super::StagingCleanup(&root);
        let client = client(&root.join("_retail_"));
        let addons: PathBuf = addons_dir_for_client(&client);
        let addon = find("advancewigs").unwrap();
        let now = "v429.1 AdvanceWigs 30 (3378891)";
        let before = "v429.1 AdvanceWigs 29 (2475502)";
        let shipped = [
            "BigWigs",
            "BigWigs_Core",
            "BigWigs_TheVenomousAbyss",
            "BigWigs_Worldcore",
        ];
        for folder in shipped {
            write_toc(&addons, folder, now);
        }
        write_toc(&addons, "BigWigs_VenomousAbyss", before);
        write_toc(&addons, "BigWigs_UnbindingofKithix", before);
        // someone else's plugin, a pack from BigWigs' own release, and another addon
        write_toc(&addons, "BigWigs_Voice", "v12.0.5");
        write_toc(&addons, "BigWigs_Nerubar", "v429.1");
        write_toc(&addons, "AdvanceRaidTools", "v1.9.8");
        let entry = entry("https://x", &shipped);
        let entry = ManifestAddon {
            version: now.into(),
            ..entry
        };

        let removed = remove_dropped_folders(std::slice::from_ref(&client), addon, &entry);
        assert_eq!(removed.len(), 2);
        assert!(!addons.join("BigWigs_VenomousAbyss").exists());
        assert!(!addons.join("BigWigs_UnbindingofKithix").exists());
        for folder in
            shipped
                .iter()
                .chain(&["BigWigs_Voice", "BigWigs_Nerubar", "AdvanceRaidTools"])
        {
            assert!(addons.join(folder).is_dir(), "{folder}");
        }
        assert!(remove_dropped_folders(std::slice::from_ref(&client), addon, &entry).is_empty());

        // A client that is not on the current release yet is left as it is.
        write_toc(&addons, "BigWigs_VenomousAbyss", before);
        write_toc(&addons, "BigWigs_Core", before);
        assert!(remove_dropped_folders(std::slice::from_ref(&client), addon, &entry).is_empty());
        assert!(addons.join("BigWigs_VenomousAbyss").is_dir());

        // An addon without a folder prefix never removes anything.
        assert!(
            remove_dropped_folders(std::slice::from_ref(&client), bugsack(), &entry).is_empty()
        );
    }
}
