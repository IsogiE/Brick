//! Guild pulls and events come from Brick Server, which polls Warcraft Logs once
//! per guild; the viewer's WCL authorization proves which reports they can see.
pub(crate) mod boss_signature;
pub(crate) mod clock_bridge;
mod data_cache;
mod persistent;
pub(crate) mod prepared;
mod rate_limit;
mod server_live;
use crate::{
    credential_store::Store,
    defensives::{self, DefensiveGroup},
    download, presence,
    streams::{self, Stream},
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use reqwest::{blocking::Client as HttpClient, Method};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, HashMap},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const API: &str = "https://www.warcraftlogs.com/api/v2/user";
const TOKEN: &str = "https://www.warcraftlogs.com/oauth/token";
const DAY: i64 = 86_400_000;
const CANCELLED: &str = "The Warcraft Logs request was cancelled.";

/// Check both sides so obsolete requests cannot start another page or publish
/// their response. Token refresh is deliberately handled separately below.
pub(crate) fn while_current<T>(
    cancel: &AtomicBool,
    operation: impl FnOnce() -> T,
) -> Result<T, String> {
    check_cancelled(cancel)?;
    let result = operation();
    check_cancelled(cancel)?;
    Ok(result)
}

pub(crate) fn background_retry_notice(message: &str) -> bool {
    message == rate_limit::THROTTLED
}

fn check_cancelled(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err(CANCELLED.into())
    } else {
        Ok(())
    }
}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    pub client_id: String,
    pub guild_id: u64,
    pub user_id: String,
    #[serde(default = "advance_guild_id")]
    pub discord_guild_id: String,
    #[serde(default)]
    pub content_alignment: Option<crate::content_alignment::Capability>,
}

fn advance_guild_id() -> String {
    crate::guild::ADVANCE.into()
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Replay {
    pub provider: streams::Provider,
    pub video_id: String,
    pub broadcast_id: String,
    #[serde(default, deserialize_with = "nullable_start")]
    pub started_at: String,
    #[serde(default)]
    pub timeline_revision: Option<String>,
    pub available_seconds: u64,
    #[serde(default)]
    pub growing: bool,
}

fn nullable_start<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

/// Start times longer than this are decoded each time rather than kept.
const MAX_KEPT_START: usize = 64;
const KEPT_STARTS: usize = 4;

fn decode_start_ms(started_at: &str) -> Option<i64> {
    time::OffsetDateTime::parse(started_at, &time::format_description::well_known::Rfc3339)
        .ok()
        .and_then(|t| i64::try_from(t.unix_timestamp_nanos() / 1_000_000).ok())
        .filter(|t| *t > 0)
}

impl Replay {
    pub fn start_ms(&self) -> Result<i64, String> {
        self.known_start_ms()
            .ok_or_else(|| "The recording start time is unavailable.".into())
    }

    /// `start_ms` without building an error message. Painting asks for the
    /// start many times a second, so each thread keeps its last few decodings,
    /// every one under the exact text it was decoded from.
    pub(crate) fn known_start_ms(&self) -> Option<i64> {
        thread_local! {
            static DECODED: std::cell::RefCell<Vec<(String, Option<i64>)>> =
                const { std::cell::RefCell::new(Vec::new()) };
        }
        if self.started_at.len() > MAX_KEPT_START {
            return decode_start_ms(&self.started_at);
        }
        DECODED.with(|decoded| {
            let mut decoded = decoded.borrow_mut();
            if let Some((_, start)) = decoded.iter().find(|(text, _)| *text == self.started_at) {
                return *start;
            }
            let start = decode_start_ms(&self.started_at);
            if decoded.len() >= KEPT_STARTS {
                decoded.remove(0);
            }
            decoded.push((self.started_at.clone(), start));
            start
        })
    }

    pub fn public_url(&self, seconds: u64) -> String {
        match self.provider {
            streams::Provider::Twitch => format!(
                "https://www.twitch.tv/videos/{}?t={}s",
                self.video_id, seconds
            ),
            streams::Provider::Youtube => format!(
                "https://www.youtube.com/watch?v={}&t={}s",
                self.video_id, seconds
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pull {
    pub report: String,
    pub id: u64,
    pub encounter: u64,
    pub difficulty: u64,
    /// Report-scoped attendance only; this does not identify the recording owner.
    #[serde(
        default,
        deserialize_with = "deserialize_friendly_players",
        skip_serializing_if = "Option::is_none"
    )]
    pub friendly_players: Option<Vec<u64>>,
    pub report_start_ms: i64,
    pub remaining: Option<f64>,
    pub name: String,
    pub kill: bool,
    pub last_phase: Option<u32>,
    pub last_phase_is_intermission: bool,
    pub start_ms: i64,
    pub end_ms: i64,
    #[cfg(test)]
    #[serde(skip)]
    pub seconds: u64,
}

fn parse_friendly_players(value: &Value) -> Option<Vec<u64>> {
    let rows = value
        .as_array()
        .filter(|rows| !rows.is_empty() && rows.len() <= 100)?;
    let mut players = rows
        .iter()
        .map(|id| id.as_u64().filter(|id| (1..=i32::MAX as u64).contains(id)))
        .collect::<Option<Vec<_>>>()?;
    players.sort_unstable();
    players.dedup();
    Some(players)
}

fn deserialize_friendly_players<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<u64>>, D::Error> {
    // Old and partially populated caches remain usable without attendance.
    Ok(parse_friendly_players(&Value::deserialize(deserializer)?))
}

impl Pull {
    pub fn log_url(&self) -> String {
        format!(
            "https://www.warcraftlogs.com/reports/{}#fight={}",
            self.report, self.id
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
pub enum EventKind {
    Deaths,
    Defensives,
    /// What the boss and its adds cast, and the pull's phase changes, from its log.
    Boss,
}
impl EventKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Deaths => "Deaths",
            Self::Defensives => "Cooldowns",
            Self::Boss => "Boss",
        }
    }
}
/// A phase change Warcraft Logs observed in the pull, with its listed phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseMark {
    pub id: u64,
    pub intermission: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RaidEvent {
    pub at_ms: i64,
    pub actor_id: u64,
    pub observed_buff: bool,
    pub actor: String,
    pub class: String,
    pub ability: String,
    pub ability_id: u64,
    pub target: Option<String>,
    pub target_actor_id: Option<u64>,
    pub kind: EventKind,
    pub group: Option<DefensiveGroup>,
    /// Set on a boss phase change; `ability` then holds the phase's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<PhaseMark>,
}

/// Whether the pulls shown for a broadcast come from a report its streamer
/// logged in. A guild can run several raids in one evening; time overlap
/// alone cannot tell them apart.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PovMatch {
    /// No report in the window carries a player list, or the POV has no names.
    #[default]
    Unknown,
    /// Reports listing one of the streamer's names are shown, and pulls they
    /// miss are filled from other guild reports of the same raid.
    Confirmed,
    /// Reports list players, but none of them is the streamer: every
    /// overlapping report stays, and the viewer is told to check.
    Unconfirmed,
}

#[derive(Clone)]
pub struct Review {
    pub replay: Replay,
    pub pulls: Vec<Pull>,
    pub pov: PovMatch,
    /// Other logger candidates remain available for their own clock lookups.
    pub alternative_pulls: Vec<Pull>,
    /// All applicable report rows were validated, including duplicate loggers.
    pub complete_reports: BTreeSet<String>,

    pub content_capability: Option<crate::content_alignment::Capability>,
    pub content_timing: HashMap<(String, u64), crate::content_alignment::Alignment>,
}

/// A `(report, fight id)` map key that can be looked up without owning the
/// report code. It hashes and compares exactly like the owned `(String, u64)`.
trait PullRef {
    fn pull_ref(&self) -> (&str, u64);
}
impl PullRef for (String, u64) {
    fn pull_ref(&self) -> (&str, u64) {
        (&self.0, self.1)
    }
}
impl PullRef for (&str, u64) {
    fn pull_ref(&self) -> (&str, u64) {
        *self
    }
}
impl<'a> std::borrow::Borrow<dyn PullRef + 'a> for (String, u64) {
    fn borrow(&self) -> &(dyn PullRef + 'a) {
        self
    }
}
impl std::hash::Hash for dyn PullRef + '_ {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.pull_ref().hash(state)
    }
}
impl PartialEq for dyn PullRef + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.pull_ref() == other.pull_ref()
    }
}
impl Eq for dyn PullRef + '_ {}

/// `map.get(&(report.to_owned(), id))` without the copy of the report code.
pub(crate) fn by_pull<'a, V>(
    map: &'a HashMap<(String, u64), V>,
    report: &str,
    id: u64,
) -> Option<&'a V> {
    map.get(&(report, id) as &dyn PullRef)
}

impl Review {
    pub(crate) fn pull_candidates(&self) -> impl Iterator<Item = &Pull> {
        self.pulls.iter().chain(&self.alternative_pulls)
    }

    /// Whether everything a review holds is equal, field by field. A skipped
    /// recalculation relies on this, so a new field must be compared here too.
    pub(crate) fn same_state(&self, other: &Self) -> bool {
        let Self {
            replay,
            pulls,
            pov,
            alternative_pulls,
            complete_reports,
            content_capability,
            content_timing,
        } = self;
        *replay == other.replay
            && *pov == other.pov
            && *content_capability == other.content_capability
            && *complete_reports == other.complete_reports
            && *pulls == other.pulls
            && *alternative_pulls == other.alternative_pulls
            && content_timing.len() == other.content_timing.len()
            && content_timing.iter().all(|(key, alignment)| {
                other
                    .content_timing
                    .get(key)
                    .is_some_and(|theirs| alignment.same_state(theirs))
            })
    }

    pub(crate) fn candidate_count(&self) -> usize {
        self.pulls.len() + self.alternative_pulls.len()
    }

    pub(crate) fn prefer_verified_pulls(&mut self) {
        let priority: HashMap<_, _> = self
            .pull_candidates()
            .map(|pull| {
                let rank = self.content_alignment(pull).map_or(0u8, |alignment| {
                    if alignment.shared_clock {
                        3
                    } else if alignment.derived.is_some() {
                        1
                    } else {
                        2
                    }
                });
                ((pull.report.clone(), pull.id), rank)
            })
            .collect();
        let mut candidates = std::mem::take(&mut self.pulls);
        candidates.append(&mut self.alternative_pulls);
        let (pulls, alternatives) = partition_pulls(candidates, |pull| {
            by_pull(&priority, &pull.report, pull.id)
                .copied()
                .unwrap_or(0)
        });
        self.pulls = pulls;
        self.alternative_pulls = alternatives;
    }

    pub(crate) fn matching_pull(&self, selected: &Pull) -> Option<&Pull> {
        if let Some(exact) = self
            .pulls
            .iter()
            .find(|pull| pull.report == selected.report && pull.id == selected.id)
        {
            return Some(exact);
        }
        let mut candidates = self
            .pulls
            .iter()
            .filter(|pull| equivalent_pull(pull, selected));
        let first = candidates.next()?;
        // Separate reports can contain nearby or overlapping entries. Never
        // choose a comparison or alignment target by their incidental order.
        (candidates.next().is_none()
            && self
                .pull_candidates()
                .filter(|pull| equivalent_pull(pull, selected))
                .all(|pull| equivalent_pull(pull, first)))
        .then_some(first)
    }

    pub fn content_alignment(&self, pull: &Pull) -> Option<&crate::content_alignment::Alignment> {
        let capability = self.content_capability.as_ref()?;
        by_pull(&self.content_timing, &pull.report, pull.id).filter(|alignment| {
            alignment.matches(&self.replay, pull, capability)
                && alignment.derived.as_ref().is_none_or(|derived| {
                    self.complete_reports.contains(&alignment.key.report)
                        && derived.proof.matches_key(&alignment.key)
                        && derived.sources.iter().all(|(key, version)| {
                            self.complete_reports.contains(&key.report)
                                && by_pull(&self.content_timing, &key.report, key.pull_id)
                                    .is_some_and(|source| {
                                        source.shared_clock
                                            && source.derived.is_none()
                                            && source.key == *key
                                            && source.version() == *version
                                            && self.pull_candidates().any(|candidate| {
                                                source.matches(&self.replay, candidate, capability)
                                            })
                                    })
                        })
                })
        })
    }
    pub fn content_required(&self) -> bool {
        self.content_capability.is_some() || self.replay.known_start_ms().is_none()
    }

    pub fn uses_content_timing(&self, _pull: &Pull) -> bool {
        self.content_required()
    }
    pub fn has_precise_timing(&self, pull: &Pull) -> bool {
        self.content_alignment(pull).is_some()
    }
    /// Provider time is an estimate for immediate playback, never certified or
    /// stored as an alignment. Unknown-origin uploads remain watchable from zero.
    pub fn estimated_video_start(&self, pull: &Pull) -> f64 {
        let Some(start) = self.replay.known_start_ms() else {
            return 0.0;
        };
        ((pull.start_ms - start) as f64 / 1000.0)
            .clamp(0.0, (self.replay.available_seconds as f64 - 0.001).max(0.0))
    }

