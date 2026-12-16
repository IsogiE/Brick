//! Other guilds' progress pulls (from Raider.IO, via Brick Server) and the
//! guild's notes on them. Videos are the guilds' public Twitch past broadcasts
//! and YouTube live archives.

use crate::boss_timeline::BossNotes;
use crate::streams::{self, Error};
use reqwest::Method;
use serde_json::{json, Value};

/// Brick Server plays a tracked guild's broadcast as this reserved member.
pub const PLAYER_MEMBER: &str = "0";
pub const HEROIC: u64 = 4;
pub const MYTHIC: u64 = 5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Guild {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tier {
    pub slug: String,
    pub name: String,
}

/// Parts of the view officers can switch off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Show {
    pub progress: bool,
    pub duration: bool,
    pub deaths: bool,
    pub time: bool,
    pub notes: bool,
    pub nights: bool,
}

impl Default for Show {
    fn default() -> Self {
        Self {
            progress: true,
            duration: true,
            deaths: true,
            time: true,
            notes: true,
            nights: true,
        }
    }
}

impl Show {
    /// Each switch with its label in the setup panel, in panel order.
    pub fn switches(&mut self) -> [(&'static str, &mut bool); 6] {
        [
            ("Boss health and phase", &mut self.progress),
            ("Pull length", &mut self.duration),
            ("Deaths", &mut self.deaths),
            ("Pull time", &mut self.time),
            ("Notes", &mut self.notes),
            ("Raid nights", &mut self.nights),
        ]
    }

    fn parse(value: &Value) -> Self {
        let mut show = Self::default();
        let read = |key: &str, default: bool| value[key].as_bool().unwrap_or(default);
        show.progress = read("progress", show.progress);
        show.duration = read("duration", show.duration);
        show.deaths = read("deaths", show.deaths);
        show.time = read("time", show.time);
        show.notes = read("notes", show.notes);
        show.nights = read("nights", show.nights);
        show
    }

    fn to_json(self) -> Value {
        json!({
            "progress": self.progress, "duration": self.duration, "deaths": self.deaths,
            "time": self.time, "notes": self.notes, "nights": self.nights,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Overview {
    pub guilds: Vec<Guild>,
    pub tiers: Vec<Tier>,
    pub show: Show,
    pub can_edit: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Twitch,
    Youtube,
}

impl Provider {
    fn parse(value: &Value) -> Option<Self> {
        match value.as_str()? {
            "twitch" => Some(Self::Twitch),
            "youtube" => Some(Self::Youtube),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Twitch => "twitch",
            Self::Youtube => "youtube",
        }
    }

    fn valid_id(self, id: &str) -> bool {
        match self {
            Self::Twitch => {
                !id.is_empty() && id.len() <= 30 && id.bytes().all(|b| b.is_ascii_digit())
            }
            Self::Youtube => {
                id.len() == 11
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Video {
    /// The point of view, e.g. "Guild stream" or a raider's own stream.
    pub pov: String,
    pub provider: Provider,
    pub id: String,
    /// Where the pull starts in the broadcast.
    pub seconds: u64,
}

impl Video {
    /// Names the broadcast itself, whatever pull it is opened at.
    pub fn key(&self) -> String {
        format!("{}/{}", self.provider.name(), self.id)
    }

    /// Whether `key` names this broadcast, without writing its key out.
    pub fn is(&self, key: &str) -> bool {
        key.strip_prefix(self.provider.name())
            .and_then(|rest| rest.strip_prefix('/'))
            == Some(self.id.as_str())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pull {
    pub id: u64,
    pub start_ms: i64,
    pub end_ms: i64,
    pub kill: bool,
    pub deaths: Option<u32>,
    /// Boss health left, 0 to 100.
    pub percent: Option<f64>,
    pub phase: Option<String>,
    /// One broadcast per POV that recorded the pull.
    pub videos: Vec<Video>,
}

impl Pull {
    pub fn duration_seconds(&self) -> i64 {
        (self.end_ms - self.start_ms).max(0) / 1000
    }

    /// "25.73% P3", "Kill", or the phase alone.
    pub fn progress(&self) -> String {
        if self.kill {
            return "Kill".into();
        }
        match (self.percent, self.phase.as_deref()) {
            (Some(percent), Some(phase)) => format!("{} {phase}", format_percent(percent)),
            (Some(percent), None) => format_percent(percent),
            (None, Some(phase)) => phase.to_owned(),
            (None, None) => "–".into(),
        }
    }
}

fn format_percent(percent: f64) -> String {
    let text = format!("{percent:.2}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    format!("{text}%")
}

#[derive(Clone, Debug, PartialEq)]
pub struct Boss {
    pub encounter: u64,
    pub name: String,
    /// Progression pulls, oldest first, ending with the first kill.
    pub pulls: Vec<Pull>,
}

impl Boss {
    pub fn killed(&self) -> Option<&Pull> {
        self.pulls.last().filter(|pull| pull.kill)
    }

    /// The lowest boss health reached, as an index into `pulls`.
    pub fn best(&self) -> Option<usize> {
        if let Some(kill) = self.pulls.iter().position(|pull| pull.kill) {
            return Some(kill);
        }
        self.pulls
            .iter()
            .enumerate()
            .filter_map(|(index, pull)| pull.percent.map(|percent| (index, percent)))
            .min_by(|a, b| a.1.total_cmp(&b.1).then(b.0.cmp(&a.0)))
            .map(|(index, _)| index)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Pulls {
    pub guild: String,
    pub raid: String,
    pub difficulty: u64,
    pub bosses: Vec<Boss>,
    /// Every stream in the officers' order, with the role they gave it.
    pub povs: Vec<(String, Option<StreamRole>)>,
}

/// Streams a guild can hold; the server keeps the same limit.
pub const MAX_POVS: usize = 50;
/// The setup's shape this Brick sends. Older Brick kept 16 streams and no
/// roles, so the server refuses their saves rather than lose the rest.
const SETUP_FORMAT: u64 = 2;

/// What officers call a stream: the guild's own stream, or a player's
/// role. Streams are listed in this order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StreamRole {
    Guild,
    Tank,
    Healer,
    Dps,
}

impl StreamRole {
    pub const ALL: [Self; 4] = [Self::Guild, Self::Tank, Self::Healer, Self::Dps];

    pub fn label(self) -> &'static str {
        match self {
            Self::Guild => "Guild",
            Self::Tank => "Tank",
            Self::Healer => "Healer",
            Self::Dps => "DPS",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Guild => "guild",
            Self::Tank => "tank",
            Self::Healer => "healer",
            Self::Dps => "dps",
        }
    }
}

fn parse_role(value: &Value) -> Option<StreamRole> {
    let name = value.as_str()?;
    StreamRole::ALL.into_iter().find(|role| role.name() == name)
}

fn role_name(role: StreamRole) -> &'static str {
    role.name()
}

fn text(value: &Value, max: usize) -> Option<String> {
    let text = value.as_str()?;
    (!text.is_empty() && text.chars().count() <= max && !text.chars().any(char::is_control))
        .then(|| text.to_owned())
}

fn slug(value: &Value) -> Option<String> {
    text(value, 64).filter(|slug| {
        slug.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

pub fn parse_overview(body: &Value) -> Option<Overview> {
    let guilds = body["guilds"]
        .as_array()?
        .iter()
        .take(32)
        .map(|guild| {
            Some(Guild {
                id: slug(&guild["id"])?,
                name: text(&guild["name"], 64)?,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let tiers = body["tiers"]
        .as_array()?
        .iter()
        .take(64)
        .map(|tier| {
            Some(Tier {
                slug: slug(&tier["slug"])?,
                name: text(&tier["name"], 80)?,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Overview {
        guilds,
        tiers,
        show: Show::parse(&body["show"]),
        can_edit: body["canEdit"].as_bool().unwrap_or(false),
    })
}

fn parse_pull(value: &Value) -> Option<Pull> {
    let start_ms = value["startMs"].as_i64().filter(|ms| *ms > 0)?;
    let end_ms = value["endMs"].as_i64().filter(|ms| *ms >= start_ms)?;
    let videos = value["videos"]
        .as_array()?
        .iter()
        .take(MAX_POVS)
        .map(|video| {
            let provider = Provider::parse(&video["provider"])?;
            Some(Video {
                pov: text(&video["pov"], 40)?,
                provider,
                id: text(&video["id"], 30).filter(|id| provider.valid_id(id))?,
                seconds: video["seconds"].as_u64().filter(|s| *s <= 7 * 86_400)?,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Pull {
        id: value["id"].as_u64()?,
        start_ms,
        end_ms,
        kill: value["kill"].as_bool()?,
        deaths: value["deaths"].as_u64().and_then(|d| u32::try_from(d).ok()),
        percent: value["percent"]
            .as_f64()
            .filter(|p| (0.0..=100.0).contains(p)),
        phase: text(&value["phase"], 24),
        videos,
    })
}

/// The server's answer, with each boss cut at its first kill.
pub fn parse_pulls(body: &Value) -> Option<Pulls> {
    let bosses = body["bosses"]
        .as_array()?
        .iter()
        .take(64)
        .map(|boss| {
            let mut pulls = boss["pulls"]
                .as_array()?
                .iter()
                .take(20_000)
                .map(parse_pull)
                .collect::<Option<Vec<_>>>()?;
            pulls.sort_by_key(|pull| (pull.start_ms, pull.id));
            if let Some(kill) = pulls.iter().position(|pull| pull.kill) {
                pulls.truncate(kill + 1);
            }
            Some(Boss {
                encounter: boss["encounter"].as_u64().filter(|e| *e > 0)?,
                name: text(&boss["name"], 80)?,
                pulls,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Pulls {
        guild: slug(&body["guild"])?,
        raid: slug(&body["raid"])?,
        difficulty: body["difficulty"].as_u64()?,
        bosses,
        povs: body["povs"]
            .as_array()
            .into_iter()
            .flatten()
            .take(MAX_POVS)
            .filter_map(|pov| Some((text(&pov["name"], 40)?, parse_role(&pov["role"]))))
            .collect(),
    })
}

/// A broadcast channel set of one point of view. Empty means none.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pov {
    pub name: String,
    pub twitch: String,
    pub youtube: String,
    /// Shown as an icon before the stream's name.
    pub role: Option<StreamRole>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SetupGuild {
    pub id: String,
    pub name: String,
    pub region: String,
    pub realm: String,
    /// The guild's name as Raider.IO knows it.
    pub guild: String,
    pub visible: bool,
    pub povs: Vec<Pov>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SetupTier {
    pub slug: String,
    pub name: String,
    pub hidden: bool,
}

/// What officers edit: tracked guilds and their POVs, hidden tiers, and the view's switches.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Setup {
    pub revision: u64,
    pub show: Show,
    pub guilds: Vec<SetupGuild>,
    /// Every opened raid; hidden ones stay out of the tier list.
    pub tiers: Vec<SetupTier>,
    /// Kept as the server sent it; tiers of a new expansion appear on their own.
    expansions: Value,
    /// Hidden raids that are not in `tiers` (yet), kept as they were.
    other_hidden: Vec<String>,
}

pub const REGIONS: [&str; 5] = ["us", "eu", "kr", "tw", "cn"];

fn plain(value: &Value, max: usize) -> String {
    text(value, max).unwrap_or_default()
}

pub fn parse_setup(body: &Value) -> Option<Setup> {
    let setup = &body["setup"];
    let guilds = setup["guilds"]
        .as_array()?
        .iter()
        .take(32)
        .map(|guild| {
            Some(SetupGuild {
                id: slug(&guild["id"])?,
                name: text(&guild["name"], 40)?,
                region: text(&guild["region"], 4)?,
                realm: slug(&guild["realm"])?,
                guild: text(&guild["guild"], 40)?,
                visible: guild["visible"].as_bool().unwrap_or(true),
                povs: guild["povs"]
                    .as_array()?
                    .iter()
                    .take(MAX_POVS)
                    .map(|pov| Pov {
                        name: plain(&pov["name"], 40),
                        twitch: plain(&pov["twitch"], 25),
                        youtube: plain(&pov["youtube"], 24),
                        role: parse_role(&pov["role"]),
                    })
                    .collect(),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let tiers: Vec<SetupTier> = body["tiers"]
        .as_array()
        .map(|tiers| {
            tiers
                .iter()
                .take(64)
                .filter_map(|tier| {
                    Some(SetupTier {
                        slug: slug(&tier["slug"])?,
                        name: text(&tier["name"], 80)?,
                        hidden: tier["hidden"].as_bool().unwrap_or(false),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let other_hidden = setup["hiddenTiers"]
        .as_array()
        .map(|hidden| {
            hidden
                .iter()
                .filter_map(slug)
                .filter(|hidden| !tiers.iter().any(|tier| &tier.slug == hidden))
                .collect()
        })
        .unwrap_or_default();
    Some(Setup {
        revision: body["revision"].as_u64()?,
        show: Show::parse(&setup["show"]),
        guilds,
        tiers,
        expansions: setup["expansions"].clone(),
        other_hidden,
    })
}

impl Setup {
    /// The first thing an officer must fix before saving, in plain words.
    pub fn problem(&self) -> Option<String> {
        let mut ids = std::collections::HashSet::new();
        for guild in &self.guilds {
            let name = if guild.name.trim().is_empty() {
                "A guild"
            } else {
                guild.name.as_str()
            };
            if guild.name.trim().is_empty()
                || guild.guild.trim().is_empty()
                || guild.realm.trim().is_empty()
            {
                return Some(format!(
                    "{name} needs a name, realm and Raider.IO guild name."
                ));
            }
            if !ids.insert(guild.id.as_str()) {
                return Some(format!("{name} is listed twice."));
            }
            let mut names = std::collections::HashSet::new();
            for pov in &guild.povs {
                if pov.name.trim().is_empty() || !names.insert(pov.name.trim()) {
                    return Some(format!("Each of {name}'s streams needs its own name."));
                }
                let twitch = pov.twitch.trim();
                let youtube = pov.youtube.trim();
                if twitch.is_empty() && youtube.is_empty() {
                    return Some(format!(
                        "{name}: {} needs a Twitch or YouTube channel.",
                        pov.name.trim()
                    ));
                }
                if !twitch.is_empty() && !twitch_login(twitch) {
                    return Some(format!(
                        "{name}: {} has an invalid Twitch name.",
                        pov.name.trim()
                    ));
                }
                if !youtube.is_empty() && !youtube_channel(youtube) {
                    return Some(format!(
                        "{name}: {}'s YouTube link isn't a channel Brick found yet.",
                        pov.name.trim()
                    ));
                }
            }
        }
        None
    }

    /// A new guild entry with an id no other guild uses.
    pub fn add_guild(&mut self) {
        let mut number = self.guilds.len() + 1;
        let id = loop {
            let id = format!("guild-{number}");
            if !self.guilds.iter().any(|guild| guild.id == id) {
                break id;
            }
            number += 1;
        };
        self.guilds.push(SetupGuild {
            id,
            region: "eu".into(),
            visible: true,
            povs: vec![Pov {
                name: "Guild stream".into(),
                ..Pov::default()
            }],
            ..SetupGuild::default()
        });
    }

    fn to_json(&self) -> Value {
        let hidden: Vec<&str> = self
            .tiers
            .iter()
            .filter(|tier| tier.hidden)
            .map(|tier| tier.slug.as_str())
            .chain(self.other_hidden.iter().map(String::as_str))
            .collect();
        let guilds: Vec<Value> = self
            .guilds
            .iter()
            .map(|guild| {
                let povs: Vec<Value> = guild
                    .povs
                    .iter()
                    .map(|pov| {
                        let mut entry = json!({ "name": pov.name.trim() });
                        if !pov.twitch.trim().is_empty() {
                            entry["twitch"] = json!(pov.twitch.trim().to_ascii_lowercase());
                        }
                        if !pov.youtube.trim().is_empty() {
                            entry["youtube"] = json!(pov.youtube.trim());
                        }
                        if let Some(role) = pov.role {
                            entry["role"] = json!(role_name(role));
                        }
                        entry
                    })
                    .collect();
                json!({
                    "id": guild.id, "name": guild.name.trim(), "region": guild.region,
                    "realm": realm_slug(&guild.realm), "guild": guild.guild.trim(),
                    "visible": guild.visible, "povs": povs,
                })
            })
            .collect();
        let mut setup =
            json!({ "hiddenTiers": hidden, "show": self.show.to_json(), "guilds": guilds });
        if !self.expansions.is_null() {
            setup["expansions"] = self.expansions.clone();
        }
        json!({ "revision": self.revision, "format": SETUP_FORMAT, "setup": setup })
    }
}

fn twitch_login(login: &str) -> bool {
    (3..=25).contains(&login.len())
        && login
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn youtube_channel(id: &str) -> bool {
    id.len() == 24
        && id.starts_with("UC")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// An @handle as the server takes one.
fn youtube_handle(handle: &str) -> bool {
    handle.strip_prefix('@').is_some_and(|name| {
        (3..=30).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    })
}

/// "Tarren Mill" -> "tarren-mill", as Raider.IO writes realms.
pub fn realm_slug(realm: &str) -> String {
    realm
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| !matches!(c, '\'' | '’'))
        .map(|c| if c.is_whitespace() { '-' } else { c })
        .collect()
}

/// What a setup check found: a guild's or channel's own name, and for a
/// YouTube channel its id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub name: String,
    pub id: Option<String>,
}

/// What an officer typed into the setup, made checkable.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Lookup {
    Guild {
        region: String,
        realm: String,
        guild: String,
    },
    Twitch(String),
    /// A channel id (UC…) or an @handle.
    Youtube(String),
}

impl Lookup {
    /// Whether the server takes this check. It refuses what can name no
    /// guild or channel (the same rules as its own), so Brick doesn't ask.
    pub fn askable(&self) -> bool {
        match self {
            Lookup::Guild {
                region,
                realm,
                guild,
            } => {
                REGIONS.contains(&region.as_str())
                    && (1..=64).contains(&realm.len())
                    && realm
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                    && (1..=40).contains(&guild.encode_utf16().count())
                    && !guild.chars().any(|c| c <= '\u{1f}' || c == '\u{7f}')
            }
            Lookup::Twitch(login) => {
                twitch_login(login) && !login.bytes().any(|b| b.is_ascii_uppercase())
            }
            Lookup::Youtube(channel) => youtube_channel(channel) || youtube_handle(channel),
        }
    }
}

/// Asks the server whether a guild or channel exists. `None` means it doesn't.
pub fn check(access: &crate::guild::Access, lookup: &Lookup) -> Result<Option<Found>, Error> {
    let pairs: Vec<(&str, &str)> = match lookup {
        Lookup::Guild {
            region,
            realm,
            guild,
        } => vec![
            ("kind", "guild"),
            ("region", region),
            ("realm", realm),
            ("guild", guild),
        ],
        Lookup::Twitch(login) => vec![("kind", "twitch"), ("channel", login)],
        Lookup::Youtube(channel) => vec![("kind", "youtube"), ("channel", channel)],
    };
    let body = get(access, &format!("/v1/competitors/check?{}", query(&pairs)))?;
    if body["found"].as_bool() != Some(true) {
        return Ok(None);
    }
    let name = text(&body["name"], 64).ok_or_else(invalid)?;
    let id = text(&body["id"], 24).filter(|id| youtube_channel(id));
    Ok(Some(Found { name, id }))
}

/// Region, realm and guild from a pasted Raider.IO guild link, like
/// `https://raider.io/guilds/us/illidan/Liquid`.
pub fn raiderio_guild(link: &str) -> Option<(String, String, String)> {
    let rest = link.trim().split("raider.io/guilds/").nth(1)?;
    let mut parts = rest.split(['/', '?', '#']);
    let region = parts.next()?.to_lowercase();
    let realm = parts.next()?.to_lowercase();
    let guild: String = url::form_urlencoded::parse(format!("g={}", parts.next()?).as_bytes())
        .next()?
        .1
        .trim()
        .to_owned();
    (REGIONS.contains(&region.as_str()) && !realm.is_empty() && !guild.is_empty())
        .then_some((region, realm, guild))
}

/// A Twitch login from a channel link or a plain name.
pub fn twitch_from(text: &str) -> String {
    let text = text.trim();
    let login = text
        .split("twitch.tv/")
        .nth(1)
        .unwrap_or(text)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    login.trim_start_matches('@').to_lowercase()
}

/// A YouTube channel id or @handle from a channel link or what was typed.
pub fn youtube_from(text: &str) -> String {
    let text = text.trim();
    let tail = |marker: &str| {
        text.split(marker).nth(1).map(|rest| {
            rest.split(['/', '?', '#'])
                .next()
                .unwrap_or_default()
                .to_owned()
        })
    };
    if let Some(id) = tail("/channel/") {
        return id;
    }
    if let Some(handle) = tail("/@") {
        return format!("@{handle}");
    }
    // A plain name is a handle. YouTube's own API takes one with or without
    // the "@" (channels.list, forHandle); Brick's server asks for it.
    let handle = format!("@{}", text.trim_start_matches('@'));
    if youtube_handle(&handle) && !youtube_channel(text) {
        return handle;
    }
    text.to_owned()
}

pub fn fetch_setup(access: &crate::guild::Access) -> Result<Setup, Error> {
    parse_setup(&get(access, "/v1/competitors/setup")?).ok_or_else(invalid)
}

pub fn save_setup(access: &crate::guild::Access, setup: &Setup) -> Result<Setup, Error> {
    let answer = streams::request(
        Method::PUT,
        "/v1/competitors/setup",
        access,
        Some(setup.to_json()),
    )?;
    serde_json::from_slice(&answer)
        .ok()
        .and_then(|body| parse_setup(&body))
        .ok_or_else(invalid)
}

fn invalid() -> Error {
    Error::from("Competitor pulls couldn't be read. Brick will retry shortly.".to_string())
}

fn get(access: &crate::guild::Access, path: &str) -> Result<Value, Error> {
    serde_json::from_slice(&streams::request(Method::GET, path, access, None)?)
        .map_err(|_| invalid())
}

pub fn fetch_overview(access: &crate::guild::Access) -> Result<Overview, Error> {
    parse_overview(&get(access, "/v1/competitors")?).ok_or_else(invalid)
}

fn query(pairs: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish()
}

pub fn difficulty_name(difficulty: u64) -> &'static str {
    if difficulty == HEROIC {
        "heroic"
    } else {
        "mythic"
    }
}

pub fn fetch_pulls(
    access: &crate::guild::Access,
    guild: &str,
    raid: &str,
    difficulty: u64,
) -> Result<Pulls, Error> {
    let path = format!(
        "/v1/competitors/pulls?{}",
        query(&[
            ("guild", guild),
            ("raid", raid),
            ("difficulty", difficulty_name(difficulty)),
        ])
    );
    parse_pulls(&get(access, &path)?).ok_or_else(invalid)
}

pub fn fetch_notes(
    access: &crate::guild::Access,
    guild: &str,
    encounter: u64,
    difficulty: u64,
) -> Result<BossNotes, Error> {
    let path = format!(
        "/v1/competitors/notes?{}",
        query(&[
            ("guild", guild),
            ("encounter", &encounter.to_string()),
            ("difficulty", &difficulty.to_string()),
        ])
    );
    BossNotes::parse(&get(access, &path)?).ok_or_else(invalid)
}

pub fn save_notes(
    access: &crate::guild::Access,
    guild: &str,
    notes: &BossNotes,
) -> Result<BossNotes, Error> {
    if slug(&json!(guild)).is_none() {
        return Err(invalid());
    }
    let path = format!(
        "/v1/competitors/notes/{guild}/{}/{}",
        notes.encounter, notes.difficulty
    );
    let body = json!({
        "revision": notes.revision,
        "notes": notes.notes.iter().map(|note| json!({ "atMs": note.at_ms, "text": note.text })).collect::<Vec<_>>(),
        "syncs": notes.syncs.iter().map(|(pull, offset)| (pull.to_string(), json!(offset))).collect::<serde_json::Map<_, _>>(),
        "streamSyncs": notes.stream_syncs.iter().map(|(pull, videos)| (pull.to_string(), json!(videos))).collect::<serde_json::Map<_, _>>(),
    });
    let answer = streams::request(Method::PUT, &path, access, Some(body))?;
    serde_json::from_slice(&answer)
        .ok()
        .and_then(|body| BossNotes::parse(&body))
        .ok_or_else(invalid)
}

/// The protected player page for a broadcast at a pull's position.
pub fn player_url(
    access: &crate::guild::Access,
    video: &Video,
    seconds: f64,
    autoplay: bool,
) -> Result<String, Error> {
    let (path, query) = player_address(video, seconds, autoplay).ok_or_else(invalid)?;
    let mut url = access.endpoint(&path)?;
    url.set_query(Some(&query));
    Ok(url.into())
}

/// The player page's path and query for a broadcast at `seconds`.
fn player_address(video: &Video, seconds: f64, autoplay: bool) -> Option<(String, String)> {
    if !video.provider.valid_id(&video.id) {
        return None;
    }
    let path = format!(
        "/v1/streams/player/{PLAYER_MEMBER}/{}",
        video.provider.name()
    );
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query
        .append_pair("recording", &video.id)
        .append_pair(
            "at",
            &format!("{:.3}", seconds.clamp(0.0, 7.0 * 86_400.0 - 1.0)),
        )
        .append_pair("broadcast", &video.id);
    if !autoplay {
        query.append_pair("paused", "1");
    }
    Some((path, query.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Shaped like Brick Server's answer for Liquid's Ula'tek pulls 306 and 307
    // (The Venomous Abyss Mythic, kill in Liquid's Day 17 YouTube archive),
    // plus a later farm kill.
    fn answer() -> Value {
        json!({
            "guild": "liquid", "raid": "the-venomous-abyss", "difficulty": 5,
            "bosses": [{ "encounter": 3492, "name": "Ula'tek", "pulls": [
                { "id": 7, "startMs": 1_788_461_637_503_i64, "endMs": 1_788_462_240_503_i64, "kill": true, "deaths": 5,
                  "percent": 0, "phase": "P3", "week": 1079, "videos": [{ "pov": "Guild stream", "provider": "youtube", "id": "7GfnGVMNexI", "seconds": 8008 }] },
                { "id": 6, "startMs": 1_788_460_943_743_i64, "endMs": 1_788_461_434_743_i64, "kill": false, "deaths": 23,
                  "percent": 25.73, "phase": "P3", "week": 1079, "videos": [] },
                { "id": 9, "startMs": 1_789_000_000_000_i64, "endMs": 1_789_000_500_000_i64, "kill": true, "deaths": 1,
                  "percent": 0, "phase": "P3", "week": 1080, "videos": [] }
            ]}]
        })
    }

    #[test]
    fn a_video_knows_its_own_key() {
        for (provider, id) in [
            (Provider::Twitch, "2617"),
            (Provider::Youtube, "dQw4w9WgXcQ"),
        ] {
            let video = Video {
                pov: "Guild".into(),
                provider,
                id: id.into(),
                seconds: 0,
            };
            assert!(video.is(&video.key()));
            assert!(!video.is(&format!("{}x", video.key())));
            assert!(!video.is(id));
            assert!(!video.is(&format!("{}{id}", provider.name())));
        }
        let twitch = Video {
            pov: "Guild".into(),
            provider: Provider::Twitch,
            id: "1".into(),
            seconds: 0,
        };
        assert!(!twitch.is("youtube/1"));
    }

    #[test]
    fn pulls_end_at_the_first_kill_and_read_like_raider_io() {
        let pulls = parse_pulls(&answer()).unwrap();
        let boss = &pulls.bosses[0];
        assert_eq!(boss.pulls.iter().map(|p| p.id).collect::<Vec<_>>(), [6, 7]);
        assert_eq!(boss.pulls[0].progress(), "25.73% P3");
        assert_eq!(boss.pulls[1].progress(), "Kill");
        assert_eq!(boss.pulls[0].duration_seconds(), 491);
        assert_eq!(boss.killed().map(|p| p.id), Some(7));
        assert_eq!(boss.best(), Some(1));
        assert_eq!(
            boss.pulls[1].videos,
            vec![Video {
                pov: "Guild stream".into(),
                provider: Provider::Youtube,
                id: "7GfnGVMNexI".into(),
                seconds: 8008
            }]
        );
    }

    #[test]
    fn best_pull_is_the_lowest_health_and_the_latest_of_ties() {
        let mut boss = parse_pulls(&answer()).unwrap().bosses.remove(0);
        boss.pulls.truncate(1);
        let mut second = boss.pulls[0].clone();
        second.id = 8;
        boss.pulls.push(second);
        assert_eq!(boss.best(), Some(1));
        boss.pulls[0].percent = Some(10.0);
        assert_eq!(boss.best(), Some(0));
        assert_eq!(format_percent(81.0), "81%");
        assert_eq!(format_percent(88.96), "88.96%");
    }

    #[test]
    fn malformed_answers_are_refused() {
        let mut bad = answer();
        bad["bosses"][0]["pulls"][0]["videos"][0]["id"] = json!("../x");
        assert!(parse_pulls(&bad).is_none());
        let mut bad = answer();
        bad["bosses"][0]["pulls"][0]["videos"][0]["provider"] = json!("twitch");
        assert!(parse_pulls(&bad).is_none());
        let mut bad = answer();
        bad["bosses"][0]["pulls"][0]["videos"][0]["provider"] = json!("vimeo");
        assert!(parse_pulls(&bad).is_none());
        let mut bad = answer();
        bad["guild"] = json!("Li quid");
        assert!(parse_pulls(&bad).is_none());
        let overview = json!({ "guilds": [{ "id": "liquid", "name": "Liquid" }],
            "tiers": [{ "slug": "the-venomous-abyss", "name": "The Venomous Abyss" }] });
        assert_eq!(
            parse_overview(&overview).unwrap().tiers[0].name,
            "The Venomous Abyss"
        );
        assert!(parse_overview(
            &json!({ "guilds": [{ "id": "a\u{7}", "name": "x" }], "tiers": [] })
        )
        .is_none());
    }

    #[test]
    fn the_setup_round_trips_and_names_mistakes_plainly() {
        let body = json!({ "revision": 2, "tiers": [
                { "slug": "the-unbinding-of-kithix", "name": "The Unbinding of Kith'ix", "hidden": true },
                { "slug": "the-venomous-abyss", "name": "The Venomous Abyss", "hidden": false } ],
            "setup": { "expansions": [11], "hiddenTiers": ["the-unbinding-of-kithix", "the-worldcore"],
                "show": { "progress": true, "duration": true, "deaths": false, "time": true, "notes": true, "nights": true },
                "guilds": [{ "id": "liquid", "name": "Liquid", "region": "us", "realm": "illidan", "guild": "Liquid", "visible": true,
                    "povs": [{ "name": "Guild stream", "twitch": "teamliquid", "youtube": "UCANKeVhjyPq-BihWPg_k9Hw" }] }] } });
        let mut setup = parse_setup(&body).unwrap();
        assert!(!setup.show.deaths);
        assert_eq!(setup.problem(), None);
        assert_eq!(
            setup.to_json(),
            body.as_object()
                .map(|body| json!({ "revision": body["revision"], "format": 2, "setup": body["setup"] }))
                .unwrap()
        );
        setup.add_guild();
        assert_eq!(
            setup.problem().as_deref(),
            Some("A guild needs a name, realm and Raider.IO guild name.")
        );
        let guild = setup.guilds.last_mut().unwrap();
        guild.name = "Echo".into();
        guild.realm = "Tarren Mill".into();
        guild.guild = "Echo".into();
        assert_eq!(
            setup.problem().as_deref(),
            Some("Echo: Guild stream needs a Twitch or YouTube channel.")
        );
        setup.guilds.last_mut().unwrap().povs[0].youtube = "@TeamLiquidMMO".into();
        assert_eq!(
            setup.problem().as_deref(),
            Some("Echo: Guild stream's YouTube link isn't a channel Brick found yet.")
        );
        setup.guilds.last_mut().unwrap().povs[0].youtube.clear();
        setup.guilds.last_mut().unwrap().povs[0].twitch = "Echo_Esports".into();
        assert_eq!(setup.problem(), None);
        let sent = setup.to_json();
        assert_eq!(sent["setup"]["guilds"][1]["realm"], "tarren-mill");
        assert_eq!(
            sent["setup"]["guilds"][1]["povs"][0],
            json!({ "name": "Guild stream", "twitch": "echo_esports" })
        );
        assert_eq!(sent["setup"]["guilds"][1]["id"], "guild-2");
    }

    #[test]
    fn a_whole_roster_of_streams_keeps_its_roles() {
        let povs: Vec<Value> = (0..MAX_POVS)
            .map(|number| {
                let mut pov = json!({ "name": format!("Raider {number}"), "twitch": format!("raider_{number}") });
                match number {
                    0 => pov["role"] = json!("tank"),
                    1 => pov["role"] = json!("healer"),
                    2 => pov["role"] = json!("dps"),
                    3 => pov["role"] = json!("melee"),
                    4 => pov["role"] = json!("guild"),
                    _ => {}
                }
                pov
            })
            .collect();
        let body = json!({ "revision": 1, "setup": { "guilds": [{ "id": "echo", "name": "Echo", "region": "eu",
            "realm": "tarren-mill", "guild": "Echo", "visible": true, "povs": povs }] } });
        let setup = parse_setup(&body).unwrap();
        let read = &setup.guilds[0].povs;
        assert_eq!(read.len(), 50);
        assert_eq!(
            read[..4].iter().map(|pov| pov.role).collect::<Vec<_>>(),
            [
                Some(StreamRole::Tank),
                Some(StreamRole::Healer),
                Some(StreamRole::Dps),
                None
            ]
        );
        let sent = setup.to_json();
        assert_eq!(sent["format"], 2);
        let sent_povs = sent["setup"]["guilds"][0]["povs"].as_array().unwrap();
        assert_eq!(sent_povs.len(), 50);
        assert_eq!(
            sent_povs[1],
            json!({ "name": "Raider 1", "twitch": "raider_1", "role": "healer" })
        );
        assert_eq!(
            sent_povs[3],
            json!({ "name": "Raider 3", "twitch": "raider_3" })
        );
        assert_eq!(read[4].role, Some(StreamRole::Guild));
        assert_eq!(sent_povs[4]["role"], "guild");
    }

    #[test]
    fn pulls_carry_each_streams_role() {
        let mut body = answer();
        body["povs"] = json!([{ "name": "Wexi", "role": "healer" }, { "name": "Stove", "role": "other" }, { "name": "Echo", "role": "guild" }]);
        let pulls = parse_pulls(&body).unwrap();
        assert_eq!(
            pulls.povs,
            [
                ("Wexi".into(), Some(StreamRole::Healer)),
                ("Stove".into(), None),
                ("Echo".into(), Some(StreamRole::Guild))
            ]
        );
        assert!(parse_pulls(&answer()).unwrap().povs.is_empty());
    }

    #[test]
    fn the_player_address_is_the_reserved_competitor_member() {
        let video = |provider, id: &str| Video {
            pov: "Guild stream".into(),
            provider,
            id: id.into(),
            seconds: 0,
        };
        assert_eq!(
            player_address(&video(Provider::Youtube, "7GfnGVMNexI"), 7988.0, false),
            Some((
                "/v1/streams/player/0/youtube".into(),
                "recording=7GfnGVMNexI&at=7988.000&broadcast=7GfnGVMNexI&paused=1".into()
            ))
        );
        assert_eq!(
            player_address(&video(Provider::Twitch, "2617000001"), 61.5, true)
                .map(|(path, _)| path),
            Some("/v1/streams/player/0/twitch".into())
        );
        assert!(player_address(&video(Provider::Twitch, "7GfnGVMNexI"), 1.0, true).is_none());
        assert!(player_address(&video(Provider::Youtube, "../x/y?z=1&"), 1.0, true).is_none());
    }

    #[test]
    fn pasted_links_become_what_the_setup_stores() {
        assert_eq!(
            raiderio_guild("https://raider.io/guilds/us/illidan/Liquid"),
            Some(("us".into(), "illidan".into(), "Liquid".into()))
        );
        assert_eq!(
            raiderio_guild("raider.io/guilds/eu/twisting-nether/Method?tab=progress"),
            Some(("eu".into(), "twisting-nether".into(), "Method".into()))
        );
        assert_eq!(
            raiderio_guild("https://raider.io/guilds/eu/tarren-mill/Echo%20Esports"),
            Some(("eu".into(), "tarren-mill".into(), "Echo Esports".into()))
        );
        assert_eq!(raiderio_guild("https://raider.io/characters/us/x/y"), None);
        assert_eq!(
            twitch_from("https://www.twitch.tv/teamliquid/videos"),
            "teamliquid"
        );
        assert_eq!(twitch_from("Echo_Esports"), "echo_esports");
        assert_eq!(
            youtube_from("https://www.youtube.com/@TeamLiquidMMO/streams"),
            "@TeamLiquidMMO"
        );
        assert_eq!(
            youtube_from("https://youtube.com/channel/UCANKeVhjyPq-BihWPg_k9Hw"),
            "UCANKeVhjyPq-BihWPg_k9Hw"
        );
        assert_eq!(
            youtube_from("UCANKeVhjyPq-BihWPg_k9Hw"),
            "UCANKeVhjyPq-BihWPg_k9Hw"
        );
        // A plain name is the channel's handle.
        assert_eq!(youtube_from("TeamLiquidMMO"), "@TeamLiquidMMO");
        assert_eq!(youtube_from(" @TeamLiquidMMO "), "@TeamLiquidMMO");
        assert_eq!(youtube_from("@TeamLiquidMMO"), "@TeamLiquidMMO");
        // What is no handle stays as typed, for the officer to fix.
        assert_eq!(youtube_from("youtube.com/c/Liquid"), "youtube.com/c/Liquid");
        assert_eq!(youtube_from("ab"), "ab");
    }

    #[test]
    fn only_what_the_server_takes_is_asked() {
        let guild = |region: &str, realm: &str, guild: &str| Lookup::Guild {
            region: region.into(),
            realm: realm.into(),
            guild: guild.into(),
        };
        assert!(guild("us", "illidan", "Liquid").askable());
        assert!(guild("eu", "tarren-mill", "Echo Esports").askable());
        assert!(!guild("eu", "Tarren Mill", "Echo").askable());
        assert!(!guild("xx", "illidan", "Liquid").askable());
        assert!(!guild("us", "illidan", &"a".repeat(41)).askable());
        assert!(Lookup::Twitch("echo_esports".into()).askable());
        assert!(!Lookup::Twitch("Echo_Esports".into()).askable());
        assert!(!Lookup::Twitch("twitch.tv/".into()).askable());
        assert!(Lookup::Youtube("@TeamLiquidMMO".into()).askable());
        assert!(Lookup::Youtube("UCANKeVhjyPq-BihWPg_k9Hw".into()).askable());
        assert!(!Lookup::Youtube("TeamLiquidMMO".into()).askable());
        assert!(!Lookup::Youtube("youtube.com/c/Liquid".into()).askable());
    }
}
