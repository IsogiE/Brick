//! A member's own bookmarks: a moment of one stream's video of one pull, in
//! their guild's VODs or in RWF Guilds, and the lists they sort them into.
//! Kept on this computer, one file per Brick account; nobody else sees them.

use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::Read,
    path::PathBuf,
    sync::{Arc, Mutex},
    thread,
};

/// A Twitch stream marker's description holds this many characters.
pub const MAX_NAME: usize = 140;
pub const MAX_LIST_NAME: usize = 60;
// Bounds on what one account's file may hold, so a damaged file is never read whole.
const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_BOOKMARKS: usize = 5000;
const MAX_LISTS: usize = 200;

/// Where a bookmark plays from.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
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
    /// A pull of the member's own guild, on one raider's recording.
    Guild {
        report: String,
        fight: u64,
        user_id: String,
        recording_id: Option<String>,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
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

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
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

    fn parse(bytes: &[u8]) -> Option<Self> {
        let book: Self = serde_json::from_slice(bytes).ok()?;
        (book.bookmarks.len() <= MAX_BOOKMARKS && book.lists.len() <= MAX_LISTS).then_some(book)
    }
}

struct State {
    path: Option<PathBuf>,
    book: Book,
    /// False while the account's file is still being read; nothing is saved
    /// until then, so a slow disk never loses what was there.
    ready: bool,
    writing: bool,
    revision: u64,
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
        })))
    }

    /// The signed-in account's book, read off the GUI thread.
    pub fn for_account(user_id: &str) -> Self {
        // Account ids are Discord's numbers; anything else never names a file.
        let named = !user_id.is_empty()
            && user_id.len() <= 32
            && user_id.bytes().all(|byte| byte.is_ascii_alphanumeric());
        let path = named
            .then(|| crate::addon::config_dir().ok())
            .flatten()
            .map(|dir| dir.join(format!("bookmarks-{user_id}.json")));
        Self::open(path)
    }

    fn open(path: Option<PathBuf>) -> Self {
        let Some(path) = path else {
            return Self::in_memory();
        };
        let store = Self(Arc::new(Mutex::new(State {
            path: Some(path.clone()),
            book: Book::default(),
            ready: false,
            writing: false,
            revision: 0,
        })));
        let loading = store.clone();
        let read = move || {
            let book = read_book(&path);
            if let Ok(mut state) = loading.0.lock() {
                // A file that is there but unreadable is left alone: the
                // book stays empty and nothing is written over it.
                match book {
                    Ok(book) => {
                        state.book = book;
                        state.ready = true;
                    }
                    Err(()) => state.path = None,
                }
                state.ready = true;
                state.revision += 1;
            }
        };
        if thread::Builder::new()
            .name("bookmarks-load".into())
            .spawn(read)
            .is_err()
        {
            if let Ok(mut state) = store.0.lock() {
                state.path = None;
                state.ready = true;
            }
        }
        store
    }

    pub fn ready(&self) -> bool {
        self.0.lock().is_ok_and(|state| state.ready)
    }

    /// Counts every change, so a view can keep what it derived until then.
    pub fn revision(&self) -> u64 {
        self.0.lock().map_or(0, |state| state.revision)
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
        Some(result)
    }

    fn write_pending(&self) {
        loop {
            let (path, book, revision) = match self.0.lock() {
                Ok(state) => (state.path.clone(), state.book.clone(), state.revision),
                Err(_) => return,
            };
            if let (Some(path), Ok(bytes)) = (path, serde_json::to_vec(&book)) {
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

/// The book in `path`: empty when there is no file yet, `Err` when the file
/// is there but can't be used.
fn read_book(path: &PathBuf) -> Result<Book, ()> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Book::default()),
        Err(_) => return Err(()),
    };
    let mut bytes = Vec::new();
    file.take((MAX_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| ())?;
    if bytes.len() > MAX_BYTES {
        return Err(());
    }
    Book::parse(&bytes).ok_or(())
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
        let id = book
            .add(sample(&"x".repeat(200), 999_000))
            .unwrap();
        let saved = book.get(id).unwrap();
        assert_eq!(saved.at_ms, 412_000);
        assert_eq!(saved.name.chars().count(), MAX_NAME);
        book.set_time(id, -5);
        assert_eq!(book.get(id).unwrap().at_ms, 0);
        book.set_time(id, 134_000);
        book.rename(id, "  Phase 2   transition ");
        let saved = book.get(id).unwrap();
        assert_eq!((saved.at_ms, saved.name.as_str()), (134_000, "Phase 2 transition"));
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
        let store = Store::open(Some(path.clone()));
        wait(|| store.ready());
        let id = store
            .change(|book| {
                let list = book.add_list("My mistakes").unwrap();
                let id = book.add(sample("Late defensive", 187_000)).unwrap();
                book.set_in_list(id, list, true);
                id
            })
            .unwrap();
        wait(|| read_book(&path).is_ok_and(|book| book.get(id).is_some()));
        let again = Store::open(Some(path.clone()));
        wait(|| again.ready());
        assert_eq!(again.snapshot(), store.snapshot());
        assert_eq!(again.snapshot().get(id).unwrap().lists.len(), 1);
        // Another account's file is another book.
        let other = Store::open(Some(dir.join("bookmarks-2.json")));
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
        let store = Store::open(Some(path.clone()));
        wait(|| store.ready());
        store.change(|book| book.add(sample("kept in memory only", 0)));
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(std::fs::read(&path).unwrap(), b"{ not json");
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