    pub fn pull_video_start(&self, pull: &Pull) -> f64 {
        self.content_alignment(pull).map_or_else(
            || self.estimated_video_start(pull),
            |a| a.result.video_seconds,
        )
    }
    pub fn video_seconds(&self, pull: &Pull, elapsed: f64) -> Option<f64> {
        if self.uses_content_timing(pull) {
            if let Some(alignment) = self.content_alignment(pull) {
                return alignment.seek(elapsed);
            }
        }
        let seconds = self.pull_video_start(pull) + elapsed;
        (elapsed.is_finite()
            && elapsed >= 0.0
            && seconds.is_finite()
            && seconds >= 0.0
            && seconds < self.replay.available_seconds as f64)
            .then_some(seconds)
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Session {
    #[serde(default)]
    rate_budget: rate_limit::Budget,
    #[serde(default)]
    cache_id: String,
    client_id: String,
    user_id: String,
    access_token: String,
    refresh_token: Option<String>,
    expires_at: u64,
}

#[derive(Deserialize)]
struct Token {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: u64,
    token_type: String,
}

const EVENT_TTL: Duration = Duration::from_secs(600);
const CONFIG_TTL: Duration = Duration::from_secs(60);
const EVENT_FETCH_BUDGET: Duration = Duration::from_secs(30);
const MAX_CACHED_EVENTS: usize = 40_000;
const MAX_PULL_EVENTS: usize = 20_000;
// WCL may return more rows than the requested limit (for example 2002 for
// limit:2000). Keep a separate safety cap and inspect the entire returned page.
const MAX_EVENT_PAGE_ROWS: usize = 10_000;
const MAX_COVERAGE_IDS: usize = 512 + defensives::MAX_OVERRIDES;

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct EventCoverage {
    casts: BTreeSet<u64>,
    buffs: BTreeSet<u64>,
}
impl EventCoverage {
    fn selected(preferences: &defensives::Preferences) -> Self {
        let mut coverage = Self::default();
        for id in preferences.ids() {
            if let Some(rule) = preferences.rule(id).filter(|rule| rule.group.is_some()) {
                if rule.observation.accepts("cast") {
                    coverage.casts.insert(id);
                }
                if rule.observation.accepts("applybuff") {
                    coverage.buffs.insert(id);
                }
            }
        }
        coverage
    }
    fn requested(preferences: &defensives::Preferences) -> Self {
        let mut coverage = Self::selected(preferences);
        // The bounded curated catalogue is cheap as Casts and makes enabling a
        // known spell instant. Personal filters still determine every visible event.
        if !coverage.casts.is_empty() || !coverage.buffs.is_empty() {
            coverage
                .casts
                .extend(preferences.catalog.spells().map(|spell| spell.id));
        }
        coverage
    }
    fn accepts(&self, id: u64, event_type: &str) -> bool {
        match event_type {
            "cast" => self.casts.contains(&id),
            "applybuff" => self.buffs.contains(&id),
            _ => false,
        }
    }
    fn missing(&self, have: &Self) -> Self {
        Self {
            casts: self.casts.difference(&have.casts).copied().collect(),
            buffs: self.buffs.difference(&have.buffs).copied().collect(),
        }
    }
    fn merge(&self, other: &Self) -> Self {
        Self {
            casts: self.casts.union(&other.casts).copied().collect(),
            buffs: self.buffs.union(&other.buffs).copied().collect(),
        }
    }
    fn is_bounded(&self) -> bool {
        self.casts.union(&self.buffs).count() <= MAX_COVERAGE_IDS
    }
    fn queries(&self) -> Vec<(&'static str, Option<String>)> {
        [
            ("Casts", "cast", &self.casts),
            ("Buffs", "applybuff", &self.buffs),
        ]
        .into_iter()
        .filter(|(_, _, ids)| !ids.is_empty())
        .map(|(data_type, event_type, ids)| {
            (
                data_type,
                Some(format!(
                    "type = \"{event_type}\" AND ability.id IN ({})",
                    ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",")
                )),
            )
        })
        .collect()
    }
}
#[derive(Clone)]
struct CachedEvents {
    at: Instant,
    bounds: (i64, i64),
    coverage: EventCoverage,
    raw: Arc<Vec<RaidEvent>>,
}
impl CachedEvents {
    fn render(&self, preferences: &defensives::Preferences) -> Vec<RaidEvent> {
        let mut events: Vec<_> = self
            .raw
            .iter()
            .filter_map(|event| {
                let group = if event.kind == EventKind::Defensives {
                    let rule = preferences.rule(event.ability_id)?;
                    let group = rule.group?;
                    if !rule.observation.accepts(if event.observed_buff {
                        "applybuff"
                    } else {
                        "cast"
                    }) {
                        return None;
                    }
                    Some(group)
                } else {
                    event.group
                };
                let mut visible = event.clone();
                visible.group = group;
                Some(visible)
            })
            .collect();
        normalize_cooldown_events(&mut events, preferences);
        events
    }
}
type EventCache = HashMap<(String, u64, EventKind), CachedEvents>;

struct ConfigStamp {
    token_hash: [u8; 32],
    at: Instant,
}
impl ConfigStamp {
    fn matches(&self, token: &crate::guild::Access) -> bool {
        self.token_hash == token.fingerprint()
    }
}
#[derive(Clone, Serialize, Deserialize)]
struct Actor {
    name: String,
    class: String,
}
#[derive(Serialize, Deserialize)]
struct MasterData {
    actors: HashMap<u64, Actor>,
    abilities: HashMap<u64, String>,
}
impl MasterData {
    fn parse(value: &Value) -> Result<Self, String> {
        let rows = |name: &str| {
            value[name]
                .as_array()
                .filter(|rows| rows.len() <= 5000)
                .ok_or("Invalid Warcraft Logs actors or abilities.")
        };
        let actors = rows("actors")?
            .iter()
            .filter(|actor| actor["type"] == "Player")
            .filter_map(|actor| {
                Some((
                    actor["id"].as_u64()?,
                    Actor {
                        name: clean_label(actor["name"].as_str()?),
                        class: clean_label(actor["subType"].as_str().unwrap_or("")),
                    },
                ))
            })
            .collect();
        let abilities = rows("abilities")?
            .iter()
            .filter_map(|ability| {
                Some((
                    ability["gameID"].as_u64()?,
                    clean_label(ability["name"].as_str()?),
                ))
            })
            .collect();
        Ok(Self { actors, abilities })
    }
}
#[derive(Serialize, Deserialize)]
struct SavedEvents {
    coverage: EventCoverage,
    raw: Vec<RaidEvent>,
}
impl SavedEvents {
    fn restore(self, pull: &Pull, kind: EventKind) -> Option<CachedEvents> {
        // An empty response can precede a completed log upload. It must not
        // become a long-lived negative cache entry across app restarts.
        if self.raw.is_empty()
            || !self.coverage.is_bounded()
            || self.raw.len() > MAX_PULL_EVENTS
            || self
                .raw
                .iter()
                .any(|e| e.kind != kind || e.at_ms < pull.start_ms || e.at_ms > pull.end_ms)
        {
            return None;
        }
        Some(CachedEvents {
            at: Instant::now(),
            bounds: (pull.start_ms, pull.end_ms),
            coverage: self.coverage,
            raw: Arc::new(self.raw),
        })
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
struct RequestCounts {
    config: u32,
    catalogue: u32,
    graphql: u32,
    master: u32,
}

pub struct Client {
    background_requests: bool,
    #[cfg(test)]
    query_endpoint: Option<String>,
    #[cfg(test)]
    requests: RequestCounts,
    #[cfg(test)]
    live_transport: Option<server_live::Transport>,
    live_proofs: server_live::Proofs,
    config: Option<Config>,
    config_stamp: Option<ConfigStamp>,
    session: Option<Session>,
    recording_auth_epoch: u64,
    pub(crate) prepared: Arc<Mutex<prepared::Cache>>,
    review_cache: Option<persistent::Cache>,
    data_cache: Option<data_cache::Cache>,
    recording_match_complete: bool,
    cooldowns: Option<defensives::Preferences>,
    cooldown_catalog: defensives::CatalogCache,
    cooldown_catalog_pending: bool,
    http: HttpClient,
    reports: HashMap<String, (Instant, Value)>,
    directory: Option<ReportDirectory>,
    events: EventCache,
    cancel: Arc<AtomicBool>,
}

struct ReportDirectory {
    window: (i64, i64),
    loaded_at: Instant,
    reports: Vec<Value>,
}

impl ReportDirectory {
    fn covers(&self, window: (i64, i64)) -> bool {
        self.window == window && self.loaded_at.elapsed() < Duration::from_secs(15)
    }
}

fn report_window(start: i64, end: i64) -> Option<(i64, i64)> {
    if start <= 0 || end <= start || end.checked_sub(start)? > 7 * DAY {
        return None;
    }
    // Retain the lookback for reports opened before the video, while excluding
    // all unrelated raids after this archive. Day boundaries let nearby POVs
    // share the same directory without depending on today's calendar date.
    Some((
        start.saturating_sub(2 * DAY) / DAY * DAY,
        end.checked_add(DAY - 1)? / DAY * DAY,
    ))
}

impl Client {
    pub fn new() -> Result<Self, String> {
        let http = HttpClient::builder()
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("Brick (+https://github.com/IsogiE/Brick)")
            .build()
            .map_err(|_| "Couldn't initialize Warcraft Logs.")?;
        Ok(Self {
            background_requests: false,
            #[cfg(test)]
            query_endpoint: None,
            #[cfg(test)]
            requests: Default::default(),
            #[cfg(test)]
            live_transport: None,
            live_proofs: Default::default(),
            config: None,
            config_stamp: None,
            session: None,
            recording_auth_epoch: 0,
            prepared: Default::default(),
            review_cache: None,
            data_cache: None,
            recording_match_complete: false,
            cooldowns: None,
            cooldown_catalog: Default::default(),
            cooldown_catalog_pending: false,
            http,
            reports: HashMap::new(),
            directory: None,
            events: HashMap::new(),
            cancel: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Replace only after the previous operation has returned. The review UI
    /// runs one worker at a time, so a cancelled request never shares a new flag.
    pub(crate) fn set_request_cancellation(&mut self, cancel: Arc<AtomicBool>) {
        self.cancel = cancel;
    }

    pub(crate) fn set_background_requests(&mut self, background: bool) {
        self.background_requests = background;
    }

    #[cfg(test)]
    pub(crate) fn set_test_session(&mut self, access_token: &str) {
        self.session = Some(Session {
            rate_budget: Default::default(),
            cache_id: random(),
            client_id: "fixture".into(),
            user_id: "123".into(),
            access_token: access_token.into(),
            refresh_token: None,
            expires_at: now_secs() + 3600,
        });
    }

    fn configure(
        &mut self,
        discord_token: &crate::guild::Access,
        restore: bool,
    ) -> Result<(), String> {
        check_cancelled(&self.cancel)?;
        if !restore {
            self.invalidate_review_cache();
        }
        if restore
            && self.config.is_some()
            && self.config_stamp.as_ref().is_some_and(|stamp| {
                stamp.matches(discord_token) && stamp.at.elapsed() < CONFIG_TTL
            })
        {
            return Ok(());
        }
        #[cfg(test)]
        {
            self.requests.config += 1;
        }
        let bytes = while_current(&self.cancel, || {
            streams::request(
                Method::GET,
                "/v1/streams/review/config",
                discord_token,
                None,
            )
        })?
        .map_err(|e| {
            if e.access_denied {
                self.invalidate_review_cache();
                self.set_session(None);
                self.reports.clear();
                self.events.clear();
                self.config_stamp = None;
                self.directory = None;
            }
            e.message
        })?;
        let config: Config = serde_json::from_slice(&bytes)
            .map_err(|_| "Couldn't read the Warcraft Logs configuration.")?;
        if config.client_id.is_empty() {
            return Err("Warcraft Logs is not available on this server yet.".into());
        }
        if config.client_id.len() > 128
            || config.discord_guild_id != discord_token.guild_id
            || config.user_id != discord_token.user_id
            || !config
                .client_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            || config.guild_id == 0
            || config.guild_id > i32::MAX as u64
            || config.user_id.is_empty()
            || config.user_id.len() > 20
            || !config.user_id.bytes().all(|b| b.is_ascii_digit())
        {
            return Err("Invalid Warcraft Logs configuration.".into());
        }
        if self.config.as_ref() != Some(&config) || !restore {
            self.cooldowns = None;
            self.set_session(None);
            self.reports.clear();
            self.events.clear();
            self.config_stamp = None;
            self.directory = None;
            if let Some(bytes) = if restore {
                while_current(&self.cancel, || store(&config)?.load())??
            } else {
                None
            } {
                let mut session: Session = serde_json::from_slice(&bytes)
                    .map_err(|_| "Please reconnect Warcraft Logs.")?;
                if session.client_id == config.client_id
                    && session.user_id == config.user_id
                    && credential(&session.access_token)
                    && session.refresh_token.as_ref().is_none_or(|t| credential(t))
                {
                    if session.cache_id.is_empty() {
                        session.cache_id = random();
                        while_current(&self.cancel, || {
                            store(&config)?.save(
                                &serde_json::to_vec(&session)
                                    .map_err(|_| "Couldn't save Warcraft Logs sign-in.")?,
                            )
                        })??;
                    }
                    self.set_session(Some(session));
                }
            }
            // A locked keyring must remain retryable after it is unlocked.
            self.config = Some(config);
        }
        self.config_stamp = Some(ConfigStamp {
            token_hash: discord_token.fingerprint(),
            at: Instant::now(),
        });
        check_cancelled(&self.cancel)?;
        Ok(())
    }

    fn invalidate_review_cache(&mut self) {
        // A confirmed denial or explicit reconnect must not revive old private
        // reports after restart. Rotate the persisted authorization identity,
        // retaining token expiry/credentials, and empty the current snapshot.
        if let Some(session) = &mut self.session {
            session.cache_id = random();
            if let Some(config) = &self.config {
                if let (Ok(store), Ok(bytes)) = (store(config), serde_json::to_vec(session)) {
                    let _ = store.save(&bytes);
                }
            }
        }
        if let Some(cache) = &mut self.review_cache {
            cache.invalidate();
        }
        if let Some(mut cache) = self.data_cache.take() {
            cache.invalidate();
        }
    }

    fn set_session(&mut self, session: Option<Session>) {
        self.review_cache = None;
        self.data_cache = None;
        if let Ok(mut cache) = self.prepared.lock() {
            cache.set_connected(session.is_some());
        }
        if self.session.is_some() || session.is_some() {
            self.recording_auth_epoch = self.recording_auth_epoch.wrapping_add(1);
        }
        self.recording_match_complete = false;
        self.session = session;
    }

    pub(crate) fn recording_match_status(&self) -> (u64, bool) {
        (self.recording_auth_epoch, self.recording_match_complete)
    }

    #[cfg(test)]
    pub(crate) fn clear_prepared_for_test(&mut self) {
        self.set_session(None);
    }

    pub fn connected(&self) -> bool {
        self.session.is_some()
    }

    pub fn disconnect(&mut self, discord_token: &crate::guild::Access) -> Result<(), String> {
        self.configure(discord_token, false)?;
        store(self.config.as_ref().unwrap())?.remove()?;
        self.set_session(None);
        self.reports.clear();
        self.events.clear();
        self.config_stamp = None;
        self.directory = None;
        Ok(())
    }

    pub fn login(
        &mut self,
        discord_token: &crate::guild::Access,
        ctx: &eframe::egui::Context,
        cancel: &Arc<AtomicBool>,
    ) -> Result<(), String> {
        self.configure(discord_token, false)?;
        let config = self.config.clone().unwrap();
        let state = random();
        let verifier = random();
        streams::request(
            Method::POST,
            "/v1/streams/review/session",
            discord_token,
            Some(json!({ "state": state })),
        )
        .map_err(|error| error.message)?;
        let redirect = presence::endpoint_url("/warcraftlogs/callback")?.to_string();
        let mut url = url::Url::parse("https://www.warcraftlogs.com/oauth/authorize").unwrap();
        url.query_pairs_mut().extend_pairs([
            ("client_id", config.client_id.as_str()),
            ("response_type", "code"),
            ("redirect_uri", &redirect),
            ("state", &state),
            ("code_challenge_method", "S256"),
            ("code_challenge", &challenge(&verifier)),
        ]);
        crate::browser::open(url.as_str())?;
        ctx.request_repaint();
        let deadline = Instant::now() + Duration::from_secs(180);
        let mut code = None;
        while Instant::now() < deadline && !cancel.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(750));
            let body = while_current(cancel, || {
                streams::request(
                    Method::GET,
                    &format!("/v1/streams/review/callback?state={state}"),
                    discord_token,
                    None,
                )
            })?
            .map_err(|e| e.message)?;
            let value: Value =
                serde_json::from_slice(&body).map_err(|_| "Invalid Warcraft Logs callback.")?;
            if value.get("error").is_some() {
                return Err("Warcraft Logs sign-in was cancelled.".into());
            }
            if let Some(value) = value.get("code").and_then(Value::as_str) {
                if !credential(value) {
                    return Err("Invalid Warcraft Logs authorization code.".into());
                }
                code = Some(value.to_owned());
                break;
            }
        }
        if cancel.load(Ordering::Relaxed) {
            return Err("Warcraft Logs sign-in was cancelled.".into());
        }
        let code = code.ok_or("Warcraft Logs sign-in timed out. Try again.")?;
        let token = self.token_request(&[
            ("grant_type", "authorization_code"),
            ("client_id", &config.client_id),
            ("redirect_uri", &redirect),
            ("code_verifier", &verifier),
            ("code", &code),
        ])?;
        if !cancel.load(Ordering::Relaxed) {
            self.save_token(token, None)?;
        }
        Ok(())
    }

    fn token_request(&self, fields: &[(&str, &str)]) -> Result<Token, String> {
        check_cancelled(&self.cancel)?;
        // Once a refresh has started, retain its successful response even if a
        // read is cancelled: providers may invalidate the previous refresh token.
        // access_token saves the replacement before gating further report reads.
        let response = self
            .http
            .post(TOKEN)
            .timeout(Duration::from_secs(15))
            .form(fields)
            .send()
            .map_err(|_| "Couldn't reach Warcraft Logs sign-in.")?;
        if !response.status().is_success() {
            return Err("Warcraft Logs sign-in expired or was rejected. Please reconnect.".into());
        }
        let body = download::read_response(response, 64 * 1024, "Warcraft Logs sign-in")?;
        let token: Token =
            serde_json::from_slice(&body).map_err(|_| "Invalid Warcraft Logs sign-in response.")?;
        if !credential(&token.access_token)
            || token.refresh_token.as_ref().is_some_and(|s| !credential(s))
            || !token.token_type.eq_ignore_ascii_case("bearer")
            || token.expires_in <= 60
            || token.expires_in > 366 * 86400
        {
            return Err("Invalid Warcraft Logs sign-in response.".into());
        }
        Ok(token)
    }

    fn save_token(&mut self, token: Token, previous_refresh: Option<String>) -> Result<(), String> {
        let config = self.config.as_ref().unwrap();
        let cache_id = previous_refresh
            .as_ref()
            .and_then(|_| self.session.as_ref().map(|s| s.cache_id.clone()))
            .filter(|id| !id.is_empty())
            .unwrap_or_else(random);
        let rate_budget = previous_refresh
            .as_ref()
            .and_then(|_| {
                self.session
                    .as_ref()
                    .map(|session| session.rate_budget.clone())
            })
            .unwrap_or_default();
        let session = Session {
            rate_budget,
            cache_id,
            client_id: config.client_id.clone(),
            user_id: config.user_id.clone(),
            access_token: token.access_token,
            refresh_token: token.refresh_token.or(previous_refresh),
            expires_at: now_secs() + token.expires_in - 60,
        };
        store(config)?.save(
            &serde_json::to_vec(&session).map_err(|_| "Couldn't save Warcraft Logs sign-in.")?,
        )?;
        self.set_session(Some(session));
        Ok(())
    }

    fn access_token(&mut self) -> Result<String, String> {
        check_cancelled(&self.cancel)?;
        let session = self
            .session
            .as_ref()
            .ok_or("Connect Warcraft Logs to see this raid's pulls.")?;
        if session.expires_at <= now_secs() {
            let Some(refresh) = session.refresh_token.clone() else {
                self.set_session(None);
                self.reports.clear();
                self.events.clear();
                self.config_stamp = None;
                self.directory = None;
                return Err("Please reconnect Warcraft Logs.".into());
            };
            let id = session.client_id.clone();
            let token = match self.token_request(&[
                ("grant_type", "refresh_token"),
                ("client_id", &id),
                ("refresh_token", &refresh),
            ]) {
                Ok(token) => token,
                Err(error) => {
                    if error != CANCELLED {
                        self.set_session(None);
                        self.reports.clear();
                        self.events.clear();
                        self.config_stamp = None;
                        self.directory = None;
                    }
                    return Err(error);
                }
            };
            self.save_token(token, Some(refresh))?;
        }
        check_cancelled(&self.cancel)?;
        Ok(self.session.as_ref().unwrap().access_token.clone())
    }

    fn query(&mut self, query: &str, variables: Value) -> Result<Value, String> {
        self.query_with_timeout(query, variables, Duration::from_secs(15))
    }
    fn query_with_timeout(
        &mut self,
        query: &str,
        variables: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        self.query_for(query, variables, timeout, self.background_requests)
    }

    fn query_for(
        &mut self,
        query: &str,
        variables: Value,
        timeout: Duration,
        background: bool,
    ) -> Result<Value, String> {
        check_cancelled(&self.cancel)?;
        if self
            .session
            .as_ref()
            .is_some_and(|session| !session.rate_budget.permits(now_secs(), background))
        {
            return Err(rate_limit::THROTTLED.into());
        }
        if background
            && self
                .session
                .as_ref()
                .is_some_and(|session| !session.rate_budget.known(now_secs()))
        {
            // Restored report data can start preparation before any fresh WCL
            // request. Read only the budget first, never a large event export.
            self.query_for("{__typename}", json!({}), timeout, false)?;
            if self.session.as_ref().is_none_or(|session| {
                !session.rate_budget.known(now_secs())
                    || !session.rate_budget.permits(now_secs(), true)
            }) {
                return Err(rate_limit::THROTTLED.into());
            }
        }
        let token = self.access_token()?;
        let query = rate_limit::query(query);
        #[cfg(test)]
        let endpoint = self.query_endpoint.as_deref().unwrap_or(API);
        #[cfg(not(test))]
        let endpoint = API;
        #[cfg(test)]
        {
            self.requests.graphql += 1;
            if query.contains("masterData")
                && variables.get("master").is_none_or(|value| value == true)
            {
                self.requests.master += 1;
            }
        }
        let response = while_current(&self.cancel, || {
            self.http
                .post(endpoint)
                .timeout(timeout)
                .bearer_auth(token)
                .json(&json!({ "query": query, "variables": variables }))
                .send()
        })?
        .map_err(|_| "Couldn't reach Warcraft Logs. Brick will retry shortly.")?;
        let status = response.status().as_u16();
        if status == 429 {
            if let Some(session) = &mut self.session {
                session.rate_budget.throttle(
                    response
                        .headers()
                        .get("retry-after")
                        .and_then(|h| h.to_str().ok()),
                    now_secs(),
                );
                self.persist_request_budget();
            }
            return Err(rate_limit::THROTTLED.into());
        }
        if status == 401 || status == 403 {
            self.invalidate_review_cache();
            self.set_session(None);
            self.reports.clear();
            self.events.clear();
            self.config_stamp = None;
            self.directory = None;
        }
        if status == 401 {
            return Err("Please reconnect Warcraft Logs.".into());
        }
        if status == 403 {
            return Err("Your Warcraft Logs account cannot access these reports.".into());
        }
        if !(200..300).contains(&status) {
            return Err("Warcraft Logs is temporarily unavailable.".into());
        }
        let bytes = while_current(&self.cancel, || {
            download::read_response(response, 4 * 1024 * 1024, "Warcraft Logs")
        })??;
        let mut value: Value = serde_json::from_slice(&bytes)
            .map_err(|_| "Warcraft Logs returned an invalid response.")?;
        check_cancelled(&self.cancel)?;
        if let Some(usage) = value
            .get_mut("data")
            .and_then(Value::as_object_mut)
            .and_then(|data| data.remove(rate_limit::FIELD))
        {
            if self
                .session
                .as_mut()
                .is_some_and(|session| session.rate_budget.observe(&usage, now_secs()))
            {
                self.persist_request_budget();
            }
        }
        if value
            .get("errors")
            .and_then(Value::as_array)
            .is_some_and(|e| !e.is_empty())
        {
            // Provider errors may contain sensitive data. Never reflect or log them.
            return Err(
                "Warcraft Logs couldn't load these reports. Check your guild access and try again."
                    .into(),
            );
        }
        value
            .get("data")
            .cloned()
            .ok_or_else(|| "Warcraft Logs returned an invalid response.".into())
    }

    fn persist_request_budget(&self) {
        if let Some((config, session)) = self.config.as_ref().zip(self.session.as_ref()) {
            if let (Ok(store), Ok(bytes)) = (store(config), serde_json::to_vec(session)) {
                // A locked vault must not turn a useful report response into an
                // error. The current process still observes the same pause.
                let _ = store.save(&bytes);
            }
        }
    }

    pub fn review(
        &mut self,
        discord_token: &crate::guild::Access,
        stream: &Stream,
        preferred_pull: Option<&Pull>,
    ) -> Result<Review, String> {
        self.load_review(discord_token, stream, true, preferred_pull, None)
    }

    pub(crate) fn match_recording(
        &mut self,
        discord_token: &crate::guild::Access,
        stream: &Stream,
    ) -> Result<Review, String> {
        self.load_review(discord_token, stream, false, None, None)
    }

    fn load_review(
        &mut self,
        discord_token: &crate::guild::Access,
        stream: &Stream,
        playback: bool,
        preferred_pull: Option<&Pull>,
        report_override: Option<&str>,
    ) -> Result<Review, String> {
        self.configure(discord_token, true)?;
        if playback {
            self.restore_cooldown_preferences()?;
        }
        self.access_token()?;
        if playback && report_override.is_none() {
            self.restore_review_cache(discord_token, stream);
            let cached = self.prepared.lock().ok().and_then(|cache| {
                cache.get(stream).or_else(|| {
                    self.session
                        .as_ref()
                        .is_some_and(|session| {
                            !session
                                .rate_budget
                                .permits(now_secs(), self.background_requests)
                        })
                        .then(|| cache.for_display(stream))
                        .flatten()
                })
            });
            if let Some(entry) = cached.filter(|entry| entry.status.0 == self.recording_auth_epoch)
            {
                self.recording_match_complete = entry.status.1;
                let mut review = entry.review;
                let clocks = self.saved_recording_clocks(
                    discord_token,
                    &mut review,
                    preferred_pull,
                    &entry.clocks,
                );
                entry
                    .sampling
                    .apply_to(&mut review, self.recording_auth_epoch);
                check_cancelled(&self.cancel)?;
                if let Some(cache) = &mut self.review_cache {
                    cache.update_clocks(discord_token, stream, &clocks);
                }
                if let Ok(mut cache) = self.prepared.lock() {
                    cache.refresh_clocks(stream, review.clone(), clocks);
                }
                return Ok(review);
            }
        }
        let capability = self.recording_content_capability(stream);
        let mut path = streams::review_path(stream).map_err(|error| error.message)?;
        if capability.is_some() {
            path.push_str("?timing=content");
        }
        let bytes = while_current(&self.cancel, || {
            streams::request(Method::GET, &path, discord_token, None)
        })?
        .map_err(|e| e.message)?;
        let replay: Replay =
            serde_json::from_slice(&bytes).map_err(|_| "Couldn't read this broadcast's replay.")?;
        if replay.provider != stream.provider
            || !valid_video(&replay)
            || stream
                .recording_id
                .as_ref()
                .is_some_and(|id| id != &replay.video_id)
        {
            return Err("The replay does not match this stream.".into());
        }
        if capability.is_some()
            && replay.timeline_revision.as_ref().is_none_or(|revision| {
                revision.len() != 64
                    || !revision
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            })
        {
            return Err("The recording timeline is unavailable. Try again shortly.".into());
        }
        let mut review = if let Some(code) = report_override {
            self.review_explicit_report(replay, code)?
        } else {
            self.review_replay(Some(discord_token), replay, &pov_names(stream))?
        };
        review.content_capability = capability;

        if playback && review.content_required() {
            let clocks =
                self.saved_recording_clocks(discord_token, &mut review, preferred_pull, &[]);
            check_cancelled(&self.cancel)?;
            // Explicit report choices must not replace the automatic directory.
            if report_override.is_none() {
                if let Some(cache) = &mut self.review_cache {
                    cache.update(
                        discord_token,
                        stream,
                        &review,
                        self.recording_match_complete,
                        &clocks,
                    );
                }
                if let Ok(mut cache) = self.prepared.lock() {
                    cache.insert(
                        stream,
                        review.clone(),
                        self.recording_match_status(),
                        clocks,
                    );
                }
            }
        }
        review.prefer_verified_pulls();
        Ok(review)
    }

    fn saved_recording_clocks(
        &self,
        access: &crate::guild::Access,
        review: &mut Review,
        preferred: Option<&Pull>,
        previous: &[(
            crate::content_alignment::Key,
            crate::content_alignment::RecordingClock,
        )],
    ) -> Vec<(
        crate::content_alignment::Key,
        crate::content_alignment::RecordingClock,
    )> {
        let deadline = Instant::now() + Duration::from_secs(5);
        prepared::clocks(
            review,
            preferred,
            self.recording_auth_epoch,
            |key, pulls| {
                let fallback = || {
                    previous
                        .iter()
                        .find(|(saved, clock)| {
                            saved.same_recording_report(key) && clock.alignment(key).is_some()
                        })
                        .map(|(_, clock)| clock.clone())
                };
                if Instant::now() >= deadline || self.cancel.load(Ordering::Relaxed) {
                    return crate::content_alignment::RecordingLookup::Unavailable(fallback());
                }
                match crate::content_alignment::recording_clock(access, key, pulls, &self.cancel) {
                    crate::content_alignment::RecordingLookup::Unavailable(_) => {
                        crate::content_alignment::RecordingLookup::Unavailable(fallback())
                    }
                    state => state,
                }
            },
        )
    }

    pub(crate) fn refresh_content_timing(
        &mut self,
        access: &crate::guild::Access,
        stream: &Stream,
        mut review: Review,
    ) -> Result<Review, String> {
        let previous = self
            .prepared
            .lock()
            .ok()
            .and_then(|cache| cache.for_display(stream))
            .map(|entry| entry.clocks)
            .unwrap_or_default();
        let clocks = self.saved_recording_clocks(access, &mut review, None, &previous);
        check_cancelled(&self.cancel)?;
        if let Some(cache) = &mut self.review_cache {
            cache.update_clocks(access, stream, &clocks);
        }
        if let Ok(mut cache) = self.prepared.lock() {
            cache.refresh_clocks(stream, review.clone(), clocks);
        }
        Ok(review)
    }

    pub(crate) fn save_samples(
        &mut self,
        access: &crate::guild::Access,
        stream: &Stream,
        samples: crate::content_alignment::sampling::Snapshot,
    ) -> Result<(), String> {
        access.check()?;
        check_cancelled(&self.cancel)?;
        if let Some(cache) = self.review_cache.as_mut() {
            cache.update_samples(access, stream, &samples);
        }
        if let Ok(mut cache) = self.prepared.lock() {
            cache.set_samples(stream, samples);
        }
        Ok(())
    }

    fn restore_review_cache(&mut self, access: &crate::guild::Access, stream: &Stream) {
        let capability = self.content_capability();
        if self.review_cache.is_none() {
            if let Some((config, session)) = self.config.as_ref().zip(self.session.as_ref()) {
                self.review_cache = persistent::Cache::load(config, session, access);
                if let Some(disk) = &self.review_cache {
                    if let Ok(mut cache) = self.prepared.lock() {
                        disk.hydrate(
                            &mut cache,
                            capability.as_ref(),
                            self.recording_auth_epoch,
                            access,
                        );
                    }
                }
            }
        }
        if let Some(disk) = &self.review_cache {
            if let Ok(mut cache) = self.prepared.lock() {
                if cache.for_display(stream).is_none() {
                    disk.restore_stream(
                        stream,
                        &mut cache,
                        capability.as_ref(),
                        self.recording_auth_epoch,
                        access,
                    );
                }
            }
        }
    }

    fn recording_content_capability(
        &self,
        _stream: &Stream,
    ) -> Option<crate::content_alignment::Capability> {
        self.content_capability()
    }

    pub(crate) fn content_capability(&self) -> Option<crate::content_alignment::Capability> {
        self.config
            .as_ref()?
            .content_alignment
            .clone()
            .filter(|capability| capability.valid())
    }
    pub(crate) fn review_report(
        &mut self,
        access: &crate::guild::Access,
        stream: &Stream,
        code: &str,
    ) -> Result<Review, String> {
        if !report_code(code) {
            return Err("Enter a Warcraft Logs report link or code.".into());
        }
        self.load_review(access, stream, true, None, Some(code))
    }
    fn review_explicit_report(&mut self, replay: Replay, code: &str) -> Result<Review, String> {
        self.recording_match_complete = false;
        let data = self.query("query($code:String!){reportData{report(code:$code){code startTime fights{id encounterID difficulty name kill lastPhase lastPhaseIsIntermission fightPercentage startTime endTime friendlyPlayers}}}}",json!({"code":code}))?;
        let report = &data["reportData"]["report"];
        let pulls = map_explicit_report_pulls(report, code)?;
        let complete_reports = complete_fight_list(report)
            .then(|| code.to_owned())
            .into_iter()
            .collect();
        // Explicit report selection may include unrelated unsupported/partial
        // encounters. Valid selected pulls remain usable; this never establishes
        // a complete no-match or permits automatic recording removal.
        check_cancelled(&self.cancel)?;
        Ok(Review {
            complete_reports,
            alternative_pulls: Default::default(),
            replay,
            pulls,
            content_capability: None,
            content_timing: HashMap::new(),
            pov: Default::default(),
        })
    }

    pub fn cooldown_preferences(&self) -> defensives::Preferences {
        let mut preferences = self.cooldowns.clone().unwrap_or_default();
        preferences.catalog = self.cooldown_catalog.snapshot();
        preferences
    }

    fn load_cooldown_preferences(
        &mut self,
        discord_token: &crate::guild::Access,
    ) -> Result<(), String> {
        check_cancelled(&self.cancel)?;
        let http = &self.http;
        let cancel = &self.cancel;
        #[cfg(test)]
        let requests = &mut self.requests;
        self.cooldown_catalog.refresh(Instant::now(), || {
            let endpoint = discord_token.endpoint("/v1/cooldowns/catalog")?;
            #[cfg(test)]
            {
                requests.catalogue += 1;
            }
            let response = while_current(cancel, || {
                http.get(endpoint)
                    .bearer_auth(discord_token.secret())
                    .timeout(Duration::from_secs(5))
                    .send()
            })?
            .map_err(|_| "The cooldown catalogue is unavailable.")?;
            if !response.status().is_success() {
                return Err("The cooldown catalogue is unavailable.".into());
            }
            let bytes = while_current(cancel, || {
                download::read_response(
                    response,
                    defensives::MAX_CATALOG_BYTES,
                    "Cooldown catalogue",
                )
            })??;
            defensives::Catalog::parse(&bytes)
        });
        check_cancelled(&self.cancel)?;
        self.restore_cooldown_preferences()?;
        self.cooldown_catalog_pending = false;
        self.cooldowns.as_mut().unwrap().catalog = self.cooldown_catalog.snapshot();
        if let Ok(mut cache) = self.prepared.lock() {
            cache.preferences = self.cooldown_preferences();
        }
        Ok(())
    }

    // Local rules are needed immediately; catalogue refresh belongs to events.
    fn restore_cooldown_preferences(&mut self) -> Result<(), String> {
        if self.cooldowns.is_none() {
            self.cooldown_catalog_pending = true;
            let account = &self
                .config
                .as_ref()
                .ok_or("Sign in to load cooldown filters.")?
                .user_id;
            self.cooldowns = Some(while_current(&self.cancel, || {
                defensives::Preferences::load(account)
            })??);
        }
        if let Ok(mut cache) = self.prepared.lock() {
            cache.preferences = self.cooldown_preferences();
        }
        Ok(())
    }

    pub fn save_cooldown_preferences(
        &mut self,
        discord_token: &crate::guild::Access,
        mut preferences: defensives::Preferences,
    ) -> Result<defensives::Preferences, String> {
        check_cancelled(&self.cancel)?;
        let expected_account = self.config.as_ref().map(|config| config.user_id.clone());
        // The caller has validated this current Discord token. If it is the same
        // account-bound token used to load the editor, a protected local save
        // needs no server, catalogue, or WCL request.
        if self.cooldowns.is_none()
            || self.config.is_none()
            || !self
                .config_stamp
                .as_ref()
                .is_some_and(|stamp| stamp.matches(discord_token))
        {
            self.configure(discord_token, true)?;
            if expected_account.as_ref().is_some_and(|account| {
                self.config
                    .as_ref()
                    .is_none_or(|config| &config.user_id != account)
            }) {
                return Err("Your account changed. Reopen the cooldown editor.".into());
            }
            self.load_cooldown_preferences(discord_token)?;
        }
        preferences.catalog = self.cooldown_catalog.snapshot();
        let account = &self
            .config
            .as_ref()
            .ok_or("Sign in to save cooldown filters.")?
            .user_id;
        while_current(&self.cancel, || preferences.save(account))??;
        // Raw cached coverage survives visibility, category and tracking edits.
        self.cooldowns = Some(preferences.clone());
        if let Ok(mut cache) = self.prepared.lock() {
            cache.preferences = preferences.clone();
        }
        Ok(preferences)
    }

    pub fn events(
        &mut self,
        discord_token: &crate::guild::Access,
        pull: &Pull,
        kind: EventKind,
    ) -> Result<Vec<RaidEvent>, String> {
        let deadline = Instant::now() + EVENT_FETCH_BUDGET;
        let events = self.events_exact(discord_token, pull, kind, deadline)?;
        if !events.is_empty() {
            return Ok(events);
        }
        // Empty deaths/cooldowns can be legitimate. Only try rows which WCL
        // explicitly identifies as the exact same encounter in this report.
        // Keep each response cached under its real fight ID and never borrow
        // another report's clock or another fight's events.
        let Some((_, report)) = self.reports.get(&pull.report) else {
            return Ok(events);
        };
        let report = report.clone();
        for alternative in exact_duplicate_pulls(&report, pull)? {
            let events = self.events_exact(discord_token, &alternative, kind, deadline)?;
            if !events.is_empty() {
                return Ok(events);
            }
        }
        Ok(events)
    }

    fn events_exact(
        &mut self,
        discord_token: &crate::guild::Access,
        pull: &Pull,
        kind: EventKind,
        _deadline: Instant,
    ) -> Result<Vec<RaidEvent>, String> {
        self.configure(discord_token, true)?;
        self.access_token()?;
        if self.cooldowns.is_none() || self.cooldown_catalog_pending {
            self.load_cooldown_preferences(discord_token)?;
        }
        if kind == EventKind::Boss {
            return self.boss_events(discord_token, pull);
        }
        let preferences = self.cooldown_preferences();
        let wanted = if kind == EventKind::Defensives {
            EventCoverage::requested(&preferences)
        } else {
            EventCoverage::default()
        };
        let disk_key = data_cache::pull_key(
            match kind {
                EventKind::Deaths => "deaths-v1",
                EventKind::Defensives => "cooldowns-v1",
                EventKind::Boss => "boss-v1",
            },
            pull,
        );
        let key = (pull.report.clone(), pull.id, kind);
        let bounds = (pull.start_ms, pull.end_ms);
        self.events.retain(|_, entry| {
            entry.at.elapsed()
                < if entry.raw.is_empty() {
                    Duration::from_secs(30)
                } else {
                    EVENT_TTL
                }
        });
        let cached = self
            .events
            .get(&key)
            .filter(|entry| entry.bounds == bounds && entry.coverage.merge(&wanted).is_bounded())
            .cloned();
        let cached = cached.or_else(|| {
            self.cached_data::<SavedEvents>(discord_token, &disk_key)
                .and_then(|saved| saved.restore(pull, kind))
                .filter(|entry| entry.coverage.merge(&wanted).is_bounded())
        });
        let missing = wanted.missing(
            &cached
                .as_ref()
                .map(|entry| entry.coverage.clone())
                .unwrap_or_default(),
        );
        let queries = if kind == EventKind::Deaths && cached.is_none() {
            vec![("Deaths", None)]
        } else {
            missing.queries()
        };
        if queries.is_empty() {
            discord_token.check()?;
            check_cancelled(&self.cancel)?;
            let visible = cached
                .as_ref()
                .map_or_else(Vec::new, |entry| entry.render(&preferences));
            if let Some(entry) = cached {
                cache_events(&mut self.events, key, entry);
            }
            return Ok(visible);
        }
        // Brick Server holds the pull's events (catalogue spells for everyone, plus
        // this member's personal spells on request); this desktop never pages WCL.
        let catalogue: BTreeSet<u64> = preferences.catalog.spells().map(|spell| spell.id).collect();
        let personal: Vec<u64> = wanted
            .casts
            .union(&wanted.buffs)
            .filter(|id| !catalogue.contains(id))
            .copied()
            .collect();
        let body = self.live_events(discord_token, pull, &personal)?;
        check_cancelled(&self.cancel)?;
        let master = Arc::new(MasterData::parse(&body["masterData"])?);
        let ids = |kind: &str| -> BTreeSet<u64> {
            body["coverage"][kind]
                .as_array()
                .map(|ids| ids.iter().filter_map(Value::as_u64).collect())
                .unwrap_or_default()
        };
        let coverage = if kind == EventKind::Deaths {
            EventCoverage::default()
        } else {
            EventCoverage {
                casts: ids("casts"),
                buffs: ids("buffs"),
            }
        };
        let rows: Vec<Value> = if kind == EventKind::Deaths {
            body["deaths"].as_array().cloned().unwrap_or_default()
        } else {
            ["casts", "buffs"]
                .iter()
                .flat_map(|kind| body[*kind].as_array().cloned().unwrap_or_default())
                .collect()
        };
        if rows.len() > MAX_PULL_EVENTS {
            return Err("This pull has too many events to display. Try Deaths.".into());
        }
        let raw = rows
            .chunks(MAX_EVENT_PAGE_ROWS)
            .map(|page| {
                map_event_page(
                    &Value::Array(page.to_vec()),
                    &master,
                    pull,
                    kind,
                    &coverage,
                    &preferences,
                )
            })
            .collect::<Result<Vec<_>, _>>()?
            .concat();
        let entry = CachedEvents {
            at: Instant::now(),
            bounds,
            coverage,
            raw: Arc::new(raw),
        };
        let visible = entry.render(&preferences);
        // Publish only complete successful extensions; failures retain old coverage.
        discord_token.check()?;
        check_cancelled(&self.cancel)?;
        self.cache_data(
            discord_token,
            disk_key,
            &SavedEvents {
                coverage: entry.coverage.clone(),
                raw: (*entry.raw).clone(),
            },
        );
        discord_token.check()?;
        check_cancelled(&self.cancel)?;
        cache_events(&mut self.events, key, entry);
        Ok(visible)
    }

    /// The pull's boss casts and phase changes, as Brick Server archived them from
    /// the pull's own log. Fetched once per pull; nothing here is inferred.
    fn boss_events(
        &mut self,
        discord_token: &crate::guild::Access,
        pull: &Pull,
    ) -> Result<Vec<RaidEvent>, String> {
        let disk_key = data_cache::pull_key("boss-v1", pull);
        let key = (pull.report.clone(), pull.id, EventKind::Boss);
        let bounds = (pull.start_ms, pull.end_ms);
        let cached = self
            .events
            .get(&key)
            .filter(|entry| entry.bounds == bounds && entry.at.elapsed() < EVENT_TTL)
            .cloned()
            .or_else(|| {
                self.cached_data::<SavedEvents>(discord_token, &disk_key)
                    .and_then(|saved| saved.restore(pull, EventKind::Boss))
            });
        if let Some(entry) = cached {
            let visible = (*entry.raw).clone();
            cache_events(&mut self.events, key, entry);
            return Ok(visible);
        }
        let body = self.live_boss(discord_token, pull)?;
        check_cancelled(&self.cancel)?;
        let raw = map_boss_events(&body, pull)?;
        let entry = CachedEvents {
            at: Instant::now(),
            bounds,
            coverage: EventCoverage::default(),
            raw: Arc::new(raw),
        };
        discord_token.check()?;
        check_cancelled(&self.cancel)?;
        self.cache_data(
            discord_token,
            disk_key,
            &SavedEvents {
                coverage: EventCoverage::default(),
                raw: (*entry.raw).clone(),
            },
        );
        let visible = (*entry.raw).clone();
        cache_events(&mut self.events, key, entry);
        Ok(visible)
    }

    fn review_replay(
        &mut self,
        access: Option<&crate::guild::Access>,
        replay: Replay,
        pov: &[String],
    ) -> Result<Review, String> {
        self.recording_match_complete = false;
        check_cancelled(&self.cancel)?;
        if replay.available_seconds == 0 || replay.available_seconds > 7 * 86400 {
            return Err("The replay isn't available yet.".into());
        }
        let Ok(start) = replay.start_ms() else {
            return Ok(Review {
                complete_reports: Default::default(),
                alternative_pulls: Default::default(),
                replay,
                pulls: Vec::new(),
                content_capability: None,
                content_timing: HashMap::new(),
                pov: Default::default(),
            });
        };
        let end = start
            .checked_add(replay.available_seconds as i64 * 1000)
            .ok_or("The recording's date range is unavailable.")?;
        let window =
            report_window(start, end).ok_or("The recording's date range is unavailable.")?;
        if !self
            .directory
            .as_ref()
            .is_some_and(|directory| directory.covers(window))
        {
            let access = access.ok_or("Sign in to Brick to see this raid's pulls.")?;
            // Brick Server answers from its archive (or fetches once for the
            // guild); this desktop never lists or polls guild reports itself.
            let listed = self.live_reports(access, window)?;
            check_cancelled(&self.cancel)?;
            let mut reports = Vec::with_capacity(listed.len());
            for report in listed {
                if let Some(code) = report["code"].as_str().filter(|code| report_code(code)) {
                    reports.push(json!({"code":code,"startTime":report["startTime"],"endTime":report["endTime"],
                        "players":report["players"]}));
                    self.reports
                        .insert(code.to_owned(), (Instant::now(), report.clone()));
                }
            }
            self.directory = Some(ReportDirectory {
                window,
                loaded_at: Instant::now(),
                reports,
            });
        }
        // The existing matcher tolerates unavailable or malformed individual
        // reports for playback. They cannot establish a completed no-match.
        let mut complete = self
            .directory
            .as_ref()
            .unwrap()
            .reports
            .iter()
            .all(|report| {
                report["code"].as_str().is_some_and(report_code)
                    && number_ms(&report["startTime"])
                        .zip(number_ms(&report["endTime"]))
                        .is_some_and(|(start, end)| start > 0 && end >= start)
            });
        let mut reports: Vec<_> = self
            .directory
            .as_ref()
            .unwrap()
            .reports
            .iter()
            .filter(|report| {
                number_ms(&report["startTime"]).is_some_and(|s| s < end)
                    && number_ms(&report["endTime"]).is_some_and(|e| e > start)
            })
            .cloned()
            .collect();
        // Prefer the reports the streamer logged in. Without a confirmed one,
        // every overlapping report stays and the viewer sees the doubt.
        let pov_match = pov_match(&reports, pov);
        // Pulls the streamer's own reports miss (their logger left the raid or
        // stopped logging) come from any other guild report of the same raid.
        let mut fillers = Vec::new();
        if pov_match == PovMatch::Confirmed {
            let (own, others): (Vec<_>, Vec<_>) = reports
                .into_iter()
                .partition(|report| report_lists(report, pov) == Some(true));
            let raiders = raid_roster(&own);
            fillers = others
                .into_iter()
                .filter(|report| same_raid(report, &raiders))
                .collect();
            reports = own;
        }
        if reports.len() + fillers.len() > 20 {
            return Err(
                "Too many overlapping reports to match this broadcast automatically.".into(),
            );
        }
        self.reports
            .retain(|_, (at, _)| at.elapsed() < Duration::from_secs(120));
        let mut pulls: Vec<Pull> = Vec::new();
        let mut own_pulls = 0;
        let mut complete_reports = BTreeSet::new();
        let own_reports = reports.len();
        for (position, report) in reports.into_iter().chain(fillers).enumerate() {
            check_cancelled(&self.cancel)?;
            if position == own_reports {
                own_pulls = pulls.len();
            }
            let code = report["code"]
                .as_str()
                .filter(|s| report_code(s))
                .ok_or("Invalid Warcraft Logs report.")?;
            if !self.reports.contains_key(code) {
                complete = false;
                continue;
            }
            let report = &self.reports[code].1;
            let report_complete = complete_fight_list(report);
            complete &= report_complete;
            if report_complete {
                complete_reports.insert(code.to_owned());
            }
            let mapped = map_pulls(report, &replay)?;
            if position < own_reports {
                // A logger who left the raid keeps logging whatever they do
                // next. Those pulls are not the streamer's.
                pulls.extend(mapped.into_iter().filter(|pull| {
                    pov_match != PovMatch::Confirmed || pull_lists(report, pull, pov)
                }));
            } else {
                // A filler pull overlapping one of the streamer's pulls is that
                // pull seen by another logger (or a different group's attempt).
                let (own, _) = pulls.split_at(own_pulls);
                let gaps: Vec<_> = mapped
                    .into_iter()
                    .filter(|pull| {
                        !own.iter()
                            .any(|mine| pull.start_ms < mine.end_ms && mine.start_ms < pull.end_ms)
                    })
                    .collect();
                pulls.extend(gaps);
            }
        }
        let unique = same_report_pulls(pulls);
        check_cancelled(&self.cancel)?;
        self.recording_match_complete = complete;
        Ok(Review {
            complete_reports,
            alternative_pulls: Default::default(),
            content_capability: None,
            content_timing: HashMap::new(),
            pov: pov_match,
            replay,
            pulls: unique,
        })
    }
}

/// The names a broadcast can be recognised by in a report's player list: the
/// member's display name (usually their Discord nickname) and the characters
/// they listed in their profile.
pub(crate) fn pov_names(stream: &Stream) -> Vec<String> {
    let mut names: Vec<String> = std::iter::once(stream.name.as_str())
        .chain(stream.characters.iter().map(String::as_str))
        .map(str::trim)
        .filter(|name| name.chars().count() >= 2 && name.chars().count() <= 64)
        .map(str::to_owned)
        .collect();
    names.dedup();
    names
}

fn character_key(name: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    // "Name-Realm" and "Name (Realm)" compare as the character's name.
    let name = name.split(['-', '(']).next().unwrap_or("").trim();
    name.nfc().collect::<String>().to_lowercase()
}

/// A name recognises a character when both read the same, or when one is the
/// start of the other with at least four letters ("Humi" for "Humisenx").
fn names_match(pov: &str, player: &str) -> bool {
    let (pov, player) = (character_key(pov), character_key(player));
    if pov.is_empty() || player.is_empty() {
        return false;
    }
    pov == player
        || (pov.chars().count() >= 4 && player.starts_with(&pov))
        || (player.chars().count() >= 4 && pov.starts_with(&player))
}

/// `None` when the report carries no player list (an archive from before the
/// server kept one); otherwise whether one of the POV's names logged in it.
fn report_lists(report: &Value, pov: &[String]) -> Option<bool> {
    let players = report["players"]
        .as_array()
        .filter(|players| !players.is_empty() && players.len() <= 500)?;
    Some(players.iter().any(|player| {
        player["name"]
            .as_str()
            .is_some_and(|name| pov.iter().any(|own| names_match(own, name)))
    }))
}

/// Whether the streamer took part in a pull. Pulls without attendance, or
/// whose attendance the report's player list can't name, decide nothing.
fn pull_lists(report: &Value, pull: &Pull, pov: &[String]) -> bool {
    let Some(friendly) = &pull.friendly_players else {
        return true;
    };
    let Some(players) = report["players"]
        .as_array()
        .filter(|players| !players.is_empty() && players.len() <= 500)
    else {
        return true;
    };
    let names: Vec<&str> = friendly
        .iter()
        .filter_map(|id| {
            players
                .iter()
                .find(|player| player["id"].as_u64() == Some(*id))
                .and_then(|player| player["name"].as_str())
        })
        .collect();
    names.is_empty()
        || names
            .iter()
            .any(|name| pov.iter().any(|own| names_match(own, name)))
}

/// Every character listed in the streamer's own reports.
fn raid_roster(reports: &[Value]) -> std::collections::HashSet<String> {
    reports
        .iter()
        .filter_map(|report| {
            report["players"]
                .as_array()
                .filter(|players| players.len() <= 500)
        })
        .flatten()
        .filter_map(|player| player["name"].as_str())
        .map(character_key)
        .filter(|name| !name.is_empty())
        .collect()
}

/// Another guild report belongs to the streamer's raid when at least half of
/// its (or the roster's, if smaller) characters are in that raid's roster. A
/// report without a player list decides nothing, so it may fill gaps too.
fn same_raid(report: &Value, roster: &std::collections::HashSet<String>) -> bool {
    let Some(players) = report["players"]
        .as_array()
        .filter(|players| !players.is_empty() && players.len() <= 500)
    else {
        return true;
    };
    let names: std::collections::HashSet<_> = players
        .iter()
        .filter_map(|player| player["name"].as_str())
        .map(character_key)
        .filter(|name| !name.is_empty())
        .collect();
    let shared = names.iter().filter(|name| roster.contains(*name)).count();
    !names.is_empty() && !roster.is_empty() && shared * 2 >= names.len().min(roster.len())
}

fn pov_match(reports: &[Value], pov: &[String]) -> PovMatch {
    let listed: Vec<_> = reports
        .iter()
        .map(|report| report_lists(report, pov))
        .collect();
    if pov.is_empty() || listed.iter().all(Option::is_none) {
        PovMatch::Unknown
    } else if listed.contains(&Some(true)) {
        PovMatch::Confirmed
    } else {
        PovMatch::Unconfirmed
    }
}

// Match the validation used by map_pulls so skipped, malformed boss rows
// never turn a partial successful review into a removal decision.
fn complete_fight_list(report: &Value) -> bool {
    report["fights"].as_array().is_some_and(|fights| {
        fights.len() <= 5000
            && fights.iter().all(|fight| {
                if fight["encounterID"].as_u64() == Some(0)
                    || fight["difficulty"].as_u64() == Some(10)
                {
                    return true;
                }
                fight["encounterID"].as_u64().is_some_and(|id| id > 0)
                    && fight["id"].as_u64().is_some_and(|id| id > 0)
                    && fight["difficulty"]
                        .as_u64()
                        .is_some_and(|difficulty| (1..=5).contains(&difficulty))
                    && number_ms(&fight["startTime"])
                        .zip(number_ms(&fight["endTime"]))
                        .is_some_and(|(start, end)| end > start)
                    && fight["name"]
                        .as_str()
                        .is_some_and(|name| !name.is_empty() && name.len() <= 300)
            })
    })
}

fn map_explicit_report_pulls(report: &Value, code: &str) -> Result<Vec<Pull>, String> {
    if report["code"].as_str() != Some(code) {
        return Err("This Warcraft Logs report identity changed.".into());
    }
    // The ordinary positive-match path already tolerates unrelated malformed
    // rows. Preserve that behavior for a user-selected report, without weakening
    // complete_fight_list, which protects negative/no-log cleanup decisions.
    map_report_pulls(report, None)
}

pub fn map_pulls(report: &Value, replay: &Replay) -> Result<Vec<Pull>, String> {
    if replay.available_seconds > 7 * 86400 {
        return Err("Invalid replay duration.".into());
    }
    let start = replay.start_ms()?;
    let end = start
        .checked_add(replay.available_seconds as i64 * 1000)
        .ok_or("Invalid replay duration.")?;
    map_report_pulls(report, Some((start, end)))
}
fn exact_duplicate_pulls(report: &Value, pull: &Pull) -> Result<Vec<Pull>, String> {
    if report["code"].as_str() != Some(pull.report.as_str())
        || number_ms(&report["startTime"]) != Some(pull.report_start_ms)
    {
        return Ok(Vec::new());
    }
    let fights = report["fights"]
        .as_array()
        .filter(|rows| rows.len() <= 5000)
        .ok_or("Invalid Warcraft Logs fight list.")?;
    let mut alternatives = Vec::new();
    for fight in fights {
        if fight["id"].as_u64() == Some(pull.id)
            || fight["encounterID"].as_u64() != Some(pull.encounter)
            || fight["difficulty"].as_u64().unwrap_or(0) != pull.difficulty
            || number_ms(&fight["startTime"]) != Some(pull.start_ms - pull.report_start_ms)
            || number_ms(&fight["endTime"]) != Some(pull.end_ms - pull.report_start_ms)
        {
            continue;
        }
        let mut single = report.clone();
        single["fights"] = json!([fight]);
        alternatives.extend(map_report_pulls(&single, None)?);
        if alternatives.len() == 3 {
            break;
        }
    }
    Ok(alternatives)
}

/// Cross-report choices refer to one physical pull only when both bounds agree.
/// Within a report, only identical bounds can alias a different fight ID.
pub(crate) fn equivalent_pull(left: &Pull, right: &Pull) -> bool {
    left.encounter == right.encounter
        && left.difficulty == right.difficulty
        && left.start_ms.abs_diff(right.start_ms) <= 3_000
        && left.end_ms.abs_diff(right.end_ms) <= 3_000
        && (left.report != right.report
            || (left.start_ms == right.start_ms && left.end_ms == right.end_ms))
}

// Same-report duplicates keep the lowest fight ID. Cross-report candidates must
// survive until their own clocks are known, including through encrypted caches.
fn same_report_pulls(mut pulls: Vec<Pull>) -> Vec<Pull> {
    // Compare the report codes in place: this order is recomputed whenever a
    // review's timing changes, and a key that owns them copies each one.
    pulls.sort_by(|a, b| {
        (a.start_ms, a.report.as_str(), a.id).cmp(&(b.start_ms, b.report.as_str(), b.id))
    });
    let mut seen = std::collections::HashSet::new();
    let first: Vec<bool> = pulls
        .iter()
        .map(|pull| {
            seen.insert((
                pull.report.as_str(),
                pull.encounter,
                pull.difficulty,
                pull.start_ms,
                pull.end_ms,
            ))
        })
        .collect();
    drop(seen);
    let mut first = first.into_iter();
    pulls.retain(|_| first.next().unwrap_or(true));
    pulls
}

fn duplicate_pull(left: &Pull, right: &Pull) -> bool {
    left.report != right.report
        && equivalent_pull(left, right)
        && left.start_ms.abs_diff(right.start_ms) < 3_000
        && left.end_ms.abs_diff(right.end_ms) < 3_000
}

fn partition_pulls<R: Ord + Default + Copy>(
    pulls: Vec<Pull>,
    verified: impl Fn(&Pull) -> R,
) -> (Vec<Pull>, Vec<Pull>) {
    // Freeze groups before considering clocks: choosing a different logger must
    // not join a chain of overlapping bounds that describe different pulls.
    let mut groups: Vec<Vec<Pull>> = Vec::new();
    for pull in same_report_pulls(pulls) {
        let matches: Vec<_> = groups
            .iter()
            .enumerate()
            .rev()
            .take_while(|(_, group)| group[0].start_ms > pull.start_ms.saturating_sub(3_000))
            .filter(|(_, group)| duplicate_pull(&group[0], &pull))
            .map(|(index, _)| index)
            .collect();
        if matches.len() == 1
            && groups[matches[0]]
                .iter()
                .all(|old| old.report != pull.report)
        {
            groups[matches[0]].push(pull);
        } else {
            groups.push(vec![pull]);
        }
    }
    let chosen: Vec<_> = groups
        .iter()
        .enumerate()
        .map(|(index, group)| {
            group
                .iter()
                .enumerate()
                .filter(|(_, pull)| {
                    verified(pull) > R::default()
                        && group
                            .iter()
                            .all(|old| old.report == pull.report || duplicate_pull(old, pull))
                        && {
                            // Every group member starts within 3s of its first
                            // row. Only nearby groups can make this choice ambiguous.
                            let begin = groups.partition_point(|g| {
                                g[0].start_ms <= pull.start_ms.saturating_sub(6_000)
                            });
                            let end = groups.partition_point(|g| {
                                g[0].start_ms < pull.start_ms.saturating_add(3_000)
                            });
                            !groups[begin..end]
                                .iter()
                                .enumerate()
                                .any(|(other, candidates)| {
                                    begin + other != index
                                        && candidates.iter().any(|old| duplicate_pull(old, pull))
                                })
                        }
                })
                .max_by_key(|(i, pull)| (verified(pull), std::cmp::Reverse(*i)))
                .map_or(0, |(i, _)| i)
        })
        .collect();
    let mut visible = Vec::new();
    let mut alternatives = Vec::new();
    for (group, chosen) in groups.into_iter().zip(chosen) {
        for (index, pull) in group.into_iter().enumerate() {
            if index == chosen {
                visible.push(pull);
            } else {
                alternatives.push(pull);
            }
        }
    }
    // Frozen groups already follow chronological first-observed bounds. A
    // logger's small timestamp shift must not renumber neighboring pulls.
    (visible, alternatives)
}

pub(super) fn canonical_pulls(pulls: Vec<Pull>) -> Vec<Pull> {
    partition_pulls(pulls, |_| false).0
}

fn map_report_pulls(report: &Value, range: Option<(i64, i64)>) -> Result<Vec<Pull>, String> {
    let code = report["code"]
        .as_str()
        .filter(|s| report_code(s))
        .ok_or("Invalid Warcraft Logs report.")?;
    let start = number_ms(&report["startTime"]).ok_or("Invalid Warcraft Logs report timing.")?;
    let fights = report["fights"]
        .as_array()
        .filter(|f| f.len() <= 5000)
        .ok_or("Invalid Warcraft Logs fight list.")?;
    let mut pulls = Vec::new();
    for fight in fights {
        let Some(encounter) = fight["encounterID"].as_u64().filter(|id| *id > 0) else {
            continue;
        };
        let Some(id) = fight["id"].as_u64().filter(|id| *id > 0) else {
            continue;
        };
        let Some(offset) = number_ms(&fight["startTime"]).filter(|v| *v >= 0) else {
            continue;
        };
        let Some(stop) = number_ms(&fight["endTime"]).filter(|v| *v > offset) else {
            continue;
        };
        let (Some(pull_start), Some(pull_end)) =
            (start.checked_add(offset), start.checked_add(stop))
        else {
            continue;
        };
        // Never clamp an uncovered pull to the start of a different recording.
        if range.is_some_and(|(replay_start, end)| pull_start < replay_start || pull_start >= end) {
            continue;
        }
        let Some(name) = fight["name"]
            .as_str()
            .filter(|v| !v.is_empty() && v.len() <= 300)
        else {
            continue;
        };
        pulls.push(Pull {
            report: code.to_owned(),
            id,
            encounter,
            difficulty: fight["difficulty"].as_u64().unwrap_or(0),
            friendly_players: parse_friendly_players(&fight["friendlyPlayers"]),
            report_start_ms: start,
            remaining: fight["fightPercentage"]
                .as_f64()
                .filter(|n| n.is_finite() && (0.0..=100.0).contains(n)),
            name: name.chars().filter(|c| !c.is_control()).collect(),
            kill: fight["kill"].as_bool().unwrap_or(false),
            last_phase: fight["lastPhase"]
                .as_u64()
                .filter(|phase| *phase > 0)
                .and_then(|phase| u32::try_from(phase).ok()),
            last_phase_is_intermission: fight["lastPhaseIsIntermission"].as_bool().unwrap_or(false),
            start_ms: pull_start,
            end_ms: pull_end,
            #[cfg(test)]
            seconds: range.map_or(0, |(replay_start, _)| {
                ((pull_start - replay_start) / 1000) as u64
            }),
        });
    }
    Ok(canonical_pulls(pulls))
}

#[cfg(test)]
fn map_events(
    events: &Value,
    master: &Value,
    pull: &Pull,
    kind: EventKind,
    preferences: &defensives::Preferences,
) -> Result<Vec<RaidEvent>, String> {
    map_event_page(
        events,
        &MasterData::parse(master)?,
        pull,
        kind,
        &EventCoverage::selected(preferences),
        preferences,
    )
}
fn map_event_page(
    events: &Value,
    master: &MasterData,
    pull: &Pull,
    kind: EventKind,
    coverage: &EventCoverage,
    preferences: &defensives::Preferences,
) -> Result<Vec<RaidEvent>, String> {
    let entries = events
        .as_array()
        .filter(|events| events.len() <= MAX_EVENT_PAGE_ROWS)
        .ok_or("Invalid Warcraft Logs events.")?;
    let actors = &master.actors;
    let abilities = &master.abilities;
    Ok(entries
        .iter()
        .filter_map(|event| {
            let event_type = event["type"].as_str()?;
            let ability_id = event["abilityGameID"].as_u64().unwrap_or(0);
            if kind == EventKind::Deaths {
                if event_type != "death" {
                    return None;
                }
            } else if !coverage.accepts(ability_id, event_type) {
                return None;
            }
            let at_ms = pull
                .report_start_ms
                .checked_add(number_ms(&event["timestamp"])?)?;
            if at_ms < pull.start_ms || at_ms > pull.end_ms {
                return None;
            }
            let actor_key = if kind == EventKind::Deaths {
                "targetID"
            } else {
                "sourceID"
            };
            let actor_id = event[actor_key].as_u64()?;
            let actor = actors.get(&actor_id)?;
            let name = actor.name.clone();
            if name.is_empty() {
                return None;
            }
            let group = (kind == EventKind::Defensives)
                .then(|| {
                    preferences
                        .classify(ability_id)
                        .or_else(|| {
                            preferences
                                .catalog
                                .spell(ability_id)
                                .map(|spell| spell.group)
                        })
                        .or(Some(DefensiveGroup::Healing))
                })
                .flatten();
            if kind == EventKind::Defensives && group.is_none() {
                return None;
            }
            let target = event["targetID"]
                .as_u64()
                .filter(|id| Some(*id) != event["sourceID"].as_u64())
                .and_then(|id| actors.get(&id))
                .map(|actor| actor.name.clone());
            let ability = abilities
                .get(&ability_id)
                .cloned()
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| {
                    preferences
                        .spell_name(ability_id)
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("Spell {ability_id}"))
                });
            Some(RaidEvent {
                at_ms,
                actor_id,
                observed_buff: event_type == "applybuff",
                actor: name,
                class: actor.class.clone(),
                ability,
                ability_id,
                target,
                target_actor_id: event["targetID"].as_u64(),
                kind,
                group,
                phase: None,
            })
        })
        .collect())
}
/// Maps Brick Server's boss archive for one pull onto timeline events. An ability
/// the log shows being started (`begincast`) is placed at its cast starts; one with
/// only instant casts at its casts. Abilities are matched by name, because one
/// ability is often logged under several spell IDs (a Mythic Sszorak pull logs
/// Mutilate's cast start under one ID and its hit under another). Phase changes
/// keep Warcraft Logs' phase names.
fn map_boss_events(body: &Value, pull: &Pull) -> Result<Vec<RaidEvent>, String> {
    let rows = |name: &str| {
        body[name]
            .as_array()
            .filter(|rows| rows.len() <= MAX_PULL_EVENTS)
            .ok_or("Invalid boss events.")
    };
    let actors: HashMap<u64, (String, String)> = rows("actors")?
        .iter()
        .filter_map(|actor| {
            Some((
                actor["id"].as_u64()?,
                (
                    clean_label(actor["name"].as_str().unwrap_or("")),
                    clean_label(actor["subType"].as_str().unwrap_or("")),
                ),
            ))
        })
        .collect();
    let abilities: HashMap<u64, String> = rows("abilities")?
        .iter()
        .filter_map(|ability| {
            Some((
                ability["gameID"].as_u64()?,
                clean_label(ability["name"].as_str()?),
            ))
        })
        .collect();
    let at = |row: &Value, field: &str| {
        pull.report_start_ms
            .checked_add(number_ms(&row[field])?)
            .filter(|at| *at >= pull.start_ms && *at <= pull.end_ms)
    };
    let casts = rows("casts")?;
    let name = |ability_id: u64| {
        abilities
            .get(&ability_id)
            .cloned()
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| format!("Spell {ability_id}"))
    };
    let started: BTreeSet<String> = casts
        .iter()
        .filter(|row| row["type"] == "begincast")
        .filter_map(|row| row["abilityGameID"].as_u64())
        .map(name)
        .collect();
    let mut events: Vec<RaidEvent> = casts
        .iter()
        .filter_map(|row| {
            let ability_id = row["abilityGameID"].as_u64().filter(|id| *id > 0)?;
            let ability = name(ability_id);
            let wanted = if started.contains(&ability) {
                "begincast"
            } else {
                "cast"
            };
            if row["type"] != wanted {
                return None;
            }
            // Warcraft Logs' environment pseudo-actor is source -1, not a mob.
            let actor_id = row["sourceID"].as_u64()?;
            let (actor, class) = actors
                .get(&actor_id)
                .cloned()
                .filter(|(name, _)| !name.is_empty())?;
            Some(RaidEvent {
                at_ms: at(row, "timestamp")?,
                actor_id,
                observed_buff: false,
                actor,
                class,
                ability,
                ability_id,
                target: None,
                target_actor_id: None,
                kind: EventKind::Boss,
                group: None,
                phase: None,
            })
        })
        .collect();
    let phases: HashMap<u64, (String, bool)> = rows("phases")?
        .iter()
        .filter_map(|phase| {
            Some((
                phase["id"].as_u64()?,
                (
                    clean_label(phase["name"].as_str().unwrap_or("")),
                    phase["isIntermission"].as_bool().unwrap_or(false),
                ),
            ))
        })
        .collect();
    for change in rows("transitions")? {
        let (Some(id), Some(at_ms)) = (change["id"].as_u64(), at(change, "startTime")) else {
            continue;
        };
        // The phase every pull opens in is the timeline's start, not a change.
        if at_ms - pull.start_ms < 1000 {
            continue;
        }
        let (name, intermission) = phases
            .get(&id)
            .cloned()
            .filter(|(name, _)| !name.is_empty())
            .unwrap_or_else(|| (format!("Phase {id}"), false));
        events.push(RaidEvent {
            at_ms,
            actor_id: 0,
            observed_buff: false,
            actor: String::new(),
            class: String::new(),
            ability: name,
            ability_id: 0,
            target: None,
            target_actor_id: None,
            kind: EventKind::Boss,
            group: None,
            phase: Some(PhaseMark { id, intermission }),
        });
    }
    events.sort_by_key(|event| event.at_ms);
    Ok(events)
}

// Count both entries and events: aura-heavy pulls must not multiply the cache
// into hundreds of thousands of independently allocated player/spell labels.
fn cache_events(cache: &mut EventCache, key: (String, u64, EventKind), entry: CachedEvents) {
    if entry.raw.len() > MAX_CACHED_EVENTS {
        return;
    }
    cache.remove(&key);
    let mut rows: usize = cache.values().map(|entry| entry.raw.len()).sum();
    while cache.len() >= 20 || rows.saturating_add(entry.raw.len()) > MAX_CACHED_EVENTS {
        let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, entry)| entry.at)
            .map(|(key, _)| key.clone())
        else {
            break;
        };
        if let Some(removed) = cache.remove(&oldest) {
            rows = rows.saturating_sub(removed.raw.len());
        }
    }
    cache.insert(key, entry);
}

