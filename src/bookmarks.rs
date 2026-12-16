//! A member's own bookmarks: a moment of one stream's video of one pull, in
//! their guild's VODs or in RWF Guilds, and the lists they sort them into.
//! Kept on this computer, one file per Brick account and guild, and mirrored
//! to that guild's server so the member's other computers show the same book.
//! Nobody else sees them.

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
// Bounds on what one account's file may hold, so a damaged file is never read whole.
const MAX_BYTES: usize = 4 * 1024 * 1024;
// The server's limits for one member.
const MAX_BOOKMARKS: usize = 1000;
const MAX_LISTS: usize = 100;
/// How long a change that could not be sent waits before the next try.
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

pub fn clock(ms: i64) -> String {
    let seconds = (ms.max(0) + 500) / 1000;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

fn clean(text: &str, limit: usize) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(limit)
        .collect()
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
        self.next_id = self.next_id.max(highest) + 1;
        self.next_id
    }

    /// Saves a bookmark and returns its id; `None` when the book is full.
    pub fn add(&mut self, mut bookmark: Bookmark) -> Option<u64> {
        if self.bookmarks.len() >= MAX_BOOKMARKS {
            return None;
        }
        bookmark.id = self.take_id();
        bookmark.name = clean(&bookmark.name, MAX_NAME);
        bookmark.at_ms = bookmark.at_ms.clamp(0, bookmark.length_ms.max(0));
        bookmark
            .lists
            .retain(|id| self.lists.iter().any(|list| list.id == *id));
        let id = bookmark.id;
        self.bookmarks.push(bookmark);
        Some(id)
    }

    pub fn get(&self, id: u64) -> Option<&Bookmark> {
        self.bookmarks.iter().find(|bookmark| bookmark.id == id)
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
    /// Replaces the book made on `revision`; answers the new revision.
    fn save(&self, revision: u64, book: &Book) -> Result<u64, Failure>;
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
    #[serde(flatten)]
    book: Book,
}

impl Http {
    fn call(
        &self,
        method: reqwest::Method,
        body: Option<serde_json::Value>,
    ) -> Result<Remote, Failure> {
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
            let later = status.is_server_error() || matches!(status.as_u16(), 408 | 429);
            return Err(if later {
                Failure::Later
            } else {
                Failure::Refused
            });
        }
        let bytes = crate::download::read_response(response, MAX_BYTES as u64, "Bookmark request")
            .map_err(|_| Failure::Later)?;
        let wire: Wire = serde_json::from_slice(&bytes).map_err(|_| Failure::Later)?;
        if wire.available == Some(false) || !wire.book.within_limits() {
            return Err(Failure::Later);
        }
        Ok(Remote {
            revision: wire.revision,
            book: wire.book,
        })
    }
}

impl Server for Http {
    fn load(&self) -> Result<Remote, Failure> {
        self.call(reqwest::Method::GET, None)
    }

