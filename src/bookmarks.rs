//! A member's own bookmarks: a moment of one stream's video of one pull, in
//! their guild's VODs or in RWF Guilds, and the lists they sort them into.
//! Kept on this computer, one file per Brick account and guild, and mirrored
//! to that guild's server so the member's other computers show the same book.
//! Nobody else sees them.
//!
//! A change is saved here first and shows at once. It is then sent to the
//! server; when another computer's change got there first, the two are
//! merged from the book both started from, and nothing typed here is lost.

use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::Read,
    path::PathBuf,
    sync::{Arc, Mutex, Weak},
    thread,
    time::Duration,
};

/// A Twitch stream marker's description holds this many characters.
pub const MAX_NAME: usize = 140;
pub const MAX_LIST_NAME: usize = 60;
// Bounds on what one account's file may hold, so a damaged file is never
// read whole: the book and, while changes wait, the server's copy of it.
const MAX_BYTES: usize = 16 * 1024 * 1024;
// The server's limits for one member (presence/bookmarks.mjs).
const MAX_ANSWER_BYTES: u64 = 4 * 1024 * 1024;
const MAX_BOOKMARKS: usize = 1000;
const MAX_LISTS: usize = 100;
const MAX_TEXT: usize = 120;
const MAX_RESULT: usize = 32;
const MAX_PULL_NUMBER: u32 = 1_000_000;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const ROLES: [&str; 4] = ["guild", "tank", "healer", "dps"];
/// The largest whole number JSON carries exactly.
const MAX_ID: u64 = (1 << 53) - 1;
/// Ids below this were counted up from 1 by Brick 0.10.0, where two
/// computers could give different bookmarks the same one.
const COUNTED_IDS: u64 = 1 << 32;
/// How many sent books without an answer are remembered.
const MAX_UNANSWERED: usize = 3;
/// How long a change that could not be sent waits before the next try. The
/// wait doubles up to ten times this while the server stays out of reach.
const RETRY: Duration = if cfg!(test) {
    Duration::from_millis(20)
} else {
    Duration::from_secs(30)
};