/// WCL often records a cast and its aura application together. Keep the cast
/// once; a buff without a nearby cast stays explicitly identified as an observed
/// application, never as an inferred cast or remaining cooldown. Process after
/// pagination so a cast/application pair split across pages is still collapsed.
fn normalize_cooldown_events(events: &mut Vec<RaidEvent>, preferences: &defensives::Preferences) {
    events.sort_by_key(|event| event.at_ms);
    let mut casts: HashMap<(u64, u64), Vec<i64>> = HashMap::new();
    for event in events
        .iter()
        .filter(|event| event.kind == EventKind::Defensives && !event.observed_buff)
    {
        casts
            .entry((event.actor_id, event.ability_id))
            .or_default()
            .push(event.at_ms);
    }
    events.retain(|event| {
        if !event.observed_buff
            || preferences
                .rule(event.ability_id)
                .is_none_or(|rule| rule.observation != defensives::Observation::CastOrBuff)
        {
            return true;
        }
        let Some(times) = casts.get(&(event.actor_id, event.ability_id)) else {
            return true;
        };
        let index = times.partition_point(|at| *at < event.at_ms.saturating_sub(1500));
        times
            .get(index)
            .is_none_or(|at| *at > event.at_ms.saturating_add(1500))
    });
    let mut seen = std::collections::HashSet::new();
    events.retain(|event| {
        seen.insert((
            event.at_ms,
            event.actor_id,
            event.ability_id,
            event.kind,
            event.observed_buff,
            event.target_actor_id,
        ))
    });
}