    fn save(&self, revision: u64, book: &Book) -> Result<u64, Failure> {
        let mut body = serde_json::to_value(book).map_err(|_| Failure::Refused)?;
        body.as_object_mut()
            .ok_or(Failure::Refused)?
            .insert("revision".into(), revision.into());
        self.call(reqwest::Method::PUT, Some(body))
            .map(|remote| remote.revision)
    }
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
    /// The server revision this book matches or was changed from.
    synced: u64,
    /// The book holds changes the server has not taken yet.
    dirty: bool,
    syncing: bool,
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
        Self(Arc::new(Mutex::new(State {
            path: None,
            book: Book::default(),
            ready: true,
            writing: false,
            revision: 0,
            server: None,
            synced: 0,
            dirty: false,
            syncing: false,
        })))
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
        let store = Self(Arc::new(Mutex::new(State {
            path: Some(path.clone()),
            book: Book::default(),
            ready: false,
            writing: false,
            revision: 0,
            server,
            synced: 0,
            dirty: false,
            syncing: false,
        })));
        let loading = store.clone();
        let read = move || {
            let saved = read_saved(&path);
            if let Ok(mut state) = loading.0.lock() {
                // A file that is there but unreadable is left alone: the
                // book stays empty, nothing is written over it, and nothing
                // is sent in its place.
                match saved {
                    Ok(saved) => {
                        state.book = saved.book;
                        state.synced = saved.synced;
                        state.dirty = saved.dirty;
                    }
                    Err(()) => {
                        state.path = None;
                        state.server = None;
                    }
                }
                state.ready = true;
                state.revision += 1;
            }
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

    pub fn ready(&self) -> bool {
        self.0.lock().is_ok_and(|state| state.ready)
    }

    pub fn read<R>(&self, read: impl FnOnce(&Book) -> R) -> Option<R> {
        self.0.lock().ok().map(|state| read(&state.book))
    }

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
        state.dirty = state.server.is_some();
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

    /// Sends what the server has not taken yet, or else takes what the
    /// server holds. One worker at a time; a change that can't be sent is
    /// tried again every `RETRY` while this book is open.
    pub fn sync(&self) {
        let Ok(mut state) = self.0.lock() else {
            return;
        };
        if !state.ready || state.syncing || state.server.is_none() {
            return;
        }
        state.syncing = true;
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
        let (server, dirty, book, synced, revision) = match self.0.lock() {
            Ok(state) => (
                state.server.clone(),
                state.dirty,
                state.book.clone(),
                state.synced,
                state.revision,
            ),
            Err(_) => return Step::Done,
        };
        let Some(server) = server else {
            return self.stop_sync();
        };
        let mut stale = false;
        if dirty {
            match server.save(synced, &book) {
                Ok(next) => {
                    let Ok(mut state) = self.0.lock() else {
                        return Step::Done;
                    };
                    state.synced = next;
                    // A change made while this one was on its way goes next.
                    state.dirty = state.revision != revision;
                    self.save(&mut state);
                    if state.dirty {
                        return Step::Again;
                    }
                    state.syncing = false;
                    return Step::Done;
                }
                Err(Failure::Stale) => stale = true,
                Err(Failure::Later) => return Step::Later,
                Err(Failure::Refused) => return self.stop_sync(),
            }
        }
        let remote = match server.load() {
            Ok(remote) => remote,
            Err(Failure::Later) if stale => return Step::Later,
            Err(_) => return self.stop_sync(),
        };
        let Ok(mut state) = self.0.lock() else {
            return Step::Done;
        };
        if stale || (!state.dirty && remote.revision > state.synced) {
            // Another computer's changes reached the server first: its book
            // is the member's book now.
            state.book = remote.book;
            state.synced = remote.revision;
            state.dirty = false;
            self.save(&mut state);
        } else if !state.dirty && remote.revision < state.synced {
            // The server no longer holds the book this computer last sent.
            state.synced = remote.revision;
            state.dirty = true;
            self.save(&mut state);
        }
        if state.dirty {
            return Step::Again;
        }
        state.syncing = false;
        Step::Done
    }

    /// Nothing waiting to be sent and no worker running.
    #[cfg(test)]
    fn settled(&self) -> bool {
        self.0
            .lock()
            .is_ok_and(|state| state.ready && !state.dirty && !state.syncing)
    }

    fn stop_sync(&self) -> Step {
        if let Ok(mut state) = self.0.lock() {
            state.syncing = false;
        }
        Step::Done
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
    loop {
        let Some(open) = book.upgrade() else {
            return;
        };
        let step = Store(open).sync_once();
        match step {
            Step::Done => return,
            Step::Again => {}
            Step::Later => thread::sleep(RETRY),
        }
    }
}

/// The book in `path`: empty when there is no file yet, `Err` when the file
/// is there but can't be used.
fn read_saved(path: &PathBuf) -> Result<Saved, ()> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Saved::default()),
        Err(_) => return Err(()),
    };
    let mut bytes = Vec::new();
    file.take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| ())?;
    if bytes.len() > MAX_BYTES {
        return Err(());
    }
    let saved: Saved = serde_json::from_slice(&bytes).map_err(|_| ())?;
    saved.book.within_limits().then_some(saved).ok_or(())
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
        let dir = std::env::temp_dir().join(format!("brick-bookmarks-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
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
    fn a_damaged_file_is_left_alone() {
        let dir = std::env::temp_dir().join(format!("brick-bookmarks-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bookmarks-1.json");
        std::fs::write(&path, b"{ not json").unwrap();
        let store = Store::open(path.clone(), None);
        wait(|| store.ready());
        store.change(|book| book.add(sample("kept in memory only", 0)));
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(std::fs::read(&path).unwrap(), b"{ not json");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[derive(Default)]
    struct Held {
        revision: u64,
        book: Book,
        offline: bool,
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

        fn save(&self, revision: u64, book: &Book) -> Result<u64, Failure> {
            let mut held = self.0.lock().unwrap();
            if held.offline {
                return Err(Failure::Later);
            }
            if revision != held.revision {
                return Err(Failure::Stale);
            }
            held.revision += 1;
            held.book = book.clone();
            held.saves += 1;
            Ok(held.revision)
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
        assert_eq!(second.snapshot(), first.snapshot());

        second.change(|book| book.rename(id, "Renamed"));
        second.change(|book| book.add_list("My mistakes"));
        wait(|| second.settled());
        first.sync();
        wait(|| first.snapshot() == second.snapshot());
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
        server.0.lock().unwrap().offline = true;
        store.change(|book| book.add(sample("Offline", 1_000)));
        std::thread::sleep(RETRY * 3);
        assert_eq!(server.0.lock().unwrap().saves, 0);
        // Still waiting to be sent after Brick restarts.
        wait(|| read_saved(&dir.join("first.json")).is_ok_and(|saved| saved.dirty));
        server.0.lock().unwrap().offline = false;
        wait(|| server.0.lock().unwrap().book.bookmarks.len() == 1);
        wait(|| store.settled());
        wait(|| read_saved(&dir.join("first.json")).is_ok_and(|saved| !saved.dirty));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_first_computer_to_reach_the_server_wins() {
        let dir = scratch();
        let server = Arc::new(Fake::default());
        let first = computer(&dir, "first.json", &server);
        let second = computer(&dir, "second.json", &server);
        server.0.lock().unwrap().offline = true;
        second.change(|book| book.add(sample("Second", 2_000)));
        server.0.lock().unwrap().offline = false;
        first.change(|book| book.add(sample("First", 1_000)));
        wait(|| first.settled());
        wait(|| second.settled());
        let names = |store: &Store| -> Vec<String> {
            let book = store.snapshot();
            book.bookmarks.iter().map(|b| b.name.clone()).collect()
        };
        // Whichever was taken first is what both computers now show.
        second.sync();
        first.sync();
        wait(|| first.settled() && second.settled());
        first.sync();
        wait(|| names(&first) == names(&second));
        assert_eq!(names(&first).len(), 1);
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
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_damaged_file_sends_nothing() {
        let dir = scratch();
        std::fs::write(dir.join("first.json"), b"{ not json").unwrap();
        let server = Arc::new(Fake::default());
        let store = Store::open(dir.join("first.json"), Some(server.clone()));
        wait(|| store.ready());
        store.change(|book| book.add(sample("memory only", 0)));
        std::thread::sleep(RETRY * 3);
        assert_eq!(server.0.lock().unwrap().saves, 0);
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