/// Where a bookmark plays from.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Source {
    /// A followed guild's pull in RWF Guilds, on one of its streams.
    Rwf {
        guild: String,
        raid: String,
        difficulty: u64,
        encounter: u64,
        pull: u64,
        pov: String,
    },
    /// A pull of the member's own guild, on one raider's VOD.
    Guild {
        pull: Box<crate::warcraftlogs::Pull>,
        user_id: String,
        /// "twitch" or "youtube", and the VOD's id there.
        provider: String,
        recording_id: String,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Bookmark {
    pub id: u64,
    #[serde(default)]
    pub name: String,
    /// Time into the pull.
    pub at_ms: i64,
    // What a row shows, kept so the list reads without loading the pull again.
    pub boss: String,
    pub pull_number: u32,
    #[serde(default)]
    pub result: String,
    pub length_ms: i64,
    /// The raider or stream the video is from.
    pub raider: String,
    /// "guild", "tank", "healer" or "dps" when known.
    #[serde(default)]
    pub role: Option<String>,
    /// The followed guild's name; empty for the member's own guild.
    #[serde(default)]
    pub guild_name: String,
    #[serde(default)]
    pub lists: Vec<u64>,
    pub source: Source,
}

impl Bookmark {
    pub fn is_rwf(&self) -> bool {
        matches!(self.source, Source::Rwf { .. })
    }

    /// The name, or the pull and time when it has none.
    pub fn label(&self) -> String {
        if self.name.is_empty() {
            format!("Pull {} at {}", self.pull_number, clock(self.at_ms))
        } else {
            self.name.clone()
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct List {
    pub id: u64,
    pub name: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Book {
    #[serde(default)]
    next_id: u64,
    #[serde(default)]
    pub bookmarks: Vec<Bookmark>,
    #[serde(default)]
    pub lists: Vec<List>,
}

/// A time into a pull as the seek bars show it: whole seconds, never ahead
/// of the video.
pub fn clock(ms: i64) -> String {
    let seconds = ms.max(0) / 1000;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// One line of text as the server stores it: composed, without control
/// characters, single spaces, at most `limit` characters.
fn clean(text: &str, limit: usize) -> String {
    use unicode_normalization::UnicodeNormalization;
    // U+FEFF is a space to the server's blank check (JavaScript's trim).
    let plain: String = text
        .nfc()
        .map(|c| {
            if c.is_control() || c == '\u{feff}' {
                ' '
            } else {
                c
            }
        })
        .collect();
    let line = plain.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = line.chars().take(limit).collect();
    cut.trim_end().to_owned()
}

fn token(text: &str, limit: usize, allowed: impl Fn(u8) -> bool) -> bool {
    !text.is_empty() && text.len() <= limit && text.bytes().all(allowed)
}

/// An id no other computer of the member makes at the same moment: the time
/// in milliseconds with ten random bits behind it. Two computers that both
/// counted up from the same number gave different bookmarks the same id.
fn fresh_id() -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);
    id_at(now, uuid::Uuid::new_v4().as_u128() as u64)
}

fn id_at(now_ms: u64, random: u64) -> u64 {
    (now_ms.min((1 << 43) - 1) << 10) | (random & 0x3ff)
}

impl Bookmark {
    /// Brings the bookmark within what the server takes, so one odd name
    /// from Warcraft Logs, Twitch or YouTube never holds back the whole
    /// book. `false` when it can't be.
    fn fit(&mut self) -> bool {
        self.name = clean(&self.name, MAX_NAME);
        self.boss = clean(&self.boss, MAX_TEXT);
        self.result = clean(&self.result, MAX_RESULT);
        self.raider = clean(&self.raider, MAX_TEXT);
        self.guild_name = clean(&self.guild_name, MAX_TEXT);
        self.pull_number = self.pull_number.min(MAX_PULL_NUMBER);
        self.length_ms = self.length_ms.clamp(0, DAY_MS);
        self.at_ms = self.at_ms.clamp(0, self.length_ms);
        if self
            .role
            .as_deref()
            .is_some_and(|role| !ROLES.contains(&role))
        {
            self.role = None;
        }
        let known = |id: u64| (1..=MAX_ID).contains(&id);
        match &mut self.source {
            Source::Rwf {
                guild,
                raid,
                difficulty,
                encounter,
                pull,
                pov,
            } => {
                *guild = clean(guild, MAX_TEXT);
                *raid = clean(raid, MAX_TEXT);
                *pov = clean(pov, MAX_TEXT);
                !guild.is_empty()
                    && !raid.is_empty()
                    && (1..=99).contains(difficulty)
                    && known(*encounter)
                    && known(*pull)
            }
            Source::Guild {
                pull,
                user_id,
                provider,
                recording_id,
            } => {
                pull.name = clean(&pull.name, MAX_TEXT);
                pull.last_phase = pull.last_phase.filter(|phase| *phase <= 1000);
                pull.remaining = pull
                    .remaining
                    .filter(|left| left.is_finite() && (0.0..=100.0).contains(left));
                pull.friendly_players = pull.friendly_players.take().filter(|players| {
                    players.len() <= 100
                        && players.iter().all(|id| (1..=i32::MAX as u64).contains(id))
                });
                token(user_id, 20, |byte| byte.is_ascii_digit())
                    && matches!(provider.as_str(), "twitch" | "youtube")
                    && token(recording_id, 64, |byte| {
                        byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
                    })
                    && token(&pull.report, 64, |byte| byte.is_ascii_alphanumeric())
                    && known(pull.id)
                    && known(pull.encounter)
                    && pull.difficulty <= 99
                    && pull.report_start_ms >= 0
                    && pull.start_ms >= 0
                    && pull.end_ms >= pull.start_ms
                    && pull.end_ms - pull.start_ms <= DAY_MS
            }
        }
    }
}

impl Book {
    fn take_id(&mut self) -> u64 {
        let highest = self
            .bookmarks
            .iter()
            .map(|bookmark| bookmark.id)
            .chain(self.lists.iter().map(|list| list.id))
            .max()
            .unwrap_or(0);
        let last = self.next_id.max(highest);
        let fresh = fresh_id();
        // Not past the last id (two saves in one millisecond, or a clock set
        // back): still above it, by a random step, so two computers that
        // both count on from the same book stay apart.
        self.next_id = if fresh > last {
            fresh
        } else {
            last + 1 + (fresh & 0x3ff)
        };
        self.next_id
    }

    /// Saves a bookmark and returns its id; `None` when the book is full or
    /// the bookmark is not one the server would keep.
    pub fn add(&mut self, mut bookmark: Bookmark) -> Option<u64> {
        if self.bookmarks.len() >= MAX_BOOKMARKS || !bookmark.fit() {
            return None;
        }
        bookmark.id = self.take_id();
        bookmark
            .lists
            .retain(|id| self.lists.iter().any(|list| list.id == *id));
        bookmark.lists.dedup();
        let id = bookmark.id;
        self.bookmarks.push(bookmark);
        Some(id)
    }

    pub fn get(&self, id: u64) -> Option<&Bookmark> {
        self.bookmarks.iter().find(|bookmark| bookmark.id == id)
    }

    fn list(&self, id: u64) -> Option<&List> {
        self.lists.iter().find(|list| list.id == id)
    }

    /// The same bookmarks and lists; the next id to hand out is not part of
    /// what the member sees.
    fn same(&self, other: &Book) -> bool {
        self.bookmarks == other.bookmarks && self.lists == other.lists
    }

    pub fn rename(&mut self, id: u64, name: &str) {
        if let Some(bookmark) = self.bookmarks.iter_mut().find(|b| b.id == id) {
            bookmark.name = clean(name, MAX_NAME);
        }
    }

    /// Moves a bookmark to another time in its pull.
    pub fn set_time(&mut self, id: u64, at_ms: i64) {
        if let Some(bookmark) = self.bookmarks.iter_mut().find(|b| b.id == id) {
            bookmark.at_ms = at_ms.clamp(0, bookmark.length_ms.max(0));
        }
    }

    pub fn set_in_list(&mut self, id: u64, list: u64, on: bool) {
        if !self.lists.iter().any(|entry| entry.id == list) {
            return;
        }
        if let Some(bookmark) = self.bookmarks.iter_mut().find(|b| b.id == id) {
            bookmark.lists.retain(|entry| *entry != list);
            if on {
                bookmark.lists.push(list);
            }
        }
    }

    pub fn remove(&mut self, id: u64) {
        self.bookmarks.retain(|bookmark| bookmark.id != id);
    }

    /// Adds a list; `None` for an empty name or a full book.
    pub fn add_list(&mut self, name: &str) -> Option<u64> {
        let name = clean(name, MAX_LIST_NAME);
        if name.is_empty() || self.lists.len() >= MAX_LISTS {
            return None;
        }
        let id = self.take_id();
        self.lists.push(List { id, name });
        Some(id)
    }

    pub fn rename_list(&mut self, id: u64, name: &str) {
        let name = clean(name, MAX_LIST_NAME);
        if name.is_empty() {
            return;
        }
        if let Some(list) = self.lists.iter_mut().find(|list| list.id == id) {
            list.name = name;
        }
    }

    /// Deletes a list. Its bookmarks stay, as a YouTube playlist's videos do.
    pub fn delete_list(&mut self, id: u64) {
        self.lists.retain(|list| list.id != id);
        for bookmark in &mut self.bookmarks {
            bookmark.lists.retain(|list| *list != id);
        }
    }

    pub fn count_in(&self, list: u64) -> usize {
        self.bookmarks
            .iter()
            .filter(|bookmark| bookmark.lists.contains(&list))
            .count()
    }

    /// Why `add` saved nothing, for the member.
    pub fn refusal(&self) -> &'static str {
        if self.bookmarks.len() >= MAX_BOOKMARKS {
            "You have 1000 bookmarks. Remove one to add another."
        } else {
            "This moment can't be bookmarked."
        }
    }

    fn within_limits(&self) -> bool {
        self.bookmarks.len() <= MAX_BOOKMARKS && self.lists.len() <= MAX_LISTS
    }
}

/// The file on this computer: the book, the server revision it matches, and
/// whether it holds changes the server has not taken yet.
#[derive(Default, Deserialize, Serialize)]
struct Saved {
    #[serde(flatten)]
    book: Book,
    #[serde(default)]
    synced: u64,
    #[serde(default)]
    dirty: bool,
    /// The book as the server held it at `synced`, kept while `dirty` so a
    /// change made on another computer can be merged with this one's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base: Option<Book>,
    /// Books sent on `synced` whose answer never came. The server may hold
    /// one of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sent: Vec<Book>,
}

/// The member's book as their guild's server holds it.
pub struct Remote {
    pub revision: u64,
    pub book: Book,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The server holds a newer book than the one this change was made on.
    Stale,
    /// Not reachable right now.
    Later,
    /// The server will not take this request; trying again would not help.
    Refused,
}

pub trait Server: Send + Sync {
    fn load(&self) -> Result<Remote, Failure>;
    /// Replaces the book made on `revision`; answers the new revision and
    /// the book as the server keeps it, which can be less than was sent.
    fn save(&self, revision: u64, book: &Book) -> Result<Remote, Failure>;
}

/// The signed-in member's book at `/v1/bookmarks` of one guild.
struct Http {
    user_id: String,
    guild_id: String,
}

#[derive(Deserialize)]
struct Wire {
    revision: u64,
    #[serde(default)]
    available: Option<bool>,
    #[serde(default)]
    next_id: u64,
    // Absent is not empty: an answer without the book says nothing about it.
    #[serde(default)]
    bookmarks: Option<Vec<Bookmark>>,
    #[serde(default)]
    lists: Option<Vec<List>>,
}

impl Http {
    /// The revision, and the book when the answer holds one.
    fn call(
        &self,
        method: reqwest::Method,
        body: Option<serde_json::Value>,
    ) -> Result<(u64, Option<Book>), Failure> {
        let access = crate::discord_auth::current_access_token().map_err(|_| Failure::Later)?;
        // Never another account's or guild's book.
        if access.user_id != self.user_id || access.guild_id != self.guild_id {
            return Err(Failure::Later);
        }
        let url = access
            .endpoint("/v1/bookmarks")
            .map_err(|_| Failure::Later)?;
        let mut request = crate::presence::http_client()
            .map_err(|_| Failure::Later)?
            .request(method, url)
            .timeout(Duration::from_secs(20))
            .bearer_auth(access.secret());
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().map_err(|_| Failure::Later)?;
        let status = response.status();
        if status.as_u16() == 409 {
            return Err(Failure::Stale);
        }
        if !status.is_success() {
            // 401 and 403 are about the sign-in, which Brick renews by
            // itself, not about the book: they are tried again too.
            let later =
                status.is_server_error() || matches!(status.as_u16(), 401 | 403 | 408 | 429);
            return Err(if later {
                Failure::Later
            } else {
                Failure::Refused
            });
        }
        let bytes = crate::download::read_response(response, MAX_ANSWER_BYTES, "Bookmark request")
            .map_err(|_| Failure::Later)?;
        let wire: Wire = serde_json::from_slice(&bytes).map_err(|_| Failure::Later)?;
        if wire.available == Some(false) {
            return Err(Failure::Later);
        }
        let book = match (wire.bookmarks, wire.lists) {
            (Some(bookmarks), Some(lists)) => Some(Book {
                next_id: wire.next_id,
                bookmarks,
                lists,
            }),
            _ => None,
        };
        if book.as_ref().is_some_and(|book| !book.within_limits()) {
            return Err(Failure::Later);
        }
        Ok((wire.revision, book))
    }
}

impl Server for Http {
    fn load(&self) -> Result<Remote, Failure> {
        match self.call(reqwest::Method::GET, None)? {
            (revision, Some(book)) => Ok(Remote { revision, book }),
            _ => Err(Failure::Later),
        }
    }

    fn save(&self, revision: u64, book: &Book) -> Result<Remote, Failure> {
        let mut body = serde_json::to_value(book).map_err(|_| Failure::Refused)?;
        body.as_object_mut()
            .ok_or(Failure::Refused)?
            .insert("revision".into(), revision.into());
        let (revision, kept) = self.call(reqwest::Method::PUT, Some(body))?;
        Ok(Remote {
            revision,
            // A server that answers with the revision alone kept what was sent.
            book: kept.unwrap_or_else(|| book.clone()),
        })
    }
}

/// What the Bookmarks page says about the server copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sent {
    /// Nothing waits to be sent, or this book has no server.
    Settled,
    /// A change is on its way.
    Sending,
    /// A change could not be sent; it is kept here and tried again.
    Waiting,
    /// The server did not take the book; it is kept here and sent again
    /// with the next change or the next start.
    Refused,
}

enum Step {
    Done,
    Again,
    Later,
}

struct State {
    path: Option<PathBuf>,
    book: Book,
    /// False while the account's file is still being read; nothing is saved
    /// until then, so a slow disk never loses what was there.
    ready: bool,
    writing: bool,
    revision: u64,
    server: Option<Arc<dyn Server>>,
    /// The server revision `base` was read or saved at.
    synced: u64,
    /// The book as the server held it at `synced`.
    base: Book,
    /// The book holds changes the server has not taken yet.
    dirty: bool,
    /// Books sent on `synced` whose answer never came: the server may hold
    /// one of them instead of `base`.
    sent: Vec<Book>,
    syncing: bool,
    /// The last try to send or read failed.
    failed: bool,
    /// Asked to sync while a worker was waiting to try again.
    nudged: bool,
    /// Tells the window to draw again after a background change.
    changed: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl State {
    fn new(path: Option<PathBuf>, server: Option<Arc<dyn Server>>, ready: bool) -> Self {
        Self {
            path,
            book: Book::default(),
            ready,
            writing: false,
            revision: 0,
            server,
            synced: 0,
            base: Book::default(),
            dirty: false,
            sent: Vec::new(),
            syncing: false,
            failed: false,
            nudged: false,
            changed: None,
        }
    }
}

/// One account's book, shared by the views that show it.
#[derive(Clone)]
pub struct Store(Arc<Mutex<State>>);

impl Default for Store {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl Store {
    pub fn in_memory() -> Self {
        Self(Arc::new(Mutex::new(State::new(None, None, true))))
    }

    /// The signed-in account's book in one guild, read off the GUI thread
    /// and then brought in line with that guild's server.
    pub fn for_account(user_id: &str, guild_id: &str) -> Self {
        // Both ids are Discord's numbers; anything else never names a file.
        let named = |id: &str, limit: usize| {
            !id.is_empty() && id.len() <= limit && id.bytes().all(|byte| byte.is_ascii_digit())
        };
        if !named(user_id, 32) || !named(guild_id, 20) {
            return Self::in_memory();
        }
        let Ok(dir) = crate::addon::config_dir() else {
            return Self::in_memory();
        };
        Self::open(
            dir.join(format!("bookmarks-{user_id}-{guild_id}.json")),
            Some(Arc::new(Http {
                user_id: user_id.to_owned(),
                guild_id: guild_id.to_owned(),
            })),
        )
    }

    fn open(path: PathBuf, server: Option<Arc<dyn Server>>) -> Self {
        let store = Self(Arc::new(Mutex::new(State::new(
            Some(path.clone()),
            server,
            false,
        ))));
        let loading = store.clone();
        let read = move || {
            let mut saved = read_saved(&path);
            // A file another program holds for a moment is read again.
            for _ in 0..3 {
                if !matches!(saved, Err(Unusable::Unread)) {
                    break;
                }
                thread::sleep(Duration::from_millis(200));
                saved = read_saved(&path);
            }
            if let Ok(mut state) = loading.0.lock() {
                match saved {
                    Ok(saved) => {
                        state.synced = saved.synced;
                        state.dirty = saved.dirty && state.server.is_some();
                        // A file from Brick 0.10.0 holds no base. With unsent
                        // changes it is unknown, and an empty one merges to
                        // everything both sides hold.
                        state.base = match saved.base {
                            Some(base) => base,
                            None if state.dirty => Book::default(),
                            None => saved.book.clone(),
                        };
                        if state.server.is_some() {
                            state.sent = saved.sent;
                            state.sent.truncate(MAX_UNANSWERED);
                        }
                        state.book = saved.book;
                    }
                    // A file that can't be used is set aside, never written
                    // over: the server's copy fills the book again.
                    Err(Unusable::Damaged) if set_aside(&path) => {}
                    // A file that can't be read or moved is left alone: the
                    // book stays in memory and nothing is sent in its place.
                    Err(_) => {
                        state.path = None;
                        state.server = None;
                    }
                }
                state.ready = true;
                state.revision += 1;
            }
            loading.notify();
            loading.sync();
        };
        if thread::Builder::new()
            .name("bookmarks-load".into())
            .spawn(read)
            .is_err()
        {
            if let Ok(mut state) = store.0.lock() {
                state.path = None;
                state.server = None;
                state.ready = true;
            }
        }
        store
    }

    /// Runs `changed` whenever the book or its sync state changes off the
    /// GUI thread, so the window draws it without waiting for the mouse.
    pub fn on_change(&self, changed: impl Fn() + Send + Sync + 'static) {
        if let Ok(mut state) = self.0.lock() {
            state.changed = Some(Arc::new(changed));
        }
    }

    fn notify(&self) {
        let changed = self.0.lock().ok().and_then(|state| state.changed.clone());
        if let Some(changed) = changed {
            changed();
        }
    }

    pub fn ready(&self) -> bool {
        self.0.lock().is_ok_and(|state| state.ready)
    }

    pub fn watched(&self) -> bool {
        self.0.lock().is_ok_and(|state| state.changed.is_some())
    }

    /// The book, unless it is still the one read at `revision`. The number
    /// goes up with every change, here or from the server, so a view copies
    /// the book only when it changed.
    pub fn newer_than(&self, revision: Option<u64>) -> Option<(u64, Book)> {
        let state = self.0.lock().ok()?;
        (revision != Some(state.revision)).then(|| (state.revision, state.book.clone()))
    }

    pub fn sent(&self) -> Sent {
        match self.0.lock() {
            Ok(state) if state.dirty && state.failed && state.syncing => Sent::Waiting,
            Ok(state) if state.dirty && state.failed => Sent::Refused,
            Ok(state) if state.dirty => Sent::Sending,
            _ => Sent::Settled,
        }
    }

    pub fn read<R>(&self, read: impl FnOnce(&Book) -> R) -> Option<R> {
        self.0.lock().ok().map(|state| read(&state.book))
    }

    #[cfg(test)]
    pub fn snapshot(&self) -> Book {
        self.read(Book::clone).unwrap_or_default()
    }

    /// Changes the book and saves it. Does nothing until the file was read.
    pub fn change<R>(&self, change: impl FnOnce(&mut Book) -> R) -> Option<R> {
        let mut state = self.0.lock().ok()?;
        if !state.ready {
            return None;
        }
        let before = state.book.clone();
        let result = change(&mut state.book);
        if state.book == before {
            return Some(result);
        }
        state.dirty = state.server.is_some() && !state.book.same(&state.base);
        self.save(&mut state);
        drop(state);
        self.sync();
        Some(result)
    }

    /// Writes the changed state to this computer's file.
    fn save(&self, state: &mut State) {
        state.revision += 1;
        if !state.writing && state.path.is_some() {
            state.writing = true;
            let pending = self.clone();
            // One writer saves the latest book and exits once caught up.
            if thread::Builder::new()
                .name("bookmarks-save".into())
                .spawn(move || pending.write_pending())
                .is_err()
            {
                state.writing = false;
            }
        }
    }

    /// Sends what the server has not taken yet and takes what the server
    /// holds. One worker at a time; what can't be sent or read is tried
    /// again while this book is open, sooner when this is called again.
    pub fn sync(&self) {
        let Ok(mut state) = self.0.lock() else {
            return;
        };
        if !state.ready || state.server.is_none() {
            return;
        }
        if state.syncing {
            state.nudged = true;
            return;
        }
        state.syncing = true;
        state.nudged = false;
        let book = Arc::downgrade(&self.0);
        if thread::Builder::new()
            .name("bookmarks-sync".into())
            .spawn(move || sync_pending(book))
            .is_err()
        {
            state.syncing = false;
        }
    }

    fn sync_once(&self) -> Step {
        let (server, dirty, book, synced) = match self.0.lock() {
            Ok(state) => (
                state.server.clone(),
                state.dirty,
                state.book.clone(),
                state.synced,
            ),
            Err(_) => return Step::Done,
        };
        let Some(server) = server else {
            return self.stop_sync(false);
        };
        let mut stale = false;
        if dirty {
            // Kept until the answer comes: if it never does, the server may
            // hold this book, and a later merge has to start from it.
            let noted = match self.0.lock() {
                Ok(mut state) if state.sent.last().is_none_or(|last| !last.same(&book)) => {
                    if state.sent.len() >= MAX_UNANSWERED {
                        state.sent.remove(0);
                    }
                    state.sent.push(book.clone());
                    self.save(&mut state);
                    true
                }
                Ok(_) => false,
                Err(_) => return Step::Done,
            };
            // The server answered that it did not take this book.
            let untaken = |store: &Self| {
                if let (true, Ok(mut state)) = (noted, store.0.lock()) {
                    state.sent.pop();
                    store.save(&mut state);
                }
            };
            match server.save(synced, &book) {
                Ok(kept) => {
                    let Ok(mut state) = self.0.lock() else {
                        return Step::Done;
                    };
                    // The server's copy is the book now, with any change made
                    // here while this one was on its way; that change goes next.
                    state.book = merge(&state.book, &kept.book, &book);
                    state.synced = kept.revision;
                    state.dirty = !state.book.same(&kept.book);
                    state.base = kept.book;
                    // It took a save made on that revision, so no earlier one
                    // arrived or still can.
                    state.sent.clear();
                    state.failed = false;
                    self.save(&mut state);
                    if state.dirty {
                        return Step::Again;
                    }
                    state.syncing = false;
                    drop(state);
                    self.notify();
                    return Step::Done;
                }
                // Another computer's change got there first: read it below
                // and send the two together.
                Err(Failure::Stale) => {
                    untaken(self);
                    stale = true;
                }
                Err(Failure::Later) => return self.wait_sync(),
                Err(Failure::Refused) => {
                    untaken(self);
                    return self.stop_sync(true);
                }
            }
        }
        let remote = match server.load() {
            Ok(remote) => remote,
            Err(Failure::Refused) => return self.stop_sync(dirty),
            Err(_) => return self.wait_sync(),
        };
        let Ok(mut state) = self.0.lock() else {
            return Step::Done;
        };
        if stale && remote.revision == state.synced {
            // Told there is a newer book and given the same one: asking
            // again at once would only repeat that.
            drop(state);
            return self.wait_sync();
        }
        let shown = state.book.clone();
        let lost = remote.revision < state.synced
            || (remote.revision == state.synced && !remote.book.same(&state.base));
        if lost {
            // The server no longer holds the book this computer last sent.
            // Nothing says what it dropped, so both books are kept whole.
            state.book = merge(&shown, &remote.book, &Book::default());
        } else if remote.revision > state.synced {
            let base = base_with(&state.base, &state.sent, &remote.book);
            state.book = merge(&shown, &remote.book, &base);
        }
        // Otherwise the server holds `base` and there is nothing to take.
        if remote.revision != state.synced {
            // The server moved on: a save made on the old revision that has
            // not arrived by now is refused when it does.
            state.sent.clear();
        }
        state.base = remote.book;
        state.synced = remote.revision;
        state.dirty = !state.book.same(&state.base);
        state.failed = false;
        let changed = state.book != shown;
        self.save(&mut state);
        if state.dirty {
            return Step::Again;
        }
        state.syncing = false;
        drop(state);
        if changed {
            self.notify();
        }
        Step::Done
    }

    /// Nothing waiting to be sent and no worker running.
    #[cfg(test)]
    fn settled(&self) -> bool {
        self.0
            .lock()
            .is_ok_and(|state| state.ready && !state.dirty && !state.syncing)
    }

    fn stop_sync(&self, failed: bool) -> Step {
        let told = match self.0.lock() {
            Ok(mut state) => {
                state.syncing = false;
                std::mem::replace(&mut state.failed, failed) != failed
            }
            Err(_) => false,
        };
        if told {
            self.notify();
        }
        Step::Done
    }

    /// The server could not be reached: the worker stays and tries again.
    fn wait_sync(&self) -> Step {
        let told = match self.0.lock() {
            Ok(mut state) => !std::mem::replace(&mut state.failed, true),
            Err(_) => false,
        };
        if told {
            self.notify();
        }
        Step::Later
    }

    fn write_pending(&self) {
        loop {
            let (path, saved, revision) = match self.0.lock() {
                Ok(state) => (
                    state.path.clone(),
                    Saved {
                        book: state.book.clone(),
                        synced: state.synced,
                        dirty: state.dirty,
                        // Without unsent changes the base is the book itself.
                        base: state.dirty.then(|| state.base.clone()),
                        sent: state.sent.clone(),
                    },
                    state.revision,
                ),
                Err(_) => return,
            };
            if let (Some(path), Ok(bytes)) = (path, serde_json::to_vec(&saved)) {
                let _ = crate::atomic_file::write(&path, &bytes);
            }
            let Ok(mut state) = self.0.lock() else {
                return;
            };
            if state.revision == revision {
                state.writing = false;
                return;
            }
        }
    }
}

/// Runs until the book is in line with the server, or is no longer open.
fn sync_pending(book: Weak<Mutex<State>>) {
    let mut wait = RETRY;
    let mut rounds = 0;
    loop {
        let Some(open) = book.upgrade() else {
            return;
        };
        let step = Store(open).sync_once();
        match step {
            Step::Done => return,
            Step::Again if rounds < 5 => {
                rounds += 1;
                wait = RETRY;
            }
            // Many rounds in a row without settling: no faster than a retry.
            Step::Again | Step::Later => {
                rounds = 0;
                if !pause(&book, wait) {
                    return;
                }
                wait = (wait * 2).min(RETRY * 10);
            }
        }
    }
}

/// Waits before the next try, or less when `sync` is called meanwhile.
/// `false` once the book is no longer open.
fn pause(book: &Weak<Mutex<State>>, wait: Duration) -> bool {
    let slice = Duration::from_millis(250).min(wait);
    let mut waited = Duration::ZERO;
    while waited < wait {
        thread::sleep(slice);
        waited += slice;
        let Some(open) = book.upgrade() else {
            return false;
        };
        let Ok(mut state) = open.lock() else {
            return false;
        };
        if std::mem::take(&mut state.nudged) {
            break;
        }
    }
    true
}

/// The book to merge from when a save's answer never came. Where the server
/// holds a bookmark or list exactly as one of those saves sent it, that is
/// what both sides started from: a change made here since then is this
/// computer's change, not the server's.
fn base_with(base: &Book, sent: &[Book], remote: &Book) -> Book {
    let mut start = base.clone();
    for sent in sent {
        for theirs in &remote.bookmarks {
            if sent.get(theirs.id) == Some(theirs) {
                match start.bookmarks.iter_mut().find(|b| b.id == theirs.id) {
                    Some(held) => held.clone_from(theirs),
                    None => start.bookmarks.push(theirs.clone()),
                }
            }
        }
        for theirs in &remote.lists {
            if sent.list(theirs.id) == Some(theirs) {
                match start.lists.iter_mut().find(|l| l.id == theirs.id) {
                    Some(held) => held.clone_from(theirs),
                    None => start.lists.push(theirs.clone()),
                }
            }
        }
    }
    start
}

/// This computer's book and the server's, brought together. `base` is the
/// book both started from, as git merges two branches from their common
/// ancestor: what one side added, renamed, moved or removed since then is
/// applied to the other. Where both changed the same thing, this computer's
/// change is kept, and a change beats a removal; that rule is Brick's own.
fn merge(local: &Book, remote: &Book, base: &Book) -> Book {
    let mut lists: Vec<List> = Vec::new();
    for theirs in &remote.lists {
        let was = base.list(theirs.id);
        match local.list(theirs.id) {
            Some(ours) if was.is_none_or(|was| was.name != ours.name) => lists.push(ours.clone()),
            Some(_) => lists.push(theirs.clone()),
            // Deleted here; kept only when it was renamed there since.
            None if was.is_some_and(|was| was.name == theirs.name) => {}
            None => lists.push(theirs.clone()),
        }
    }
    for ours in &local.lists {
        if remote.list(ours.id).is_some() {
            continue;
        }
        // Not on the server: new here, or deleted there and kept only when
        // it was renamed here since.
        if base.list(ours.id).is_none_or(|was| was.name != ours.name) {
            lists.push(ours.clone());
        }
    }
    lists.truncate(MAX_LISTS);
    let kept = |ids: &[u64]| -> Vec<u64> {
        let mut seen = Vec::new();
        for id in ids {
            if lists.iter().any(|list| list.id == *id) && !seen.contains(id) {
                seen.push(*id);
            }
        }
        seen
    };
    // The lists a side means a bookmark to be in. Deleting a list takes it
    // off every bookmark, which is the list's change, not the bookmark's: a
    // list one side deleted counts as the bookmark had it before.
    let meant = |side: &Book, bookmark: &Bookmark, was: &Bookmark| -> Vec<u64> {
        let mut ids = bookmark.lists.clone();
        ids.extend(
            was.lists
                .iter()
                .filter(|id| side.list(**id).is_none() && !bookmark.lists.contains(id)),
        );
        ids
    };
    // A bookmark's own changes: its name, its time and the lists it is in.
    let differs = |side: &Book, now: &Bookmark, was: &Bookmark| {
        let (mut now_lists, mut was_lists) = (kept(&meant(side, now, was)), kept(&was.lists));
        now_lists.sort_unstable();
        was_lists.sort_unstable();
        now.name != was.name || now.at_ms != was.at_ms || now_lists != was_lists
    };
    let mut bookmarks: Vec<Bookmark> = Vec::new();
    // This computer's bookmarks that share an id with another bookmark.
    let mut renumbered: Vec<Bookmark> = Vec::new();
    for theirs in &remote.bookmarks {
        let was = base.get(theirs.id);
        match (local.get(theirs.id), was) {
            (Some(ours), Some(was)) => {
                // The server's copy, with what this computer changed since.
                let mut both = theirs.clone();
                if ours.name != was.name {
                    both.name.clone_from(&ours.name);
                }
                if ours.at_ms != was.at_ms {
                    both.at_ms = ours.at_ms;
                }
                let ours_lists = meant(local, ours, was);
                both.lists = meant(remote, theirs, was);
                both.lists
                    .retain(|id| !was.lists.contains(id) || ours_lists.contains(id));
                both.lists
                    .extend(ours_lists.iter().filter(|id| !was.lists.contains(id)));
                bookmarks.push(both);
            }
            // Brick 0.10.0 counted ids up from 1 on every computer, so two
            // different bookmarks can hold one id. With nothing to say they
            // are one bookmark, both are kept.
            (Some(ours), None) if ours.id < COUNTED_IDS && unlike(ours, theirs) => {
                bookmarks.push(theirs.clone());
                renumbered.push(ours.clone());
            }
            // Saved here and already on the server: this computer's is the newer.
            (Some(ours), None) => bookmarks.push(ours.clone()),
            (None, Some(was)) if !differs(remote, theirs, was) => {}
            (None, _) => bookmarks.push(theirs.clone()),
        }
    }
    for ours in &local.bookmarks {
        if remote.get(ours.id).is_some() {
            continue;
        }
        if base
            .get(ours.id)
            .is_none_or(|was| differs(local, ours, was))
        {
            bookmarks.push(ours.clone());
        }
    }
    bookmarks.truncate(MAX_BOOKMARKS);
    for bookmark in &mut bookmarks {
        bookmark.lists = kept(&bookmark.lists);
    }
    let mut merged = Book {
        next_id: local.next_id.max(remote.next_id),
        bookmarks,
        lists,
    };
    // The server takes each id once across bookmarks and lists.
    for index in 0..merged.bookmarks.len() {
        let id = merged.bookmarks[index].id;
        let taken = merged.lists.iter().any(|list| list.id == id)
            || merged.bookmarks[..index].iter().any(|other| other.id == id);
        if taken {
            merged.bookmarks[index].id = merged.take_id();
        }
    }
    for mut bookmark in renumbered {
        if merged.bookmarks.len() >= MAX_BOOKMARKS {
            break;
        }
        bookmark.id = merged.take_id();
        bookmark.lists = merged
            .lists
            .iter()
            .map(|list| list.id)
            .filter(|id| bookmark.lists.contains(id))
            .collect();
        merged.bookmarks.push(bookmark);
    }
    merged
}

/// Whether two bookmarks with one id differ in more than their lists.
fn unlike(a: &Bookmark, b: &Bookmark) -> bool {
    let mut b = b.clone();
    b.lists.clone_from(&a.lists);
    *a != b
}

enum Unusable {
    /// The file can't be opened or read right now.
    Unread,
    /// The file was read and is not a book.
    Damaged,
}

/// The book in `path`: empty when there is no file yet.
fn read_saved(path: &PathBuf) -> Result<Saved, Unusable> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Saved::default()),
        Err(_) => return Err(Unusable::Unread),
    };
    let mut bytes = Vec::new();
    file.take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| Unusable::Unread)?;
    if bytes.len() > MAX_BYTES {
        return Err(Unusable::Damaged);
    }
    let mut saved: Saved = serde_json::from_slice(&bytes).map_err(|_| Unusable::Damaged)?;
    if !saved.book.within_limits()
        || saved
            .base
            .as_ref()
            .is_some_and(|base| !base.within_limits())
        || saved.sent.iter().any(|sent| !sent.within_limits())
    {
        return Err(Unusable::Damaged);
    }
    for bookmark in &mut saved.book.bookmarks {
        bookmark.fit();
    }
    Ok(saved)
}