fn clean_label(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_control())
        .take(100)
        .collect()
}

fn store(config: &Config) -> Result<Store, String> {
    // WCL authorization belongs to the person, not their current guild. Keep
    // the baseline vault identity across switches; report caches remain scoped.
    Store::new(&format!("{}:{}", config.client_id, config.user_id))
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn random() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}
fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}
fn credential(value: &str) -> bool {
    !value.is_empty() && value.len() <= 8192 && value.bytes().all(|b| (0x21..=0x7e).contains(&b))
}
fn report_code(value: &str) -> bool {
    value.len() == 16 && value.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn valid_video(replay: &Replay) -> bool {
    let id = &replay.video_id;
    let broadcast = &replay.broadcast_id;
    match replay.provider {
        streams::Provider::Twitch => {
            !id.is_empty()
                && id.len() <= 30
                && id.bytes().all(|b| b.is_ascii_digit())
                && !broadcast.is_empty()
                && broadcast.len() <= 30
                && broadcast.bytes().all(|b| b.is_ascii_digit())
        }
        streams::Provider::Youtube => {
            id.len() == 11
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                && broadcast == id
        }
    }
}
fn number_ms(value: &Value) -> Option<i64> {
    value
        .as_f64()
        .filter(|n| n.is_finite() && *n >= 0.0 && *n <= 32_503_680_000_000.0)
        .map(|n| n as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borrowed_pull_lookup_finds_exactly_what_an_owned_key_finds() {
        let mut map: HashMap<(String, u64), u32> = HashMap::new();
        let reports = ["", "a", "ab", "AbCdEfGhIjKlMnOp", "AbCdEfGhIjKlMnOq"];
        for (index, report) in reports.iter().enumerate() {
            for id in [0, 1, u64::MAX] {
                if (index as u64).wrapping_add(id) % 2 == 0 {
                    map.insert((report.to_string(), id), map.len() as u32);
                }
            }
        }
        assert!(map.len() > 4);
        for report in reports.iter().chain(&["b", "AbCdEfGhIjKlMnO"]) {
            for id in [0, 1, 2, u64::MAX] {
                assert_eq!(
                    by_pull(&map, report, id),
                    map.get(&(report.to_string(), id)),
                    "{report}:{id}"
                );
            }
        }
    }

    #[test]
    fn kept_start_times_always_equal_a_fresh_decoding() {
        let texts = [
            "",
            "2026-01-01T00:00:00Z",
            "2026-01-01T00:00:00.250Z",
            "2026-01-01T01:00:00+01:00",
            "2026-01-01 00:00:00",
            "1969-12-31T23:59:59Z",
            "1970-01-01T00:00:00Z",
            "not a time",
            "2026-02-03T04:05:06Z",
        ];
        let mut replay = crate::content_alignment::test_ticket().0;
        // More texts than are kept, twice over and in both directions.
        for text in texts.iter().chain(texts.iter().rev()).chain(&texts) {
            replay.started_at = text.to_string();
            for _ in 0..2 {
                assert_eq!(replay.known_start_ms(), decode_start_ms(text), "{text}");
                assert_eq!(replay.start_ms().ok(), decode_start_ms(text), "{text}");
            }
        }
        assert_eq!(
            decode_start_ms("2026-01-01T00:00:00.250Z"),
            Some(1_767_225_600_250)
        );
        assert_eq!(decode_start_ms("1970-01-01T00:00:00Z"), None);
        replay.started_at = format!("2026-01-01T00:00:00.{}Z", "0".repeat(MAX_KEPT_START));
        assert_eq!(replay.known_start_ms(), decode_start_ms(&replay.started_at));
        replay.started_at.clear();
        assert_eq!(
            replay.start_ms().unwrap_err(),
            "The recording start time is unavailable."
        );
    }

    #[test]
    fn same_report_duplicates_drop_in_the_order_an_owned_key_gives() {
        // The definition `same_report_pulls` must keep.
        fn owned(mut pulls: Vec<Pull>) -> Vec<Pull> {
            pulls.sort_by_key(|p| (p.start_ms, p.report.clone(), p.id));
            let mut seen = std::collections::HashSet::new();
            pulls.retain(|pull| {
                seen.insert((
                    pull.report.clone(),
                    pull.encounter,
                    pull.difficulty,
                    pull.start_ms,
                    pull.end_ms,
                ))
            });
            pulls
        }
        let template = crate::content_alignment::test_ticket().1;
        let mut pulls = Vec::new();
        // A small generator: every mix of report, bounds, boss and fight ID.
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = |modulus: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % modulus
        };
        for index in 0..400 {
            let mut pull = template.clone();
            pull.report = ["ReportA", "ReportB", "Report"][next(3) as usize].into();
            pull.id = next(6) + 1;
            pull.encounter += next(2);
            pull.difficulty += next(2);
            pull.start_ms += next(4) as i64 * 1_000;
            pull.end_ms += next(3) as i64 * 1_000;
            // Tell rows apart that are equal in every compared field.
            pull.name = format!("row {index}");
            pulls.push(pull);
        }
        let expected = owned(pulls.clone());
        let actual = same_report_pulls(pulls.clone());
        assert!(expected.len() > 20 && expected.len() < pulls.len());
        assert_eq!(actual, expected);
        assert!(same_report_pulls(Vec::new()).is_empty());
    }

    #[test]
    fn verified_logger_choice_preserves_chronological_group_numbers() {
        let first = crate::content_alignment::test_ticket().1;
        let mut different = first.clone();
        different.id += 1;
        different.encounter += 1;
        different.start_ms += 1_000;
        different.end_ms += 1_000;
        let mut alternative = first.clone();
        alternative.report = "DifferentReport1".into();
        alternative.id = 1;
        alternative.start_ms += 2_000;
        alternative.end_ms += 2_000;
        let mut candidates = vec![different.clone(), alternative.clone(), first.clone()];
        for verified in [false, true, true, false] {
            let (visible, hidden) =
                partition_pulls(candidates, |p| verified && p.report == alternative.report);
            assert_eq!(visible.len(), 2);
            assert_eq!(
                visible[0].report,
                if verified {
                    alternative.report.clone()
                } else {
                    first.report.clone()
                }
            );
            assert_eq!(visible[1].encounter, different.encounter);
            let groups = crate::stream_widgets::encounter_groups(visible.clone());
            assert_eq!(groups[0].1[0].encounter, first.encounter);
            assert_eq!(groups[1].1[0].encounter, different.encounter);
            candidates = visible.into_iter().chain(hidden).collect();
        }
    }

    #[test]
    fn duplicate_clock_preference_never_bridges_ambiguous_boundaries() {
        let first = crate::content_alignment::test_ticket().1;
        let mut middle = first.clone();
        middle.report = "DifferentReport1".into();
        middle.start_ms += 2_000;
        middle.end_ms += 2_000;
        let mut last = first.clone();
        last.report = "DifferentReport2".into();
        last.start_ms += 4_000;
        last.end_ms += 4_000;
        let mut candidates = vec![last.clone(), middle.clone(), first.clone()];
        for _ in 0..3 {
            let (visible, alternatives) =
                partition_pulls(candidates, |pull| pull.report == middle.report);
            assert_eq!(
                visible
                    .iter()
                    .map(|p| p.report.as_str())
                    .collect::<Vec<_>>(),
                vec![first.report.as_str(), last.report.as_str()]
            );
            assert_eq!(alternatives.len(), 1);
            candidates = visible.into_iter().chain(alternatives).collect();
        }
        let mut nearby_same_report = first.clone();
        nearby_same_report.id += 1;
        nearby_same_report.start_ms += 2_000;
        nearby_same_report.end_ms += 2_000;
        let (visible, _) = partition_pulls(
            vec![first.clone(), nearby_same_report, middle.clone()],
            |p| p.report == middle.report,
        );
        assert_eq!(
            visible.len(),
            3,
            "Ambiguous logger candidates cannot erase distinct report fights"
        );
    }

    #[test]
    fn hidden_candidates_cannot_turn_an_ambiguous_chain_into_unique_navigation() {
        let first = crate::content_alignment::test_ticket().1;
        let mut candidates = vec![first.clone()];
        for (report, delta) in [
            ("DifferentReport1", 2_000),
            ("DifferentReport2", 4_000),
            ("DifferentReport3", 6_000),
        ] {
            let mut pull = first.clone();
            pull.report = report.into();
            pull.start_ms += delta;
            pull.end_ms += delta;
            candidates.push(pull);
        }
        let hidden = candidates[1].clone();
        let last = candidates[3].clone();
        let mut review = Review {
            replay: replay(),
            pulls: vec![],
            alternative_pulls: vec![],
            complete_reports: Default::default(),
            content_capability: None,
            content_timing: HashMap::new(),
            pov: Default::default(),
        };
        for _ in 0..3 {
            (review.pulls, review.alternative_pulls) =
                partition_pulls(candidates, |p| p.report == last.report);
            assert_eq!(review.pulls.len(), 2);
            assert_eq!(review.pulls[1].report, last.report);
            assert!(review.matching_pull(&hidden).is_none());
            assert_eq!(review.matching_pull(&first).unwrap().report, first.report);
            assert_eq!(review.matching_pull(&last).unwrap().report, last.report);
            candidates = review.pull_candidates().cloned().collect();
        }
        (review.pulls, review.alternative_pulls) =
            partition_pulls(vec![first.clone(), hidden.clone()], |_| false);
        assert_eq!(review.matching_pull(&hidden).unwrap().report, first.report);
    }

    #[test]
    fn cross_report_pull_matching_requires_a_unique_fight_but_keeps_exact_identity() {
        let selected = crate::content_alignment::test_ticket().1;
        let mut first = selected.clone();
        first.report = "DifferentReport1".into();
        first.id += 100;
        first.start_ms += 1_250;
        first.end_ms += 1_250;
        let mut second = first.clone();
        second.id += 1;
        second.start_ms = selected.start_ms - 1_000;
        second.end_ms = selected.end_ms - 1_000;
        let mut review = Review {
            complete_reports: Default::default(),
            alternative_pulls: Default::default(),
            replay: replay(),
            pulls: vec![first.clone(), second],
            content_capability: None,
            content_timing: HashMap::new(),
            pov: Default::default(),
        };
        assert!(review.matching_pull(&selected).is_none());
        assert_eq!(review.matching_pull(&first).unwrap().id, first.id);
        review.pulls[1].difficulty += 1;
        assert_eq!(review.matching_pull(&selected).unwrap().id, first.id);
        review.pulls[0].start_ms = selected.start_ms + 3_001;
        assert!(review.matching_pull(&selected).is_none());
    }

    #[test]
    fn incomplete_boss_rows_cannot_establish_no_match_but_trash_and_dungeons_are_not_raids() {
        let mut report = json!({"fights":[{"id":1,"encounterID":1,"difficulty":5,"name":"Boss","startTime":0,"endTime":1000}]});
        assert!(complete_fight_list(&report));
        report["fights"][0]["difficulty"] = Value::Null;
        assert!(!complete_fight_list(&report));
        report["fights"][0]["difficulty"] = json!(5);
        report["fights"][0]["endTime"] = json!(0);
        assert!(!complete_fight_list(&report));
        report["fights"][0]["startTime"] = json!(-1);
        assert!(!complete_fight_list(&report));
        report["fights"][0]["startTime"] = json!(0);
        report["fights"][0]["endTime"] = json!(i64::MAX);
        assert!(!complete_fight_list(&report));
        report["fights"][0]["endTime"] = json!(1000);
        report["fights"][0]["difficulty"] = json!(99);
        assert!(!complete_fight_list(&report));
        report["fights"] =
            json!([{"encounterID":0,"difficulty":null},{"encounterID":1,"difficulty":10}]);
        assert!(complete_fight_list(&report));
        assert!(!complete_fight_list(&Value::Null));
    }

    #[test]
    fn attendance_is_optional_bounded_and_report_scoped() {
        let mut report = json!({"code":"abcdefghABCDEFGH","startTime":1_700_000_000_000i64,"fights":[
            {"id":1,"encounterID":123,"difficulty":5,"name":"Raid boss","startTime":1000,"endTime":21000}
        ]});
        let unknown = map_explicit_report_pulls(&report, "abcdefghABCDEFGH").unwrap();
        assert_eq!(unknown[0].friendly_players, None);
        for value in [json!([3, 1, 3, 2]), json!([])] {
            report["fights"][0]["friendlyPlayers"] = value;
            let pulls = map_explicit_report_pulls(&report, "abcdefghABCDEFGH").unwrap();
            assert_eq!(
                pulls[0].friendly_players,
                parse_friendly_players(&report["fights"][0]["friendlyPlayers"])
            );
        }
        assert_eq!(
            parse_friendly_players(&json!([3, 1, 3, 2])),
            Some(vec![1, 2, 3])
        );
        assert_eq!(parse_friendly_players(&json!([])), None);
        for malformed in [
            Value::Null,
            json!("unknown"),
            json!([0]),
            json!([-1]),
            json!([1.5]),
            json!([true]),
            json!([1, "2"]),
            json!([2147483648u64]),
            json!(vec![1; 101]),
        ] {
            report["fights"][0]["friendlyPlayers"] = malformed;
            let pulls = map_explicit_report_pulls(&report, "abcdefghABCDEFGH").unwrap();
            assert_eq!(pulls.len(), 1, "Attendance never removes a playable pull");
            assert_eq!(pulls[0].friendly_players, None);
        }
        assert_eq!(
            parse_friendly_players(&json!((1..=100).collect::<Vec<_>>()))
                .unwrap()
                .len(),
            100
        );
        let mut cached = serde_json::to_value(&unknown[0]).unwrap();
        cached.as_object_mut().unwrap().remove("friendly_players");
        assert_eq!(
            serde_json::from_value::<Pull>(cached.clone())
                .unwrap()
                .friendly_players,
            None
        );
        cached["friendly_players"] = json!([1, "invalid"]);
        assert_eq!(
            serde_json::from_value::<Pull>(cached)
                .unwrap()
                .friendly_players,
            None
        );
    }

    #[test]
    fn explicit_report_keeps_valid_pulls_without_claiming_complete_unrelated_rows() {
        let report = json!({"code":"abcdefghABCDEFGH","startTime":1_700_000_000_000i64,"fights":[
            {"id":1,"encounterID":123,"difficulty":5,"name":"Raid boss","startTime":1000,"endTime":21000},
            {"id":73,"encounterID":3429,"difficulty":0,"name":"Other encounter","startTime":22000,"endTime":23000},
            {"id":74,"encounterID":3492,"difficulty":5,"name":"Incomplete unrelated fight","startTime":24000,"endTime":null}
        ]});
        assert!(!complete_fight_list(&report));
        let pulls = map_explicit_report_pulls(&report, "abcdefghABCDEFGH").unwrap();
        assert!(pulls
            .iter()
            .any(|pull| pull.id == 1 && pull.difficulty == 5));
        assert!(!pulls.iter().any(|pull| pull.id == 74));
        assert!(map_explicit_report_pulls(&report, "otherreportABCDE").is_err());
        assert!(!complete_fight_list(&report));
    }

    #[test]
    #[ignore = "opt-in normal archived-VOD matcher: protected sessions, counts only"]
    fn live_recording_match_cleanup() {
        assert_eq!(std::env::var("BRICK_WCL_VOD_FILTER").as_deref(), Ok("1"));
        let user = match crate::discord_auth::saved_session_status()
            .expect("Protected login unavailable")
        {
            crate::discord_auth::SessionStatus::Authorized(user) => user,
            crate::discord_auth::SessionStatus::NeedsRefresh => {
                crate::discord_auth::refresh_saved_session().expect("Login refresh unavailable")
            }
            _ => panic!("A current protected login is required"),
        };
        crate::guild::activate(&user.guild_id, &user.user_id);
        let token = crate::discord_auth::current_or_refreshed_access_token()
            .unwrap()
            .unwrap();
        let token = if let Ok(guild) = std::env::var("BRICK_WCL_VOD_FILTER_GUILD") {
            crate::guild::Access::new(
                token.secret().to_owned(),
                guild,
                token.user_id.clone(),
                crate::guild::generation(),
            )
        } else {
            token
        };
        let mut vods = streams::fetch_recordings(&token).unwrap().vods;
        vods.sort_by_key(|vod| vod.started_at.clone());
        let mut client = Client::new().unwrap();
        let started = Instant::now();
        let mut counts = [0usize; 4];
        let mut hidden = std::collections::HashSet::new();
        for vod in &vods {
            let Some((_, end)) = vod.as_stream().replay_range() else {
                continue;
            };
            if end
                > time::OffsetDateTime::now_utc().unix_timestamp() * 1000
                    - crate::recording_filter::GRACE_MS
            {
                continue;
            }
            counts[0] += 1;
            match client.match_recording(&token, &vod.as_stream()) {
                Ok(review) if review.pulls.iter().any(|pull| pull.difficulty != 10) => {
                    counts[1] += 1
                }
                Ok(_) if client.recording_match_complete => {
                    counts[2] += 1;
                    hidden.insert(format!("{}:{}", vod.provider.key(), vod.id));
                }
                _ => counts[3] += 1,
            }
        }
        if let Ok(path) = std::env::var("BRICK_WCL_VOD_KNOWN_TIMINGS") {
            let bytes = std::fs::read(path).unwrap();
            let rows: Vec<Value> = serde_json::from_slice(&bytes).unwrap();
            for row in &rows {
                let key = &row["key"];
                assert!(
                    !hidden.contains(&format!(
                        "{}:{}",
                        key["provider"].as_str().unwrap(),
                        key["videoId"].as_str().unwrap()
                    )),
                    "A known raid recording would be hidden"
                );
            }
            eprintln!("known_timing_measurements_preserved={}", rows.len());
        }
        eprintln!("archive_match total={} checked={} raid={} no_match={} incomplete={} graphql_requests={} elapsed_ms={}", vods.len(),counts[0],counts[1],counts[2],counts[3],client.requests.graphql,started.elapsed().as_millis());
    }

    #[test]
    fn cancelled_request_does_not_start_transport() {
        let cancel = AtomicBool::new(true);
        let result = while_current(&cancel, || panic!("Obsolete transport started"));
        assert_eq!(result.unwrap_err(), CANCELLED);
    }

    #[test]
    fn cancelling_stalled_transport_discards_response_and_stops_pagination() {
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker = thread::spawn(move || -> Result<usize, String> {
            let mut accepted_pages = 0;
            for page in 0..10 {
                while_current(&worker_cancel, || {
                    started_tx.send(page).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                })?;
                accepted_pages += 1;
            }
            Ok(accepted_pages)
        });
        assert_eq!(started_rx.recv_timeout(Duration::from_secs(5)).unwrap(), 0);
        cancel.store(true, Ordering::Relaxed);
        // The blocking transport still owns this request until it returns.
        assert!(!worker.is_finished());
        release_tx.send(()).unwrap();
        assert_eq!(worker.join().unwrap().unwrap_err(), CANCELLED);
        assert!(started_rx.try_recv().is_err());
    }

    fn replay() -> Replay {
        Replay {
            provider: streams::Provider::Youtube,
            video_id: "abcDEF_12-3".into(),
            broadcast_id: "abcDEF_12-3".into(),
            started_at: "2026-09-08T12:00:00Z".into(),
            available_seconds: 8 * 3600,
            growing: false,
            timeline_revision: None,
        }
    }

    #[test]
    fn duplicate_fights_are_normalized_without_merging_distinct_attempts() {
        let report = json!({"code":"abcdefghijklmnop","startTime":1_700_000_000_000i64,
        "fights":[
            {"id":90,"encounterID":10,"difficulty":5,"name":"Boss","startTime":1000,"endTime":61000},
            {"id":4,"encounterID":10,"difficulty":5,"name":"Boss","startTime":1000,"endTime":61000},
            {"id":5,"encounterID":10,"difficulty":5,"name":"Boss","startTime":62000,"endTime":122000},
            {"id":6,"encounterID":10,"difficulty":4,"name":"Boss","startTime":1000,"endTime":61000}
        ]});
        let pulls = map_report_pulls(&report, None).unwrap();
        assert_eq!(
            pulls.iter().map(|p| p.id).collect::<Vec<_>>(),
            vec![4, 6, 5]
        );
        let alternatives = exact_duplicate_pulls(&report, &pulls[0]).unwrap();
        assert_eq!(
            alternatives.iter().map(|p| p.id).collect::<Vec<_>>(),
            vec![90]
        );
        assert!(exact_duplicate_pulls(&report, &pulls[2])
            .unwrap()
            .is_empty());
        let mut wrong_report = report.clone();
        wrong_report["code"] = json!("qrstuvwxyzABCDEF");
        assert!(exact_duplicate_pulls(&wrong_report, &pulls[0])
            .unwrap()
            .is_empty());
        // The same normalization is safe for persisted, already normalized data.
        assert_eq!(canonical_pulls(pulls.clone()).len(), 3);
        let mut duplicate = pulls[0].clone();
        duplicate.id = 99;
        let mut restored = pulls.clone();
        restored.push(duplicate);
        assert_eq!(canonical_pulls(restored).len(), 3);
        let mut other_report = pulls[0].clone();
        other_report.report = "qrstuvwxyzABCDEF".into();
        other_report.start_ms += 1000;
        other_report.end_ms += 1000;
        let mut combined = pulls.clone();
        combined.push(other_report);
        assert_eq!(canonical_pulls(combined).len(), 3);
        let mut different = pulls[0].clone();
        different.id = 7;
        different.start_ms += 1000;
        different.end_ms += 1000;
        let mut combined = pulls;
        combined.push(different);
        assert_eq!(canonical_pulls(combined).len(), 4);
    }

    #[test]
    fn metadata_cache_expires_before_the_next_current_raid_refresh() {
        let mut directory = ReportDirectory {
            window: (1, 2),
            loaded_at: Instant::now(),
            reports: Vec::new(),
        };
        assert!(directory.covers((1, 2)));
        directory.loaded_at = Instant::now() - Duration::from_secs(15);
        assert!(
            !directory.covers((1, 2)),
            "New uploads must not stay cached for a minute"
        );
    }

    #[test]
    fn historical_recording_only_searches_its_own_dates_and_cache_includes_end() {
        let at = |text| {
            time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339)
                .unwrap()
                .unix_timestamp()
                * 1000
        };
        let start = at("2022-05-04T08:00:00Z");
        let end = at("2022-05-04T23:30:00Z");
        let window = report_window(start, end).unwrap();
        assert_eq!(
            window,
            (at("2022-05-02T00:00:00Z"), at("2022-05-05T00:00:00Z"))
        );
        // More recent reports cannot consume the pagination budget for this archive.
        assert!(at("2022-06-01T18:00:00Z") > window.1);
        let directory = ReportDirectory {
            window,
            loaded_at: Instant::now(),
            reports: Vec::new(),
        };
        assert!(directory.covers(report_window(start + 3_600_000, end - 3_600_000).unwrap()));
        let crossing_midnight = report_window(start, at("2022-05-05T01:00:00Z")).unwrap();
        assert_eq!(crossing_midnight.0, window.0);
        assert!(!directory.covers(crossing_midnight));
        for (start, end) in [
            (0, DAY),
            (DAY, DAY),
            (DAY, 9 * DAY),
            (i64::MAX - 1, i64::MAX),
        ] {
            assert!(report_window(start, end).is_none());
        }
    }
    #[test]
    fn five_hours_of_streaming_before_raid_and_late_discovery_do_not_change_pull_positions() {
        let video = replay();
        let report_start = video.start_ms().unwrap() + 5 * 3_600_000;
        let report = json!({"code":"abcdefghABCDEFGH","startTime":report_start,"fights":[
            {"id":1,"encounterID":123,"difficulty":5,"name":"Boss","kill":false,"startTime":0,"endTime":120000},
            {"id":2,"encounterID":123,"difficulty":5,"name":"Boss","kill":true,"startTime":1800000,"endTime":2100000}]});
        let pulls = map_pulls(&report, &video).unwrap();
        assert_eq!(pulls[0].seconds, 5 * 3600);
        assert_eq!(pulls[1].seconds, 5 * 3600 + 30 * 60);
        assert!(pulls[1].kill);
    }
    #[test]
    fn pull_phase_uses_wcl_numbering_and_preserves_unknown_and_intermission() {
        let video = replay();
        let fights: Vec<_> = [json!(2), json!(1), Value::Null, json!(0), json!(-1)]
            .into_iter()
            .enumerate()
            .map(|(index, phase)| {
                json!({
                    "id":index + 1,"encounterID":123,"name":"Boss",
                    "startTime":index * 180000,"endTime":index * 180000 + 120000,
                    "kill":index == 4,"lastPhase":phase,
                    "lastPhaseIsIntermission":index == 1,"lastPhaseAsAbsoluteIndex":4
                })
            })
            .collect();
        let report = json!({"code":"abcdefghABCDEFGH","startTime":video.start_ms().unwrap(),"fights":fights});
        let pulls = map_pulls(&report, &video).unwrap();
        assert_eq!(
            pulls.iter().map(|pull| pull.last_phase).collect::<Vec<_>>(),
            vec![Some(2), Some(1), None, None, None]
        );
        assert!(!pulls[0].last_phase_is_intermission);
        assert!(pulls[1].last_phase_is_intermission);
        assert!(pulls[4].kill);
    }

    #[test]
    fn stream_starting_mid_raid_only_offers_pulls_present_in_the_recording() {
        let mut video = replay();
        video.available_seconds = 600;
        let report = json!({"code":"abcdefghABCDEFGH","startTime":video.start_ms().unwrap()-1_200_000,"fights":[
            {"id":1,"encounterID":1,"name":"Before","startTime":0,"endTime":120000},
            {"id":2,"encounterID":1,"name":"Recorded","startTime":1200000,"endTime":1400000},
            {"id":3,"encounterID":1,"name":"Not available yet","startTime":1800000,"endTime":1900000}]});
        let pulls = map_pulls(&report, &video).unwrap();
        assert_eq!(pulls.len(), 1);
        assert_eq!(pulls[0].id, 2);
        assert_eq!(pulls[0].seconds, 0);
    }
    #[test]
    #[ignore = "opt-in live timing: protected sessions, selected live POV, timings only"]
    fn live_event_query_timing() {
        assert_eq!(std::env::var("BRICK_WCL_TIMING").as_deref(), Ok("1"));
        let token = crate::discord_auth::current_or_refreshed_access_token()
            .expect("Protected Discord session unavailable")
            .expect("Sign in to Discord");
        let name = std::env::var("BRICK_WCL_TIMING_POV")
            .expect("Set the explicit live POV filter locally")
            .to_lowercase();
        let mut snapshot = streams::fetch(&token)
            .map_err(|_| "Stream list unavailable")
            .unwrap();
        snapshot.streams.extend(snapshot.own_streams);
        let stream = snapshot
            .streams
            .iter()
            .find(|stream| {
                stream.name.to_lowercase().contains(&name)
                    && stream.provider == streams::Provider::Twitch
            })
            .expect("Requested live POV unavailable");
        let mut client = Client::new().unwrap();
        // Diagnostic output is limited to local timing and fixed stage/status labels.
        // Keep authenticated response data and derived counts out of stderr.
        let started = Instant::now();
        let review = client
            .review(&token, stream, None)
            .expect("Review metadata unavailable");
        eprintln!(
            "wcl_timing stage=metadata ms={}",
            started.elapsed().as_millis()
        );
        let pull = review.pulls.first().expect("No raid pull available");
        let filter = client.cooldown_preferences().filter_expression().unwrap();
        let legacy = "query($code:String!,$fight:Int!,$type:EventDataType!,$start:Float!,$end:Float!,$filter:String){reportData{report(code:$code){masterData{actors{id name type subType} abilities{gameID name}} events(fightIDs:[$fight],dataType:$type,startTime:$start,endTime:$end,filterExpression:$filter,limit:2000){data nextPageTimestamp}}}}";
        let narrowed = "query($code:String!,$fight:Int!,$type:EventDataType!,$start:Float!,$end:Float!,$filter:String){reportData{report(code:$code){masterData(translate:false){actors(type:\"Player\"){id name type subType} abilities{gameID name}} events(fightIDs:[$fight],dataType:$type,startTime:$start,endTime:$end,filterExpression:$filter,translate:false,includeResources:false,limit:2000){data nextPageTimestamp}}}}";
        for (label, query, kind, filter) in [
            ("legacy_deaths", legacy, "Deaths", None),
            ("narrow_deaths", narrowed, "Deaths", None),
            ("legacy_cooldowns", legacy, "All", Some(filter.as_str())),
            ("narrow_cooldowns", narrowed, "Casts", Some(filter.as_str())),
        ] {
            let started = Instant::now();
            let result = client.query(query, json!({"code":pull.report,"fight":pull.id,"type":kind,
                "start":pull.start_ms-pull.report_start_ms,"end":pull.end_ms-pull.report_start_ms,"filter":filter}));
            match result {
                Ok(_) => eprintln!(
                    "wcl_timing stage={label} ms={} status=ok",
                    started.elapsed().as_millis()
                ),
                Err(_) => eprintln!(
                    "wcl_timing stage={label} ms={} status=failed",
                    started.elapsed().as_millis()
                ),
            }
        }
        let measure = |client: &mut Client, label: &str, kind| {
            let before = client.requests;
            let started = Instant::now();
            client
                .events(&token, pull, kind)
                .expect("Event query failed");
            let after = client.requests;
            eprintln!(
                "wcl_timing stage={label} us={}",
                started.elapsed().as_micros()
            );
            after.graphql - before.graphql
        };
        assert_eq!(measure(&mut client, "cold_deaths", EventKind::Deaths), 1);
        assert!(measure(&mut client, "cold_cooldowns", EventKind::Defensives) <= 2);
        assert_eq!(measure(&mut client, "warm_deaths", EventKind::Deaths), 0);
        assert_eq!(
            measure(&mut client, "warm_cooldowns", EventKind::Defensives),
            0
        );
        let saved = client.cooldowns.clone().unwrap();
        let optional = saved
            .catalog
            .spells()
            .find(|spell| !spell.default_enabled)
            .unwrap()
            .clone();
        client.cooldowns.as_mut().unwrap().overrides.insert(
            optional.id,
            defensives::Rule {
                group: Some(optional.group),
                observation: defensives::Observation::Cast,
            },
        );
        assert_eq!(
            measure(&mut client, "enable_known_cast", EventKind::Defensives),
            0
        );
        client.cooldowns.as_mut().unwrap().overrides.insert(
            optional.id,
            defensives::Rule {
                group: Some(DefensiveGroup::Healing),
                observation: defensives::Observation::Cast,
            },
        );
        assert_eq!(
            measure(&mut client, "recategorize", EventKind::Defensives),
            0
        );
        client.cooldowns.as_mut().unwrap().overrides.insert(
            optional.id,
            defensives::Rule {
                group: None,
                observation: defensives::Observation::Cast,
            },
        );
        assert_eq!(
            measure(&mut client, "remove_cast", EventKind::Defensives),
            0
        );
        client.cooldowns.as_mut().unwrap().hidden_groups = DefensiveGroup::ALL.to_vec();
        assert_eq!(
            measure(&mut client, "hide_timeline", EventKind::Defensives),
            0
        );
        // A valid bounded ID absent from this catalogue exercises just the missing
        // cast coverage. No preference is written to the user's protected store.
        let new_id = (9_999_000..=9_999_999)
            .find(|id| saved.catalog.spell(*id).is_none())
            .unwrap();
        client.cooldowns.as_mut().unwrap().overrides.insert(
            new_id,
            defensives::Rule {
                group: Some(DefensiveGroup::Healing),
                observation: defensives::Observation::Cast,
            },
        );
        assert_eq!(measure(&mut client, "add_new_id", EventKind::Defensives), 1);
        assert_eq!(
            measure(&mut client, "repeat_new_id", EventKind::Defensives),
            0
        );
        client.cooldowns = Some(saved);
    }

    #[test]
    #[ignore = "requires a local service, protected WCL sign-in and an explicit private replay fixture"]
    fn private_replay_fixture() {
        let path = std::path::PathBuf::from(
            std::env::var("BRICK_REPLAY_FIXTURE")
                .expect("Set BRICK_REPLAY_FIXTURE to a local replay metadata file"),
        );
        assert_eq!(
            presence::endpoint_url("/").unwrap().host_str(),
            Some("127.0.0.1")
        );
        let token = crate::discord_auth::current_or_refreshed_access_token()
            .unwrap()
            .unwrap();
        let replay: Replay = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert!(valid_video(&replay));
        let mut client = Client::new().unwrap();
        client.configure(&token, true).unwrap();
        let review = client.review_replay(Some(&token), replay, &[]).unwrap();
        assert!(
            !review.pulls.is_empty(),
            "No overlapping private raid pulls found"
        );
        let pulls: Vec<_> = review
            .pulls
            .iter()
            .map(|pull| {
                json!({
                    "report":pull.report,"fightId":pull.id,"name":pull.name,"kill":pull.kill,
                    "lastPhase":pull.last_phase,"lastPhaseIsIntermission":pull.last_phase_is_intermission,
                    "startMs":pull.start_ms,"endMs":pull.end_ms,"seconds":pull.seconds,
                    "url":review.replay.public_url(pull.seconds.saturating_sub(5))
                })
            })
            .collect();
        let mut event_samples = Vec::new();
        for index in [0, review.pulls.len() / 2, review.pulls.len() - 1] {
            let pull = &review.pulls[index];
            let deaths = client.events(&token, pull, EventKind::Deaths).unwrap();
            let defensives = client.events(&token, pull, EventKind::Defensives).unwrap();
            assert!(
                !deaths.is_empty(),
                "Expected player deaths in the selected wipe fixture"
            );
            assert!(
                !defensives.is_empty(),
                "Expected major defensive casts in the selected raid fixture"
            );
            let encode = |events: &[RaidEvent]| {
                events.iter().map(|e|json!({"atMs":e.at_ms,"actor":e.actor,"class":e.class,"ability":e.ability,"abilityId":e.ability_id,"target":e.target,"group":format!("{:?}",e.group)})).collect::<Vec<_>>()
            };
            event_samples.push(json!({"pull":index+1,"remaining":pull.remaining,"deaths":encode(&deaths),"defensives":encode(&defensives)}));
        }
        crate::atomic_file::write(
            &path.with_extension("events.json"),
            &serde_json::to_vec(&event_samples).unwrap(),
        )
        .unwrap();
        // Private validation evidence stays in the caller's local fixture directory.
        crate::atomic_file::write(
            &path.with_extension("review.json"),
            &serde_json::to_vec(&pulls).unwrap(),
        )
        .unwrap();
        eprintln!(
            "Matched {} private raid pulls to the supplied recording.",
            pulls.len()
        );
    }

    #[test]
    fn boss_events_use_cast_starts_where_logged_and_keep_phase_names() {
        let pull = Pull {
            report: "abcdefghABCDEFGH".into(),
            id: 1,
            encounter: 3001,
            difficulty: 5,
            friendly_players: None,
            report_start_ms: 1_000_000,
            remaining: None,
            name: "Boss".into(),
            kill: false,
            last_phase: None,
            last_phase_is_intermission: false,
            start_ms: 1_005_000,
            end_ms: 1_065_000,
            seconds: 60,
        };
        let body = json!({
            "actors": [{"id":50,"name":"The Boss","subType":"Boss"},{"id":51,"name":"An Add","subType":"NPC"}],
            "abilities": [{"gameID":4001,"name":"Big Slam"},{"gameID":4002,"name":"Big Slam"},{"gameID":4005,"name":"Gust"}],
            "casts": [
                {"type":"begincast","timestamp":10_000,"sourceID":50,"abilityGameID":4001},
                {"type":"cast","timestamp":12_000,"sourceID":50,"abilityGameID":4001},
                {"type":"cast","timestamp":13_000,"sourceID":50,"abilityGameID":4002},
                {"type":"cast","timestamp":14_000,"sourceID":-1,"abilityGameID":4005},
                {"type":"cast","timestamp":20_000,"sourceID":51,"abilityGameID":4003},
                {"type":"cast","timestamp":90_000,"sourceID":51,"abilityGameID":4003},
                {"type":"cast","timestamp":21_000,"sourceID":99,"abilityGameID":4003}
            ],
            "phases": [{"id":1,"name":"Stage One"},{"id":2,"name":"Intermission","isIntermission":true}],
            "transitions": [{"id":1,"startTime":5_000},{"id":2,"startTime":30_000},{"id":3,"startTime":40_000}]
        });
        let events = map_boss_events(&body, &pull).unwrap();
        let summary: Vec<_> = events
            .iter()
            .map(|event| {
                (
                    event.at_ms - pull.start_ms,
                    event.actor.as_str(),
                    event.ability.as_str(),
                    event.phase,
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                // Big Slam is logged with a cast start, so only its start is shown,
                // also for its second spell ID; the environment (-1) is no caster.
                (5_000, "The Boss", "Big Slam", None),
                // An unnamed ability keeps its id; casts outside the pull or by
                // an unlisted caster are left out.
                (15_000, "An Add", "Spell 4003", None),
                (
                    25_000,
                    "",
                    "Intermission",
                    Some(PhaseMark {
                        id: 2,
                        intermission: true
                    })
                ),
                (
                    35_000,
                    "",
                    "Phase 3",
                    Some(PhaseMark {
                        id: 3,
                        intermission: false
                    })
                ),
            ]
        );
        assert!(events.iter().all(|event| event.kind == EventKind::Boss));
        assert_eq!(events[0].class, "Boss");
        assert!(map_boss_events(&json!({}), &pull).is_err());
    }

    #[test]
    fn review_events_exclude_rotation_npcs_and_other_pulls_but_keep_external_context() {
        let pull = Pull {
            report: "abcdefghABCDEFGH".into(),
            id: 1,
            encounter: 1,
            difficulty: 5,
            friendly_players: None,
            report_start_ms: 1_000_000,
            remaining: Some(50.0),
            name: "Boss".into(),
            kill: false,
            last_phase: None,
            last_phase_is_intermission: false,
            start_ms: 1_005_000,
            end_ms: 1_015_000,
            seconds: 5,
        };
        let master = json!({"actors":[
            {"id":1,"type":"Player","name":"Healer","subType":"Priest"},
            {"id":2,"type":"Player","name":"Tank","subType":"Warrior"},
            {"id":3,"type":"NPC","name":"Enemy","subType":"Boss"}],
            "abilities":[{"gameID":33206,"name":"Pain Suppression"},{"gameID":123,"name":"Rotation"}]});
        let events = json!([
            {"type":"cast","timestamp":4000,"sourceID":1,"targetID":2,"abilityGameID":33206},
            {"type":"cast","timestamp":6000,"sourceID":1,"targetID":2,"abilityGameID":33206},
            {"type":"cast","timestamp":7000,"sourceID":3,"targetID":2,"abilityGameID":33206},
            {"type":"cast","timestamp":8000,"sourceID":1,"targetID":2,"abilityGameID":123},
            {"type":"cast","timestamp":16000,"sourceID":1,"targetID":2,"abilityGameID":33206},
            {"type":"death","timestamp":12000,"sourceID":3,"targetID":2},
            {"type":"death","timestamp":13000,"sourceID":2,"targetID":3}]);
        let casts = map_events(
            &events,
            &master,
            &pull,
            EventKind::Defensives,
            &defensives::Preferences::default(),
        )
        .unwrap();
        assert_eq!(casts.len(), 1);
        assert_eq!(casts[0].at_ms, 1_006_000);
        assert_eq!(casts[0].actor, "Healer");
        assert_eq!(casts[0].target.as_deref(), Some("Tank"));
        assert_eq!(casts[0].group, Some(DefensiveGroup::External));
        let deaths = map_events(
            &events,
            &master,
            &pull,
            EventKind::Deaths,
            &defensives::Preferences::default(),
        )
        .unwrap();
        assert_eq!(deaths.len(), 1);
        assert_eq!(deaths[0].actor, "Tank");
        assert_eq!(deaths[0].group, None);
    }

    #[test]
    fn event_pages_beyond_requested_size_preserve_valid_rows_and_filter_the_tail() {
        let video = replay();
        let report = json!({"code":"abcdefghABCDEFGH","startTime":video.start_ms().unwrap(),"fights":[
            {"id":1,"encounterID":123,"difficulty":5,"name":"Boss","kill":false,"startTime":0,"endTime":120000}
        ]});
        let pull = map_pulls(&report, &video).unwrap().remove(0);
        let master = json!({"actors":[
            {"id":1,"type":"Player","name":"Player","subType":"Priest"},
            {"id":2,"type":"NPC","name":"Enemy","subType":"Boss"}
        ],"abilities":[]});
        let mut rows: Vec<Value> = (0..2002)
            .map(|i| {
                json!({
                    "type":"death","timestamp":1000+i,"targetID":1
                })
            })
            .collect();
        rows.extend([
            json!({"type":"death","timestamp":4000,"targetID":2}),
            json!({"type":"death","timestamp":120001,"targetID":1}),
            json!({"type":"death","timestamp":"bad","targetID":1}),
            json!({"type":"cast","timestamp":4000,"targetID":1}),
        ]);
        let mapped = map_events(
            &json!(rows),
            &master,
            &pull,
            EventKind::Deaths,
            &defensives::Preferences::default(),
        )
        .unwrap();
        assert_eq!(mapped.len(), 2002);
        assert_eq!(mapped.last().unwrap().at_ms, pull.report_start_ms + 3001);
        assert!(mapped.iter().all(|event| event.actor == "Player"));
    }

    #[test]
    fn event_page_response_cap_fails_instead_of_truncating() {
        let video = replay();
        let report = json!({"code":"abcdefghABCDEFGH","startTime":video.start_ms().unwrap(),"fights":[
            {"id":1,"encounterID":123,"difficulty":5,"name":"Boss","kill":false,"startTime":0,"endTime":120000}
        ]});
        let pull = map_pulls(&report, &video).unwrap().remove(0);
        let master = json!({"actors":[{"id":1,"type":"Player","name":"Player","subType":"Priest"}],"abilities":[]});
        let event = json!({"type":"death","timestamp":1000,"targetID":1});
        assert!(map_events(
            &json!(vec![event; MAX_EVENT_PAGE_ROWS + 1]),
            &master,
            &pull,
            EventKind::Deaths,
            &defensives::Preferences::default()
        )
        .is_err());
    }

    #[test]
    fn cooldown_buff_fallbacks_do_not_duplicate_casts_or_cross_player_identities() {
        let video = replay();
        let report = json!({"code":"abcdefghABCDEFGH","startTime":video.start_ms().unwrap(),"fights":[
            {"id":1,"encounterID":123,"difficulty":5,"name":"Boss","kill":false,"startTime":0,"endTime":120000}
        ]});
        let pull = map_pulls(&report, &video).unwrap().remove(0);
        let master = json!({"actors":[
            {"id":1,"type":"Player","name":"SameName","subType":"Priest"},
            {"id":2,"type":"Player","name":"SameName","subType":"Priest"},
            {"id":3,"type":"NPC","name":"Pet","subType":"Pet"}],
            "abilities":[{"gameID":200183,"name":"Apotheosis"}]});
        let mut preferences = defensives::Preferences::default();
        // Buff fallback is an explicit choice; defaults keep a sparse cast timeline.
        preferences.overrides.insert(
            200183,
            defensives::Rule {
                group: Some(DefensiveGroup::Healing),
                observation: defensives::Observation::CastOrBuff,
            },
        );
        preferences.overrides.insert(
            1234567,
            defensives::Rule {
                group: Some(DefensiveGroup::Healing),
                observation: defensives::Observation::Buff,
            },
        );
        let page_one = json!([
            {"type":"cast","timestamp":6000,"sourceID":1,"targetID":1,"abilityGameID":200183},
            {"type":"cast","timestamp":6001,"sourceID":1,"targetID":1,"abilityGameID":1234567}
        ]);
        let page_two = json!([
            {"type":"applybuff","timestamp":6020,"sourceID":1,"targetID":1,"abilityGameID":200183},
            {"type":"applybuff","timestamp":6020,"sourceID":2,"targetID":2,"abilityGameID":200183},
            {"type":"applybuff","timestamp":6020,"sourceID":3,"targetID":3,"abilityGameID":200183},
            {"type":"refreshbuff","timestamp":6500,"sourceID":1,"targetID":1,"abilityGameID":200183},
            {"type":"removebuff","timestamp":26000,"sourceID":1,"targetID":1,"abilityGameID":200183},
            {"type":"applybuff","timestamp":7000,"sourceID":1,"targetID":2,"abilityGameID":1234567},
            {"type":"applybuff","timestamp":7000,"sourceID":1,"targetID":2,"abilityGameID":1234567}
        ]);
        let mut events = map_events(
            &page_one,
            &master,
            &pull,
            EventKind::Defensives,
            &preferences,
        )
        .unwrap();
        events.extend(
            map_events(
                &page_two,
                &master,
                &pull,
                EventKind::Defensives,
                &preferences,
            )
            .unwrap(),
        );
        normalize_cooldown_events(&mut events, &preferences);
        assert_eq!(events.len(), 3);
        assert_eq!(
            (events[0].actor_id, events[0].observed_buff, events[0].group),
            (1, false, Some(DefensiveGroup::Healing))
        );
        assert_eq!((events[1].actor_id, events[1].observed_buff), (2, true));
        assert_eq!(events[2].ability, "Spell 1234567");
        assert!(events[2].observed_buff);
        assert_eq!(events[2].target.as_deref(), Some("SameName"));
    }

    #[test]
    fn server_catalogue_classifies_new_log_ids_and_personal_rules_take_precedence() {
        let video = replay();
        let report = json!({"code":"abcdefghABCDEFGH","startTime":video.start_ms().unwrap(),"fights":[
            {"id":1,"encounterID":123,"difficulty":5,"name":"Boss","kill":false,"startTime":0,"endTime":120000}
        ]});
        let pull = map_pulls(&report, &video).unwrap().remove(0);
        let master = json!({"actors":[{"id":1,"type":"Player","name":"Healer","subType":"Priest"}],"abilities":[]});
        let events = json!([{"type":"cast","timestamp":6000,"sourceID":1,"abilityGameID":1234567}]);
        let mut preferences = defensives::Preferences::default();
        assert!(
            map_events(&events, &master, &pull, EventKind::Defensives, &preferences)
                .unwrap()
                .is_empty()
        );
        preferences.catalog = Arc::new(defensives::Catalog::parse(br#"{"schemaVersion":1,"revision":"new-id","spells":[{"id":1234567,"name":"Server healing cooldown","category":"healing","defaultEnabled":true}]}"#).unwrap());
        let mapped =
            map_events(&events, &master, &pull, EventKind::Defensives, &preferences).unwrap();
        assert_eq!(mapped[0].group, Some(DefensiveGroup::Healing));
        assert_eq!(mapped[0].ability, "Server healing cooldown");
        preferences.overrides.insert(
            1234567,
            defensives::Rule {
                group: Some(DefensiveGroup::External),
                observation: defensives::Observation::Cast,
            },
        );
        assert_eq!(
            map_events(&events, &master, &pull, EventKind::Defensives, &preferences).unwrap()[0]
                .group,
            Some(DefensiveGroup::External)
        );
        preferences.overrides.get_mut(&1234567).unwrap().group = None;
        assert!(
            map_events(&events, &master, &pull, EventKind::Defensives, &preferences)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn persisted_event_coverage_retains_raw_evidence_and_only_satisfies_covered_queries() {
        let video = replay();
        let report = json!({"code":"abcdefghABCDEFGH","startTime":video.start_ms().unwrap(),"fights":[
            {"id":1,"encounterID":123,"difficulty":5,"name":"Boss","kill":false,"startTime":0,"endTime":120000}
        ]});
        let pull = map_pulls(&report, &video).unwrap().remove(0);
        assert!(
            SavedEvents {
                coverage: EventCoverage::default(),
                raw: vec![]
            }
            .restore(&pull, EventKind::Deaths)
            .is_none(),
            "Persisted empty responses must allow a newly completed upload to be fetched"
        );
        let coverage = EventCoverage {
            casts: BTreeSet::from([100]),
            buffs: BTreeSet::new(),
        };
        let saved = SavedEvents {
            coverage: coverage.clone(),
            raw: vec![RaidEvent {
                at_ms: pull.start_ms + 1000,
                actor_id: 1,
                observed_buff: false,
                actor: "Healer".into(),
                class: "Priest".into(),
                ability: "Shield".into(),
                ability_id: 100,
                target: None,
                target_actor_id: None,
                kind: EventKind::Defensives,
                group: None,
                phase: None,
            }],
        };
        let bytes = serde_json::to_vec(&saved).unwrap();
        let restored: SavedEvents = serde_json::from_slice(&bytes).unwrap();
        let entry = restored.restore(&pull, EventKind::Defensives).unwrap();
        assert_eq!(entry.raw.len(), 1);
        assert!(coverage.missing(&entry.coverage).queries().is_empty());
        let broader = EventCoverage {
            casts: BTreeSet::from([100, 200]),
            buffs: BTreeSet::from([100]),
        };
        let missing = broader.missing(&entry.coverage);
        assert_eq!(missing.casts, BTreeSet::from([200]));
        assert_eq!(missing.buffs, BTreeSet::from([100]));
        assert_eq!(missing.queries().len(), 2);
        assert!(serde_json::from_slice::<SavedEvents>(&bytes)
            .unwrap()
            .restore(&pull, EventKind::Deaths)
            .is_none());
        let mut changed = pull.clone();
        changed.start_ms += 2000;
        assert!(serde_json::from_slice::<SavedEvents>(&bytes)
            .unwrap()
            .restore(&changed, EventKind::Defensives)
            .is_none());
        let original = data_cache::pull_key("cooldowns-v1", &pull);
        assert_ne!(original, data_cache::pull_key("cooldowns-v1", &changed));
    }

    #[test]
    fn typed_coverage_prefetches_catalogue_casts_and_only_queries_missing_evidence() {
        let mut preferences = defensives::Preferences::default();
        let have = EventCoverage::requested(&preferences);
        assert_eq!(have.casts.len(), 99);
        assert!(have.buffs.is_empty());
        let queries = have.queries();
        assert_eq!(queries.len(), 1);
        assert_eq!(queries[0].0, "Casts");
        assert!(queries[0]
            .1
            .as_ref()
            .unwrap()
            .starts_with("type = \"cast\" AND ability.id IN ("));
        preferences.overrides.insert(
            197908,
            defensives::Rule {
                group: Some(DefensiveGroup::Utility),
                observation: defensives::Observation::Cast,
            },
        );
        assert!(EventCoverage::requested(&preferences)
            .missing(&have)
            .queries()
            .is_empty());
        preferences.overrides.insert(
            200183,
            defensives::Rule {
                group: Some(DefensiveGroup::Healing),
                observation: defensives::Observation::CastOrBuff,
            },
        );
        let missing = EventCoverage::requested(&preferences).missing(&have);
        assert!(missing.casts.is_empty());
        assert_eq!(
            missing.queries(),
            vec![(
                "Buffs",
                Some("type = \"applybuff\" AND ability.id IN (200183)".into())
            )]
        );
        preferences.overrides.insert(
            1234567,
            defensives::Rule {
                group: Some(DefensiveGroup::Healing),
                observation: defensives::Observation::Cast,
            },
        );
        let missing = EventCoverage::requested(&preferences).missing(&have.merge(&missing));
        assert_eq!(
            missing.queries(),
            vec![(
                "Casts",
                Some("type = \"cast\" AND ability.id IN (1234567)".into())
            )]
        );
        let oversized = EventCoverage {
            casts: (1..=MAX_COVERAGE_IDS as u64 + 1).collect(),
            buffs: BTreeSet::new(),
        };
        assert!(!oversized.is_bounded());
    }

    #[test]
    fn cached_raw_events_survive_tracking_categories_and_cast_buff_switches_without_transport() {
        let video = replay();
        let report = json!({"code":"abcdefghABCDEFGH","startTime":video.start_ms().unwrap(),"fights":[
            {"id":1,"encounterID":123,"difficulty":5,"name":"Boss","kill":false,"startTime":0,"endTime":120000}
        ]});
        let pull = map_pulls(&report, &video).unwrap().remove(0);
        let master = MasterData::parse(&json!({"actors":[{"id":1,"type":"Player","name":"Healer","subType":"Priest"}],"abilities":[]})).unwrap();
        let data = json!([
            {"type":"cast","timestamp":1000,"sourceID":1,"targetID":1,"abilityGameID":200183},
            {"type":"applybuff","timestamp":1020,"sourceID":1,"targetID":1,"abilityGameID":200183},
            {"type":"cast","timestamp":2000,"sourceID":1,"targetID":1,"abilityGameID":197908}
        ]);
        let prefs = defensives::Preferences::default();
        let mut coverage = EventCoverage::requested(&prefs);
        coverage.buffs.insert(200183);
        let raw = Arc::new(
            map_event_page(
                &data,
                &master,
                &pull,
                EventKind::Defensives,
                &coverage,
                &prefs,
            )
            .unwrap(),
        );
        assert_eq!(
            raw.len(),
            3,
            "Raw storage must retain optional casts and cast/buff pairs"
        );
        let mut client = Client::new().unwrap();
        client.config = Some(Config {
            client_id: "fixture".into(),
            guild_id: 1,
            discord_guild_id: crate::guild::ADVANCE.into(),
            content_alignment: None,
            user_id: "123".into(),
        });
        client.config_stamp = Some(ConfigStamp {
            token_hash: crate::guild::Access::from("fixture-discord-token").fingerprint(),
            at: Instant::now(),
        });
        client.session = Some(Session {
            rate_budget: Default::default(),
            cache_id: random(),
            client_id: "fixture".into(),
            user_id: "123".into(),
            access_token: "fixture-never-sent".into(),
            refresh_token: None,
            expires_at: now_secs() + 3600,
        });
        client.cooldowns = Some(prefs);
        let key = (pull.report.clone(), pull.id, EventKind::Defensives);
        client.events.insert(
            key.clone(),
            CachedEvents {
                at: Instant::now(),
                bounds: (pull.start_ms, pull.end_ms),
                coverage,
                raw: raw.clone(),
            },
        );
        let token = &crate::guild::Access::from("fixture-discord-token");
        assert_eq!(
            client
                .events(token, &pull, EventKind::Defensives)
                .unwrap()
                .len(),
            1
        );
        client.cooldowns.as_mut().unwrap().overrides.insert(
            197908,
            defensives::Rule {
                group: Some(DefensiveGroup::Healing),
                observation: defensives::Observation::Cast,
            },
        );
        assert_eq!(
            client
                .events(token, &pull, EventKind::Defensives)
                .unwrap()
                .len(),
            2
        );
        client.cooldowns.as_mut().unwrap().overrides.insert(
            200183,
            defensives::Rule {
                group: Some(DefensiveGroup::External),
                observation: defensives::Observation::CastOrBuff,
            },
        );
        let events = client.events(token, &pull, EventKind::Defensives).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].group, Some(DefensiveGroup::External));
        client
            .cooldowns
            .as_mut()
            .unwrap()
            .overrides
            .get_mut(&200183)
            .unwrap()
            .observation = defensives::Observation::Buff;
        assert!(
            client.events(token, &pull, EventKind::Defensives).unwrap()[0].observed_buff,
            "A previous deduplicated view must not destroy the raw buff evidence"
        );
        client
            .cooldowns
            .as_mut()
            .unwrap()
            .overrides
            .get_mut(&200183)
            .unwrap()
            .group = None;
        assert_eq!(
            client
                .events(token, &pull, EventKind::Defensives)
                .unwrap()
                .len(),
            1
        );
        client.cooldowns.as_mut().unwrap().hidden_groups = DefensiveGroup::ALL.to_vec();
        assert_eq!(
            client
                .events(token, &pull, EventKind::Defensives)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            client.requests,
            RequestCounts::default(),
            "All cached edits must avoid transport"
        );
        client.cooldowns.as_mut().unwrap().overrides.insert(
            1234567,
            defensives::Rule {
                group: Some(DefensiveGroup::Healing),
                observation: defensives::Observation::Cast,
            },
        );
        client.cancel.store(true, Ordering::Relaxed);
        assert!(client.events(token, &pull, EventKind::Defensives).is_err());
        assert!(
            Arc::ptr_eq(&raw, &client.events[&key].raw),
            "Failed extension must preserve previous raw events"
        );
    }

    #[test]
    fn account_config_cache_never_matches_a_different_token_and_master_cache_is_bounded() {
        let stamp = ConfigStamp {
            token_hash: crate::guild::Access::from("account-one").fingerprint(),
            at: Instant::now(),
        };
        assert!(stamp.matches(&"account-one".into()));
        assert!(!stamp.matches(&"account-two".into()));
        let data = Arc::new(
            MasterData::parse(&json!({"actors":[
            {"id":1,"type":"Player","name":"Player","subType":"Priest"},
            {"id":2,"type":"NPC","name":"Summon","subType":"Pet"}],"abilities":[]}))
            .unwrap(),
        );
        assert_eq!(data.actors.len(), 1);
    }

    #[test]
    fn event_cache_evicts_oldest_pulls_under_aggregate_memory_budget() {
        let event = RaidEvent {
            at_ms: 0,
            actor_id: 1,
            observed_buff: false,
            actor: String::new(),
            class: String::new(),
            ability: String::new(),
            ability_id: 1,
            target: None,
            target_actor_id: None,
            kind: EventKind::Defensives,
            group: Some(DefensiveGroup::Healing),
            phase: None,
        };
        let entry = |at, raw| CachedEvents {
            at,
            bounds: (0, 1),
            coverage: Default::default(),
            raw: Arc::new(raw),
        };
        let mut cache = EventCache::new();
        let key = |id| ("abcdefghABCDEFGH".to_string(), id, EventKind::Defensives);
        cache.insert(
            key(1),
            entry(
                Instant::now() - Duration::from_secs(2),
                vec![event.clone(); 20_000],
            ),
        );
        cache.insert(
            key(2),
            entry(
                Instant::now() - Duration::from_secs(1),
                vec![event.clone(); 20_000],
            ),
        );
        cache_events(&mut cache, key(3), entry(Instant::now(), vec![event]));
        assert!(!cache.contains_key(&key(1)));
        assert!(cache.contains_key(&key(2)) && cache.contains_key(&key(3)));
        assert!(cache.values().map(|entry| entry.raw.len()).sum::<usize>() <= MAX_CACHED_EVENTS);
        for id in 4..30 {
            cache_events(&mut cache, key(id), entry(Instant::now(), Vec::new()));
        }
        assert_eq!(cache.len(), 20);
    }

    #[test]
    fn streamer_names_recognise_their_characters_without_the_realm() {
        assert!(names_match("Humi", "Humisenx"));
        assert!(names_match("Humisenx", "Humi"));
        assert!(names_match("humisenx", "Humisenx-Draenor"));
        assert!(names_match("Sép", "Se\u{301}p"));
        // Short names must read the same: "Hu" alone would match half the roster.
        assert!(!names_match("Hu", "Humisenx"));
        assert!(!names_match("Humi", "Humble"));
        assert!(!names_match("", "Humisenx"));
        let stream = Stream {
            user_id: "1".into(),
            name: " Humi ".into(),
            raid_role: None,
            characters: vec!["Humisenx".into(), "x".into()],
            provider: streams::Provider::Twitch,
            channel_id: "humisenx".into(),
            url: "https://twitch.tv/humisenx".into(),
            status: streams::Status::Offline,
            broadcast_state: None,
            recording_id: None,
            replay_start_ms: None,
            replay_end_ms: None,
        };
        assert_eq!(pov_names(&stream), vec!["Humi", "Humisenx"]);
    }

    /// Two raids of one guild logged the same evening: a POV follows the
    /// report its streamer is in, and only falls back to both when no report
    /// lists them (with the doubt recorded) or no report has a player list.
    #[test]
    fn a_broadcast_pairs_with_the_report_its_streamer_logged_in() {
        let replay: Replay = serde_json::from_value(json!({
            "provider":"twitch","videoId":"2909773993","broadcastId":"2909773993",
            "startedAt":"2026-10-24T19:53:31Z","availableSeconds":11023,
        }))
        .unwrap();
        let start = replay.start_ms().unwrap();
        let report = |code: &str, boss: &str, players: Value| {
            json!({"code":code,"startTime":start - 600_000,"endTime":start + 7_200_000,"players":players,
                "fights":[{"id":1,"encounterID":3100,"difficulty":5,"name":boss,"kill":false,
                    "startTime":1_343_000,"endTime":1_553_000}]})
        };
        let theirs = report(
            "ZBMzG2Hqjan7QNxD",
            "Sszorak",
            json!([{"id":1,"name":"Lazel"},{"id":2,"name":"Ariaeon"}]),
        );
        let ours = report(
            "WVZKPCF9ncw6YxkN",
            "The Coiled Altar",
            json!([{"id":1,"name":"Humisenx"},{"id":2,"name":"Terza"}]),
        );
        let unlisted = report("KwVgHNjcYmbDfpAB", "The Coiled Altar", json!([]));
        let review = |reports: &[&Value], pov: &[&str]| {
            let mut client = Client::new().unwrap();
            let window = report_window(start, start + 11_023_000).unwrap();
            client.directory = Some(ReportDirectory {
                window,
                loaded_at: Instant::now(),
                reports: reports.iter().map(|r| (*r).clone()).collect(),
            });
            for report in reports {
                client.reports.insert(
                    report["code"].as_str().unwrap().to_owned(),
                    (Instant::now(), (*report).clone()),
                );
            }
            let pov: Vec<String> = pov.iter().map(|s| s.to_string()).collect();
            client.review_replay(None, replay.clone(), &pov).unwrap()
        };
        let bosses = |review: &Review| {
            review
                .pulls
                .iter()
                .map(|pull| pull.name.clone())
                .collect::<Vec<_>>()
        };
        let matched = review(&[&theirs, &ours, &unlisted], &["Humi"]);
        assert_eq!(matched.pov, PovMatch::Confirmed);
        assert_eq!(bosses(&matched), ["The Coiled Altar"]);
        assert_eq!(matched.pulls[0].report, "WVZKPCF9ncw6YxkN");
        // A streamer nobody listed keeps every report, and the review says so.
        let doubtful = review(&[&theirs, &ours], &["Stranger"]);
        assert_eq!(doubtful.pov, PovMatch::Unconfirmed);
        assert_eq!(doubtful.pulls.len(), 2);
        // Archives without player lists, or a POV without names, decide nothing.
        assert_eq!(review(&[&unlisted], &["Humi"]).pov, PovMatch::Unknown);
        let unnamed = review(&[&theirs, &ours], &[]);
        assert_eq!(unnamed.pov, PovMatch::Unknown);
        assert_eq!(unnamed.pulls.len(), 2);
    }

    #[test]
    fn pulls_after_the_streamers_logger_leaves_come_from_another_guild_log() {
        let replay: Replay = serde_json::from_value(json!({
            "provider":"twitch","videoId":"2909773993","broadcastId":"2909773993",
            "startedAt":"2026-10-24T19:53:31Z","availableSeconds":14_400,
        }))
        .unwrap();
        let start = replay.start_ms().unwrap();
        let fights = |pulls: std::ops::RangeInclusive<i64>, shift: i64| -> Value {
            pulls
                .map(|n| {
                    json!({"id":n,"encounterID":3100,"difficulty":5,"name":"The Coiled Altar",
                        "kill":false,"startTime":n * 600_000 + shift,"endTime":n * 600_000 + 300_000 + shift})
                })
                .collect()
        };
        let raid = json!([{"id":1,"name":"Sep"},{"id":2,"name":"Strike"},{"id":3,"name":"Claimi"},
            {"id":4,"name":"Terza"}]);
        // Strike logs the first three pulls, then leaves the raid.
        let strike = json!({"code":"StrikeLogged0001","startTime":start,"endTime":start + 2_200_000,
            "players":raid,"fights":fights(1..=3, 0)});
        // Or he keeps logging and joins another group's raid.
        let mut wandering = strike.clone();
        wandering["endTime"] = json!(start + 6_400_000);
        wandering["players"] = json!([{"id":1,"name":"Sep"},{"id":2,"name":"Strike"},
            {"id":3,"name":"Claimi"},{"id":4,"name":"Terza"},{"id":5,"name":"Lazel"}]);
        for fight in wandering["fights"].as_array_mut().unwrap() {
            fight["friendlyPlayers"] = json!([1, 2, 3, 4]);
        }
        wandering["fights"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":4,"encounterID":3101,
            "difficulty":4,"name":"Sszorak","kill":true,"startTime":3_000_000,"endTime":3_200_000,
            "friendlyPlayers":[2, 5]}));
        // Claimi logs every pull, on a clock a second off Strike's.
        let claimi = |players: Value| {
            json!({"code":"ClaimiLogged0001","startTime":start + 1_000,"endTime":start + 6_400_000,
                "players":players,"fights":fights(1..=10, 0)})
        };
        // Another group of the guild raids at the same time.
        let other = json!({"code":"OtherGroup000001","startTime":start,"endTime":start + 6_400_000,
            "players":[{"id":1,"name":"Lazel"},{"id":2,"name":"Ariaeon"}],
            "fights":[{"id":1,"encounterID":3101,"difficulty":5,"name":"Sszorak","kill":false,
                "startTime":4_450_000,"endTime":4_500_000}]});
        let review = |reports: Vec<Value>| {
            let mut client = Client::new().unwrap();
            let window = report_window(start, start + 14_400_000).unwrap();
            client.directory = Some(ReportDirectory {
                window,
                loaded_at: Instant::now(),
                reports: reports.clone(),
            });
            for report in reports {
                client.reports.insert(
                    report["code"].as_str().unwrap().to_owned(),
                    (Instant::now(), report),
                );
            }
            let mut review = client
                .review_replay(None, replay.clone(), &["Sep".into()])
                .unwrap();
            review.prefer_verified_pulls();
            review
        };
        let sources = |review: &Review| {
            review
                .pulls
                .iter()
                .map(|pull| (pull.report.clone(), pull.id))
                .collect::<Vec<_>>()
        };
        let expected: Vec<_> = (1..=3)
            .map(|id| ("StrikeLogged0001".to_owned(), id))
            .chain((4..=10).map(|id| ("ClaimiLogged0001".to_owned(), id)))
            .collect();
        let both = review(vec![strike.clone(), claimi(raid.clone()), other.clone()]);
        assert_eq!(both.pov, PovMatch::Confirmed);
        assert_eq!(sources(&both), expected);
        assert_eq!(
            sources(&review(vec![wandering, claimi(raid.clone())])),
            expected
        );
        // Claimi's log still fills the gap when its list misses the streamer's
        // name, or carries no list at all, as long as it is the same raid.
        let renamed =
            json!([{"id":2,"name":"Strike"},{"id":3,"name":"Claimi"},{"id":4,"name":"Terza"}]);
        assert_eq!(
            sources(&review(vec![strike.clone(), claimi(renamed)])),
            expected
        );
        assert_eq!(
            sources(&review(vec![strike.clone(), claimi(json!([]))])),
            expected
        );
        // A different group's log never fills it.
        let strangers = json!([{"id":1,"name":"Lazel"},{"id":2,"name":"Ariaeon"}]);
        assert_eq!(
            sources(&review(vec![strike.clone(), claimi(strangers)])),
            expected[..3].to_vec()
        );
    }

    #[test]
    fn pkce_matches_rfc7636_vector() {
        assert_eq!(
            challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }
}

#[cfg(test)]
mod content_metadata_tests {
    use super::*;
    #[test]
    fn upload_metadata_preserves_absent_provider_utc_and_requires_explicit_report_discovery() {
        let replay:Replay=serde_json::from_value(json!({"provider":"youtube","videoId":"abcDEF_12-3","broadcastId":"abcDEF_12-3","startedAt":null,"availableSeconds":600,"timelineRevision":"b".repeat(64)})).unwrap();
        assert!(replay.start_ms().is_err());
        let mut client = Client::new().unwrap();
        let review = client.review_replay(None, replay, &[]).unwrap();
        assert!(review.pulls.is_empty());
        assert!(!client.recording_match_complete);
        assert_eq!(client.requests.graphql, 0);
    }
    #[test]
    fn live_streams_and_recordings_use_the_same_content_capability() {
        let mut client = Client::new().unwrap();
        client.config = Some(serde_json::from_value(json!({
            "clientId":"public-client","guildId":1,"userId":"123",
            "contentAlignment":{"schema":"brick-boss-signature-1","algorithmRevision":"a".repeat(64)}
        })).unwrap());
        let mut stream: Stream = serde_json::from_value(json!({
            "userId":"123","name":"User","provider":"youtube","channelId":"channel",
            "url":"https://youtube.com/watch?v=abcDEF_12-3","status":"live"
        }))
        .unwrap();
        assert!(client.recording_content_capability(&stream).is_some());
        stream.recording_id = Some("abcDEF_12-3".into());
        assert!(client.recording_content_capability(&stream).is_some());
        client.config.as_mut().unwrap().content_alignment = None;
        assert!(client.recording_content_capability(&stream).is_none());
    }
    #[test]
    fn explicitly_selected_report_keeps_all_fights_without_a_fabricated_recording_date() {
        let report = json!({"code":"AbCdEfGhIjKlMnOp","startTime":1_700_000_000_000i64,"fights":[
            {"id":21,"encounterID":100,"difficulty":5,"name":"Boss","startTime":1000,"endTime":10000},
            {"id":36,"encounterID":100,"difficulty":5,"name":"Boss","startTime":1_000_000,"endTime":1_010_000}]});
        let pulls = map_report_pulls(&report, None).unwrap();
        assert_eq!(pulls.len(), 2);
        assert_eq!(pulls[1].start_ms, 1_700_001_000_000);
        assert_eq!(pulls[0].report_start_ms, 1_700_000_000_000);
        let narrowed =
            map_report_pulls(&report, Some((1_700_000_000_000, 1_700_000_020_000))).unwrap();
        assert_eq!(narrowed.len(), 1);
    }
}