/// Moves a file that is not a book out of the way, keeping it beside the
/// book as `<name>.damaged`. `false` when it could not be moved.
fn set_aside(path: &std::path::Path) -> bool {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".damaged");
    std::fs::rename(path, path.with_file_name(name)).is_ok()
}

#[cfg(test)]
pub(crate) fn sample(name: &str, at_ms: i64) -> Bookmark {
    Bookmark {
        id: 0,
        name: name.into(),
        at_ms,
        boss: "Ula'tek".into(),
        pull_number: 296,
        result: "12.8% P3".into(),
        length_ms: 412_000,
        raider: "Guild stream".into(),
        role: Some("guild".into()),
        guild_name: "Liquid".into(),
        lists: Vec::new(),
        source: Source::Rwf {
            guild: "liquid".into(),
            raid: "the-venomous-abyss".into(),
            difficulty: 5,
            encounter: 3492,
            pull: 2,
            pov: "Guild stream".into(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bookmark_keeps_its_time_inside_the_pull_and_a_short_name() {
        let mut book = Book::default();
        let id = book.add(sample(&"x".repeat(200), 999_000)).unwrap();
        let saved = book.get(id).unwrap();
        assert_eq!(saved.at_ms, 412_000);
        assert_eq!(saved.name.chars().count(), MAX_NAME);
        book.set_time(id, -5);
        assert_eq!(book.get(id).unwrap().at_ms, 0);
        book.set_time(id, 134_000);
        book.rename(id, "  Phase 2   transition ");
        let saved = book.get(id).unwrap();
        assert_eq!(
            (saved.at_ms, saved.name.as_str()),
            (134_000, "Phase 2 transition")
        );
    }

    #[test]
    fn a_bookmark_without_a_name_reads_as_its_pull_and_time() {
        assert_eq!(sample("", 0).label(), "Pull 296 at 0:00");
        assert_eq!(sample("", 134_400).label(), "Pull 296 at 2:14");
        assert_eq!(sample("Soak", 0).label(), "Soak");
    }

    #[test]
    fn a_bookmark_can_be_in_several_lists_and_deleting_a_list_keeps_it() {
        let mut book = Book::default();
        let phase = book.add_list("Ula'tek phase 3").unwrap();
        let healing = book.add_list("Healer cooldowns").unwrap();
        assert_eq!(book.add_list("   "), None);
        // A space to the server's blank check, so one here too.
        assert_eq!(book.add_list("\u{feff}"), None);
        let id = book.add(sample("Double cast", 190_000)).unwrap();
        book.set_in_list(id, phase, true);
        book.set_in_list(id, healing, true);
        book.set_in_list(id, healing, true);
        book.set_in_list(id, 999, true);
        assert_eq!(book.get(id).unwrap().lists, vec![phase, healing]);
        assert_eq!((book.count_in(phase), book.count_in(healing)), (1, 1));
        book.rename_list(phase, "Last phase");
        book.rename_list(phase, "");
        assert_eq!(book.lists[0].name, "Last phase");
        book.delete_list(phase);
        assert_eq!(book.get(id).unwrap().lists, vec![healing]);
        assert_eq!(book.lists.len(), 1);
        book.set_in_list(id, healing, false);
        assert!(book.get(id).unwrap().lists.is_empty());
        book.remove(id);
        assert!(book.bookmarks.is_empty());
    }

    #[test]
    fn ids_are_never_reused_after_a_removal() {
        let mut book = Book::default();
        let first = book.add(sample("a", 0)).unwrap();
        book.remove(first);
        let second = book.add(sample("b", 0)).unwrap();
        let list = book.add_list("c").unwrap();
        assert!(first < second && second < list);
    }

    #[test]
    fn the_book_is_saved_per_account_and_read_back() {
        let dir = scratch();
        let path = dir.join("bookmarks-1.json");
        let store = Store::open(path.clone(), None);
        wait(|| store.ready());
        let id = store
            .change(|book| {
                let list = book.add_list("My mistakes").unwrap();
                let id = book.add(sample("Late defensive", 187_000)).unwrap();
                book.set_in_list(id, list, true);
                id
            })
            .unwrap();
        wait(|| read_saved(&path).is_ok_and(|saved| saved.book.get(id).is_some()));
        let again = Store::open(path.clone(), None);
        wait(|| again.ready());
        assert_eq!(again.snapshot(), store.snapshot());
        assert_eq!(again.snapshot().get(id).unwrap().lists.len(), 1);
        // Another account's file is another book.
        let other = Store::open(dir.join("bookmarks-2.json"), None);
        wait(|| other.ready());
        assert!(other.snapshot().bookmarks.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_damaged_file_is_set_aside_and_never_written_over() {
        let dir = scratch();
        let path = dir.join("bookmarks-1.json");
        std::fs::write(&path, b"{ not json").unwrap();
        let store = Store::open(path.clone(), None);
        wait(|| store.ready());
        let id = store
            .change(|book| book.add(sample("saved again", 0)).unwrap())
            .unwrap();
        wait(|| read_saved(&path).is_ok_and(|saved| saved.book.get(id).is_some()));
        assert_eq!(
            std::fs::read(dir.join("bookmarks-1.json.damaged")).unwrap(),
            b"{ not json"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_time_reads_as_the_seek_bar_shows_it() {
        assert_eq!(clock(83_999), "1:23");
        assert_eq!(clock(84_000), "1:24");
        assert_eq!(clock(-5), "0:00");
    }

    #[test]
    fn a_bookmark_is_brought_within_what_the_server_takes() {
        let mut book = Book::default();
        let mut odd = sample("Tab\there\u{0007} and\u{0085}there", 1_000);
        odd.boss = "x".repeat(300);
        odd.result = "y".repeat(40);
        odd.raider = "Cafe\u{0301}".into();
        odd.role = Some("officer".into());
        odd.length_ms = 3 * DAY_MS;
        odd.pull_number = 9_999_999;
        let id = book.add(odd).unwrap();
        let saved = book.get(id).unwrap();
        assert_eq!(saved.name, "Tab here and there");
        assert_eq!(
            (saved.boss.chars().count(), saved.result.chars().count()),
            (MAX_TEXT, MAX_RESULT)
        );
        assert_eq!(saved.raider, "Caf\u{00e9}");
        assert_eq!(
            (saved.role.clone(), saved.length_ms, saved.pull_number),
            (None, DAY_MS, MAX_PULL_NUMBER)
        );
        // What can't be made right is not saved at all.
        let mut wrong = sample("", 0);
        if let Source::Rwf { difficulty, .. } = &mut wrong.source {
            *difficulty = 0;
        }
        assert_eq!(book.add(wrong), None);
        let mut vod = guild_sample();
        assert!(book.add(vod.clone()).is_some());
        if let Source::Guild { recording_id, .. } = &mut vod.source {
            *recording_id = "../x".into();
        }
        assert_eq!(book.add(vod), None);
        assert_eq!(book.bookmarks.len(), 2);
    }

    fn guild_sample() -> Bookmark {
        let mut bookmark = sample("", 5_000);
        bookmark.source = Source::Guild {
            pull: Box::new(crate::warcraftlogs::Pull {
                report: "abcdefghABCDEFGH".into(),
                id: 7,
                encounter: 3492,
                // Warcraft Logs leaves the difficulty out of some fights.
                difficulty: 0,
                friendly_players: None,
                report_start_ms: 1_793_000_000_000,
                remaining: Some(22.6),
                name: "Ula'tek".into(),
                kill: false,
                last_phase: Some(3),
                last_phase_is_intermission: false,
                start_ms: 1_793_000_100_000,
                end_ms: 1_793_000_472_000,
                seconds: 0,
            }),
            user_id: "333".into(),
            provider: "twitch".into(),
            recording_id: "2345678901".into(),
        };
        bookmark
    }

    #[test]
    fn an_id_is_the_time_and_a_random_part_and_always_goes_up() {
        // Counting up from the same number gave two computers' bookmarks one id.
        assert_ne!(id_at(1_797_000_000_000, 1), id_at(1_797_000_000_000, 2));
        assert_ne!(id_at(1_797_000_000_000, 1), id_at(1_797_000_000_001, 1));
        assert_eq!(id_at(u64::MAX, u64::MAX), MAX_ID);
        let mut book = Book::default();
        let a = book.add(sample("a", 0)).unwrap();
        let b = book.add(sample("b", 0)).unwrap();
        let list = book.add_list("c").unwrap();
        assert!(a > 1 << 40 && a < b && b < list && list <= MAX_ID);
        // A book from Brick 0.10.0 counted from 1; its ids stay as they are.
        book.bookmarks[0].id = 1;
        assert!(book.add(sample("d", 0)).unwrap() > list);
    }

    fn named(book: &Book) -> Vec<(String, i64)> {
        let mut names: Vec<(String, i64)> = book
            .bookmarks
            .iter()
            .map(|bookmark| (bookmark.name.clone(), bookmark.at_ms))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn changes_on_both_computers_are_brought_together() {
        let mut base = Book::default();
        let list = base.add_list("Phase 3").unwrap();
        let gone = base.add_list("Deleted there").unwrap();
        let kept = base.add(sample("Kept", 1_000)).unwrap();
        let renamed = base.add(sample("Old name", 2_000)).unwrap();
        let removed_here = base.add(sample("Removed here", 3_000)).unwrap();
        let removed_there = base.add(sample("Removed there", 4_000)).unwrap();
        let edited_here = base
            .add(sample("Removed there, moved here", 5_000))
            .unwrap();
        let listed = base
            .add(sample("Removed here, in a list deleted there", 6_000))
            .unwrap();
        base.set_in_list(listed, gone, true);

        let mut here = base.clone();
        here.rename(renamed, "New name");
        here.remove(removed_here);
        here.remove(listed);
        here.set_time(edited_here, 5_500);
        here.set_in_list(kept, list, true);
        here.add(sample("Added here", 7_000)).unwrap();
        here.add_list("Made here").unwrap();

        let mut there = base.clone();
        // Made at another moment, as on a second computer.
        there.next_id += 1 << 20;
        there.set_time(renamed, 2_500);
        there.remove(removed_there);
        there.remove(edited_here);
        there.delete_list(gone);
        there.rename_list(list, "Last phase");
        there.add(sample("Added there", 8_000)).unwrap();

        let merged = merge(&here, &there, &base);
        assert_eq!(
            named(&merged),
            vec![
                ("Added here".to_string(), 7_000),
                ("Added there".to_string(), 8_000),
                ("Kept".to_string(), 1_000),
                // Renamed on one computer and moved on the other: both hold.
                ("New name".to_string(), 2_500),
                // A change beats a removal.
                ("Removed there, moved here".to_string(), 5_500),
            ]
        );
        let lists: Vec<&str> = merged.lists.iter().map(|list| list.name.as_str()).collect();
        assert_eq!(lists, vec!["Last phase", "Made here"]);
        assert_eq!(merged.get(kept).unwrap().lists, vec![list]);
        // Both computers reach the same book whichever merges first.
        let other = merge(&there, &here, &base);
        assert_eq!(named(&other), named(&merged));
        // A merge with nothing new on one side is the other side's book.
        assert!(merge(&base, &there, &base).same(&there));
        assert!(merge(&here, &base, &base).same(&here));
        // Without a common start nothing is dropped.
        let all = merge(&here, &there, &Book::default());
        assert_eq!(all.bookmarks.len(), 8);
        assert_eq!(all.lists.len(), 3);
    }

    #[derive(Default)]
    struct Held {
        revision: u64,
        book: Book,
        offline: bool,
        /// Takes the next save and loses the answer on its way back.
        lose_answer: bool,
        refuse: bool,
        /// Bookmarks of this name are not kept, as those on a deleted
        /// member's VODs are not.
        drops: Option<String>,
        saves: usize,
    }

    /// One member's book on the server: a save must name the revision held.
    #[derive(Default)]
    struct Fake(Mutex<Held>);

    impl Server for Fake {
        fn load(&self) -> Result<Remote, Failure> {
            let held = self.0.lock().unwrap();
            if held.offline {
                return Err(Failure::Later);
            }
            Ok(Remote {
                revision: held.revision,
                book: held.book.clone(),
            })
        }

        fn save(&self, revision: u64, book: &Book) -> Result<Remote, Failure> {
            let mut held = self.0.lock().unwrap();
            if held.offline {
                return Err(Failure::Later);
            }
            if held.refuse {
                return Err(Failure::Refused);
            }
            if revision != held.revision {
                return Err(Failure::Stale);
            }
            held.revision += 1;
            held.book = book.clone();
            if let Some(dropped) = held.drops.clone() {
                held.book
                    .bookmarks
                    .retain(|bookmark| bookmark.name != dropped);
            }
            held.saves += 1;
            if std::mem::take(&mut held.lose_answer) {
                held.offline = true;
                return Err(Failure::Later);
            }
            Ok(Remote {
                revision: held.revision,
                book: held.book.clone(),
            })
        }
    }

    fn computer(dir: &std::path::Path, name: &str, server: &Arc<Fake>) -> Store {
        let store = Store::open(dir.join(name), Some(server.clone()));
        wait(|| store.ready());
        wait(|| store.settled());
        store
    }

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("brick-bookmarks-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn every_change_reaches_the_server_and_the_members_other_computer() {
        let dir = scratch();
        let server = Arc::new(Fake::default());
        let first = computer(&dir, "first.json", &server);
        let id = first
            .change(|book| book.add(sample("Late defensive", 187_000)).unwrap())
            .unwrap();
        wait(|| first.settled());
        let second = computer(&dir, "second.json", &server);
        assert_eq!(second.snapshot().bookmarks, first.snapshot().bookmarks);

        second.change(|book| book.rename(id, "Renamed"));
        second.change(|book| book.add_list("My mistakes"));
        wait(|| second.settled());
        first.sync();
        wait(|| first.snapshot().same(&second.snapshot()));
        assert_eq!(first.snapshot().get(id).unwrap().name, "Renamed");

        first.change(|book| book.remove(id));
        wait(|| first.settled());
        second.sync();
        wait(|| second.snapshot().bookmarks.is_empty());
        assert_eq!(second.snapshot().lists.len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_change_made_offline_is_sent_once_the_server_answers() {
        let dir = scratch();
        let server = Arc::new(Fake::default());
        let store = computer(&dir, "first.json", &server);
        let told = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = told.clone();
        store.on_change(move || {
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        server.0.lock().unwrap().offline = true;
        store.change(|book| book.add(sample("Offline", 1_000)));
        std::thread::sleep(RETRY * 3);
        assert_eq!(server.0.lock().unwrap().saves, 0);
        // The page can say so, and is told to draw it.
        assert_eq!(store.sent(), Sent::Waiting);
        assert!(told.load(std::sync::atomic::Ordering::SeqCst) >= 1);
        // Still waiting to be sent after Brick restarts, with the book the
        // server held so a merge is still possible then.
        wait(|| {
            read_saved(&dir.join("first.json"))
                .is_ok_and(|saved| saved.dirty && saved.base.is_some())
        });
        server.0.lock().unwrap().offline = false;
        wait(|| server.0.lock().unwrap().book.bookmarks.len() == 1);
        wait(|| store.settled());
        assert_eq!(store.sent(), Sent::Settled);
        wait(|| {
            read_saved(&dir.join("first.json"))
                .is_ok_and(|saved| !saved.dirty && saved.base.is_none())
        });
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_book_that_could_not_be_read_at_start_is_read_once_the_server_answers() {
        let dir = scratch();
        let server = Arc::new(Fake::default());
        let first = computer(&dir, "first.json", &server);
        first.change(|book| book.add(sample("From the other computer", 1_000)));
        wait(|| first.settled());
        server.0.lock().unwrap().offline = true;
        let second = Store::open(dir.join("second.json"), Some(server.clone()));
        wait(|| second.ready());
        std::thread::sleep(RETRY * 2);
        assert!(second.snapshot().bookmarks.is_empty());
        server.0.lock().unwrap().offline = false;
        // Nothing asks again: the worker kept trying on its own.
        wait(|| second.snapshot().bookmarks.len() == 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn changes_made_on_two_computers_at_once_are_both_kept() {
        let dir = scratch();
        let server = Arc::new(Fake::default());
        let first = computer(&dir, "first.json", &server);
        let shared = first
            .change(|book| book.add(sample("Shared", 500)).unwrap())
            .unwrap();
        wait(|| first.settled());
        let second = computer(&dir, "second.json", &server);
        server.0.lock().unwrap().offline = true;
        second.change(|book| book.add(sample("Second", 2_000)));
        second.change(|book| book.rename(shared, "Renamed on the second"));
        wait(|| second.sent() == Sent::Waiting);
        server.0.lock().unwrap().offline = false;
        first.change(|book| book.add(sample("First", 1_000)));
        first.change(|book| book.set_time(shared, 900));
        wait(|| first.settled());
        // The second computer finds a newer book, and sends both together.
        second.sync();
        wait(|| second.settled());
        first.sync();
        wait(|| first.snapshot().same(&second.snapshot()));
        assert_eq!(
            named(&first.snapshot()),
            vec![
                ("First".to_string(), 1_000),
                ("Renamed on the second".to_string(), 900),
                ("Second".to_string(), 2_000),
            ]
        );
        assert!(server.0.lock().unwrap().book.same(&first.snapshot()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_save_whose_answer_was_lost_is_not_made_twice() {
        let dir = scratch();
        let server = Arc::new(Fake::default());
        let store = computer(&dir, "first.json", &server);
        server.0.lock().unwrap().lose_answer = true;
        let id = store
            .change(|book| book.add(sample("Sent once", 1_000)).unwrap())
            .unwrap();
        wait(|| server.0.lock().unwrap().saves == 1);
        // Changed again before the server could be reached.
        store.change(|book| book.rename(id, "Renamed since"));
        server.0.lock().unwrap().offline = false;
        store.sync();
        wait(|| store.settled());
        assert_eq!(
            named(&store.snapshot()),
            vec![("Renamed since".to_string(), 1_000)]
        );
        assert!(server.0.lock().unwrap().book.same(&store.snapshot()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_change_undone_after_a_lost_answer_stays_undone() {
        let dir = scratch();
        let server = Arc::new(Fake::default());
        let store = computer(&dir, "first.json", &server);
        let kept = store
            .change(|book| book.add(sample("Kept", 500)).unwrap())
            .unwrap();
        wait(|| store.settled());
        server.0.lock().unwrap().lose_answer = true;
        let id = store
            .change(|book| {
                book.rename(kept, "Renamed, then named back");
                book.add(sample("Added, then removed", 1_000)).unwrap()
            })
            .unwrap();
        wait(|| server.0.lock().unwrap().saves == 2);
        // The server took both changes, and this computer never heard. Both
        // are undone before it is reached again.
        store.change(|book| {
            book.remove(id);
            book.rename(kept, "Kept");
        });
        server.0.lock().unwrap().offline = false;
        store.sync();
        wait(|| store.settled() && server.0.lock().unwrap().book.same(&store.snapshot()));
        assert_eq!(named(&store.snapshot()), vec![("Kept".to_string(), 500)]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_lost_answer_is_remembered_when_brick_restarts() {
        let dir = scratch();
        let server = Arc::new(Fake::default());
        let store = computer(&dir, "first.json", &server);
        server.0.lock().unwrap().lose_answer = true;
        let id = store
            .change(|book| book.add(sample("Added, then removed", 1_000)).unwrap())
            .unwrap();
        wait(|| server.0.lock().unwrap().saves == 1);
        store.change(|book| book.remove(id));
        // Nothing waits to be sent, and the file still says what was.
        wait(|| {
            read_saved(&dir.join("first.json")).is_ok_and(|saved| {
                !saved.dirty && saved.sent.len() == 1 && saved.book.bookmarks.is_empty()
            })
        });
        drop(store);
        server.0.lock().unwrap().offline = false;
        let again = computer(&dir, "first.json", &server);
        wait(|| again.settled() && server.0.lock().unwrap().book.bookmarks.is_empty());
        assert!(again.snapshot().bookmarks.is_empty());
        wait(|| read_saved(&dir.join("first.json")).is_ok_and(|saved| saved.sent.is_empty()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_list_renamed_on_one_computer_and_deleted_on_the_other_keeps_its_bookmarks() {
        let mut base = Book::default();
        let list = base.add_list("Phase 3").unwrap();
        let other = base.add_list("Other").unwrap();
        let in_list = base.add(sample("In the list", 1_000)).unwrap();
        let removed = base.add(sample("Removed", 2_000)).unwrap();
        base.set_in_list(in_list, list, true);
        base.set_in_list(in_list, other, true);
        base.set_in_list(removed, list, true);
        let mut renamed = base.clone();
        renamed.rename_list(list, "Last phase");
        renamed.remove(removed);
        let mut deleted = base.clone();
        deleted.delete_list(list);
        deleted.set_in_list(in_list, other, false);
        // A change beats a removal: the list stays, with what was in it.
        for merged in [
            merge(&renamed, &deleted, &base),
            merge(&deleted, &renamed, &base),
        ] {
            assert_eq!(merged.list(list).unwrap().name, "Last phase");
            // Taken out of the other list on purpose; that still holds.
            assert_eq!(merged.get(in_list).unwrap().lists, vec![list]);
            // Deleting its list did not change the removed bookmark.
            assert!(merged.get(removed).is_none());
        }
        // A list only deleted is gone from its bookmarks too.
        let merged = merge(&base, &deleted, &base);
        assert!(merged.list(list).is_none());
        assert!(merged.get(in_list).unwrap().lists.is_empty());
    }

    #[test]
    fn two_bookmarks_given_one_id_by_brick_0_10_0_are_both_kept() {
        let numbered = |name: &str, at_ms: i64| {
            let mut bookmark = sample(name, at_ms);
            bookmark.id = 7;
            bookmark
        };
        let book = |bookmark: Bookmark| Book {
            next_id: 8,
            bookmarks: vec![bookmark],
            lists: Vec::new(),
        };
        let (here, there) = (
            book(numbered("Here", 1_000)),
            book(numbered("There", 2_000)),
        );
        let merged = merge(&here, &there, &Book::default());
        assert_eq!(
            named(&merged),
            vec![("Here".to_string(), 1_000), ("There".to_string(), 2_000)]
        );
        // The server's keeps the id; this computer's gets a new one.
        assert_eq!(merged.get(7).unwrap().name, "There");
        assert!(merged
            .bookmarks
            .iter()
            .all(|b| b.id == 7 || b.id > COUNTED_IDS));
        // The same bookmark on both sides is one bookmark.
        let merged = merge(&here, &here, &Book::default());
        assert_eq!(merged.bookmarks.len(), 1);
        // An id made by this version names one bookmark: this computer's
        // change to it is kept, as before.
        let mut newer = here.clone();
        newer.bookmarks[0].id = COUNTED_IDS + 1;
        let mut theirs = newer.clone();
        theirs.bookmarks[0].name = "There".into();
        let merged = merge(&newer, &theirs, &Book::default());
        assert_eq!(named(&merged), vec![("Here".to_string(), 1_000)]);
    }

    #[test]
    fn what_the_server_does_not_keep_leaves_this_computer_too() {
        let dir = scratch();
        let server = Arc::new(Fake::default());
        let store = computer(&dir, "first.json", &server);
        server.0.lock().unwrap().drops = Some("On a deleted member's VOD".into());
        store.change(|book| {
            book.add(sample("Kept", 1_000));
            book.add(sample("On a deleted member's VOD", 2_000));
        });
        wait(|| store.settled());
        assert_eq!(named(&store.snapshot()), vec![("Kept".to_string(), 1_000)]);
        assert_eq!(server.0.lock().unwrap().saves, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_refused_save_is_kept_here_and_sent_when_the_server_takes_it() {
        let dir = scratch();
        let server = Arc::new(Fake::default());
        let store = computer(&dir, "first.json", &server);
        server.0.lock().unwrap().refuse = true;
        store.change(|book| book.add(sample("Kept here", 1_000)));
        // Not "trying again": asking the same thing would get the same answer.
        wait(|| store.sent() == Sent::Refused);
        assert_eq!(store.snapshot().bookmarks.len(), 1);
        server.0.lock().unwrap().refuse = false;
        store.sync();
        wait(|| store.settled());
        assert_eq!(server.0.lock().unwrap().book.bookmarks.len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_server_that_lost_the_book_gets_it_back() {
        let dir = scratch();
        let server = Arc::new(Fake::default());
        let store = computer(&dir, "first.json", &server);
        store.change(|book| book.add(sample("Kept", 1_000)));
        wait(|| store.settled());
        *server.0.lock().unwrap() = Held::default();
        store.sync();
        wait(|| server.0.lock().unwrap().book.bookmarks.len() == 1);
        assert_eq!(store.snapshot().bookmarks.len(), 1);
        // When another computer got there first, both books are kept whole.
        let other = computer(&dir, "second.json", &server);
        other.change(|book| book.add(sample("Other", 2_000)));
        other.change(|book| book.add(sample("Another", 3_000)));
        wait(|| other.settled());
        {
            let mut held = server.0.lock().unwrap();
            held.revision = 1;
            held.book.bookmarks.remove(0);
        }
        store.sync();
        wait(|| server.0.lock().unwrap().book.bookmarks.len() == 3);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_damaged_file_is_replaced_by_the_servers_book() {
        let dir = scratch();
        let server = Arc::new(Fake::default());
        let first = computer(&dir, "first.json", &server);
        first.change(|book| book.add(sample("On the server", 1_000)));
        wait(|| first.settled());
        std::fs::write(dir.join("second.json"), b"{ not json").unwrap();
        let second = computer(&dir, "second.json", &server);
        assert_eq!(second.snapshot().bookmarks.len(), 1);
        assert_eq!(server.0.lock().unwrap().saves, 1);
        assert!(dir.join("second.json.damaged").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_file_from_brick_0_10_0_opens_and_keeps_its_unsent_changes() {
        let dir = scratch();
        let server = Arc::new(Fake::default());
        let first = computer(&dir, "first.json", &server);
        first.change(|book| book.add(sample("On the server", 1_000)));
        wait(|| first.settled());
        // 0.10.0 wrote the book, `synced` and `dirty`, and counted ids from 1.
        let mut old = sample("Made offline in 0.10.0", 2_000);
        old.id = 1;
        let file = serde_json::json!({
            "next_id": 1, "bookmarks": [old], "lists": [], "synced": 0, "dirty": true,
        });
        std::fs::write(dir.join("second.json"), file.to_string()).unwrap();
        let second = computer(&dir, "second.json", &server);
        assert_eq!(
            named(&second.snapshot()),
            vec![
                ("Made offline in 0.10.0".to_string(), 2_000),
                ("On the server".to_string(), 1_000),
            ]
        );
        assert!(server.0.lock().unwrap().book.same(&second.snapshot()));
        let _ = std::fs::remove_dir_all(dir);
    }

    fn wait(done: impl Fn() -> bool) {
        for _ in 0..400 {
            if done() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("timed out");
    }
}
