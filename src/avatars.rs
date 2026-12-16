//! Discord profile pictures for member rows. Links load on a few background
//! workers and become small textures. The PNGs are kept in Brick's encrypted
//! cache, so later starts show them without downloading; a link only downloads
//! again when the picture changes. Until a picture is ready, or when a member
//! has none, the row shows coloured initials.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
};

use eframe::egui::{self, Color32};

use crate::{download, guild_ui::text_at, presence};

const HOST: &str = "cdn.discordapp.com";
const MAX_BYTES: u64 = 512 * 1024;
const MAX_SIDE: u32 = 256;
const MAX_LINKS: usize = 256;
const WORKERS: usize = 6;
const CACHE_SCOPE: &str = "discord-avatars";
const STORE_ID: &str = "discord-avatars";
const MAX_CACHE_BYTES: usize = 1536 * 1024;

enum Slot {
    Loading,
    Decoded(egui::ColorImage),
    Ready(egui::TextureHandle),
    Failed,
}

#[derive(Default)]
struct Store {
    slots: HashMap<String, Slot>,
    /// The frame each picture was last asked for. When the slots are full the
    /// one asked for longest ago makes room, as in a least-recently-used cache.
    asked: HashMap<String, u64>,
    /// Links that are not Discord CDN pictures, so each is parsed only once.
    /// Every link with a slot was accepted before it got one.
    rejected: HashSet<String>,
    queue: Option<mpsc::Sender<String>>,
    disk: Arc<Disk>,
}

/// The saved PNGs, read once, and what this session will write back.
#[derive(Default)]
struct Disk {
    saved: OnceLock<HashMap<String, Vec<u8>>>,
    /// Links queued or loading. Counted outside `state`, so the UI thread
    /// that queues a link never waits for a worker.
    pending: AtomicUsize,
    state: Mutex<DiskState>,
    /// The number of the newest snapshot written. Workers hold this, and not
    /// `state`, while the cache file is encrypted and written.
    written: Mutex<u64>,
}

#[derive(Default)]
struct DiskState {
    seen: HashMap<String, Vec<u8>>,
    dirty: bool,
    /// Counts the snapshots taken; a later one holds all an earlier one did.
    snapshots: u64,
}

type Shared = Arc<Mutex<Store>>;

/// Draws a member's picture in a circle, or their initials while it loads or
/// when they have none.
pub(crate) fn draw(
    ui: &egui::Ui,
    name: &str,
    link: Option<&str>,
    center: egui::Pos2,
    radius: f32,
    text_size: f32,
) {
    if let Some(texture) = link.and_then(|link| texture(ui.ctx(), link)) {
        let rect = egui::Rect::from_center_size(center, egui::Vec2::splat(radius * 2.0));
        egui::Image::new((texture, rect.size()))
            .corner_radius(radius)
            .paint_at(ui, rect);
        return;
    }
    let hue = name
        .chars()
        .fold(7u32, |hash, ch| (hash * 31 + ch as u32) % 360);
    let fill = Color32::from(egui::ecolor::Hsva::new(hue as f32 / 360.0, 0.55, 0.62, 1.0));
    ui.painter().circle_filled(center, radius, fill);
    let initials: String = name.chars().take(2).collect::<String>().to_uppercase();
    text_at(
        ui,
        center,
        egui::Align2::CENTER_CENTER,
        &initials,
        text_size,
        Color32::WHITE,
    );
}

/// The picture's texture once it is ready. The slot keeps the texture alive;
/// the id is all a frame needs to paint it.
fn texture(ctx: &egui::Context, link: &str) -> Option<egui::TextureId> {
    let store = ctx.data_mut(|data| {
        data.get_temp_mut_or_default::<Shared>(egui::Id::new(STORE_ID))
            .clone()
    });
    let frame = ctx.cumulative_frame_nr();
    let mut guard = store.lock().ok()?;
    if let Some(asked) = guard.asked.get_mut(link) {
        *asked = frame;
    }
    match guard.slots.get(link) {
        Some(Slot::Ready(texture)) => return Some(texture.id()),
        Some(Slot::Loading | Slot::Failed) => return None,
        Some(Slot::Decoded(_)) => {
            let Some(Slot::Decoded(image)) = guard.slots.remove(link) else {
                return None;
            };
            let texture = ctx.load_texture(link, image, egui::TextureOptions::LINEAR);
            let id = texture.id();
            guard.slots.insert(link.to_owned(), Slot::Ready(texture));
            return Some(id);
        }
        None => {}
    }
    // A link is only parsed the first time it is seen: one with a slot was
    // accepted then, and a rejected one is remembered.
    if guard.rejected.contains(link) {
        return None;
    }
    if !valid(link) {
        if guard.rejected.len() >= MAX_LINKS {
            guard.rejected.clear();
        }
        guard.rejected.insert(link.to_owned());
        return None;
    }
    if !make_room(&mut guard, frame) {
        return None;
    }
    let queue = match &guard.queue {
        Some(queue) => queue.clone(),
        None => {
            let queue = start_workers(ctx.clone(), Arc::clone(&store), Arc::clone(&guard.disk));
            guard.queue = Some(queue.clone());
            queue
        }
    };
    // Not under `state`: a worker may hold that for as long as it takes to
    // copy the cache, and this is the UI thread.
    guard.disk.pending.fetch_add(1, Ordering::SeqCst);
    if queue.send(link.to_owned()).is_ok() {
        guard.slots.insert(link.to_owned(), Slot::Loading);
        guard.asked.insert(link.to_owned(), frame);
    }
    None
}

/// Whether one more picture fits. With every slot taken, the picture asked
/// for longest ago is dropped and the rest stay loaded. One asked for in this
/// frame is on screen now and one still loading comes back when its worker
/// answers, so neither is dropped: with more pictures on screen than slots,
/// the ones that do not fit show initials.
fn make_room(store: &mut Store, frame: u64) -> bool {
    if store.slots.len() < MAX_LINKS {
        return true;
    }
    let oldest = store
        .slots
        .iter()
        .filter(|(_, slot)| !matches!(slot, Slot::Loading))
        .map(|(link, _)| (store.asked.get(link).copied().unwrap_or(0), link))
        .filter(|(asked, _)| *asked < frame)
        .min()
        .map(|(_, link)| link.clone());
    let Some(oldest) = oldest else {
        return false;
    };
    store.slots.remove(&oldest);
    store.asked.remove(&oldest);
    true
}

fn start_workers(ctx: egui::Context, store: Shared, disk: Arc<Disk>) -> mpsc::Sender<String> {
    let (tx, rx) = mpsc::channel::<String>();
    let rx = Arc::new(Mutex::new(rx));
    for _ in 0..WORKERS {
        let (ctx, store, disk, rx) = (
            ctx.clone(),
            Arc::clone(&store),
            Arc::clone(&disk),
            Arc::clone(&rx),
        );
        std::thread::spawn(move || loop {
            let Ok(link) = rx
                .lock()
                .map_err(|_| ())
                .and_then(|rx| rx.recv().map_err(|_| ()))
            else {
                return;
            };
            let slot = match load(&disk, &link) {
                Ok(image) => Slot::Decoded(image),
                Err(_) => Slot::Failed,
            };
            if let Ok(mut guard) = store.lock() {
                guard.slots.insert(link, slot);
            }
            finish(&disk);
            ctx.request_repaint();
        });
    }
    tx
}

/// A saved PNG when there is one, otherwise a download that the cache keeps.
fn load(disk: &Disk, link: &str) -> Result<egui::ColorImage, String> {
    let saved = disk.saved.get_or_init(|| {
        crate::protected_cache::load(CACHE_SCOPE)
            .ok()
            .flatten()
            .and_then(|bytes| unpack(&bytes))
            .unwrap_or_default()
    });
    let (bytes, downloaded) = match saved.get(link) {
        Some(bytes) => (bytes.clone(), false),
        None => (fetch(link)?, true),
    };
    let image = decode(&bytes)?;
    if let Ok(mut state) = disk.state.lock() {
        state.seen.insert(link.to_owned(), bytes);
        state.dirty |= downloaded;
    }
    Ok(image)
}

/// Writes the cache once the queue drains after a download. Pictures seen this
/// session come first; older ones stay while they fit.
fn finish(disk: &Disk) {
    if let Some((number, packed)) = snapshot(disk) {
        write_snapshot(disk, number, || {
            crate::protected_cache::save(CACHE_SCOPE, &packed).is_ok()
        });
    }
}

/// Counts one link as done. When it was the last one and something was
/// downloaded, returns the cache to write, numbered in the order taken.
fn snapshot(disk: &Disk) -> Option<(u64, Vec<u8>)> {
    let mut state = disk.state.lock().ok()?;
    let left = disk
        .pending
        .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |pending| {
            Some(pending.saturating_sub(1))
        })
        .map_or(0, |before| before.saturating_sub(1));
    if left > 0 || !state.dirty {
        return None;
    }
    state.dirty = false;
    state.snapshots += 1;
    let mut entries: Vec<(&str, &[u8])> = state
        .seen
        .iter()
        .map(|(link, bytes)| (link.as_str(), bytes.as_slice()))
        .collect();
    if let Some(saved) = disk.saved.get() {
        entries.extend(
            saved
                .iter()
                .filter(|(link, _)| !state.seen.contains_key(*link))
                .map(|(link, bytes)| (link.as_str(), bytes.as_slice())),
        );
    }
    Some((state.snapshots, pack(&entries)))
}

/// Writes a snapshot unless a newer one is already written. Snapshots are
/// written one at a time, and never while `state` is held: encrypting and
/// syncing the file, and at times the keyring, can take a while. A write that
/// failed does not count, so an older snapshot may still be written after it.
fn write_snapshot(disk: &Disk, number: u64, write: impl FnOnce() -> bool) {
    let Ok(mut written) = disk.written.lock() else {
        return;
    };
    if *written < number && write() {
        *written = number;
    }
}

/// Length-prefixed link and PNG pairs, cut off before the size limit.
fn pack(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (link, bytes) in entries {
        let size = 2 + link.len() + 4 + bytes.len();
        if link.len() > u16::MAX as usize || out.len() + size > MAX_CACHE_BYTES {
            continue;
        }
        out.extend_from_slice(&(link.len() as u16).to_be_bytes());
        out.extend_from_slice(link.as_bytes());
        out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        out.extend_from_slice(bytes);
    }
    out
}

fn unpack(mut bytes: &[u8]) -> Option<HashMap<String, Vec<u8>>> {
    let mut entries = HashMap::new();
    let take = |bytes: &mut &[u8], count: usize| -> Option<Vec<u8>> {
        let (head, rest) = (bytes.get(..count)?, bytes.get(count..)?);
        *bytes = rest;
        Some(head.to_vec())
    };
    while !bytes.is_empty() {
        let len = u16::from_be_bytes(take(&mut bytes, 2)?.try_into().ok()?) as usize;
        let link = String::from_utf8(take(&mut bytes, len)?).ok()?;
        let len = u32::from_be_bytes(take(&mut bytes, 4)?.try_into().ok()?) as usize;
        if len as u64 > MAX_BYTES {
            return None;
        }
        let png = take(&mut bytes, len)?;
        if valid(&link) {
            entries.insert(link, png);
        }
    }
    Some(entries)
}

fn fetch(link: &str) -> Result<Vec<u8>, String> {
    let response = presence::http_client()?
        .get(link)
        .send()
        .map_err(|_| "unreachable".to_string())?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    download::read_response(response, MAX_BYTES, "Picture")
}

fn decode(bytes: &[u8]) -> Result<egui::ColorImage, String> {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(4 * 1024 * 1024);
    let mut reader =
        image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Png);
    reader.limits(limits);
    let image = reader
        .decode()
        .map_err(|_| "not a small PNG".to_string())?
        .to_rgba8();
    Ok(egui::ColorImage::from_rgba_unmultiplied(
        [image.width() as usize, image.height() as usize],
        image.as_raw(),
    ))
}

/// Only HTTPS links on Discord's CDN are fetched.
fn valid(link: &str) -> bool {
    reqwest::Url::parse(link).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str() == Some(HOST)
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_discord_cdn_links_are_fetched() {
        assert!(valid(
            "https://cdn.discordapp.com/avatars/222/0123456789abcdef0123456789abcdef.png?size=64"
        ));
        assert!(!valid("http://cdn.discordapp.com/avatars/222/a.png"));
        assert!(!valid("https://cdn.discordapp.com.evil.test/a.png"));
        assert!(!valid("https://user@cdn.discordapp.com/a.png"));
        assert!(!valid("https://cdn.discordapp.com:8443/a.png"));
        assert!(!valid("https://example.com/a.png"));
        assert!(!valid("not a link"));
    }

    #[test]
    fn a_link_is_checked_once_and_a_rejected_one_starts_nothing() {
        let ctx = egui::Context::default();
        for _ in 0..3 {
            assert!(texture(&ctx, "http://cdn.discordapp.com/avatars/222/a.png").is_none());
            assert!(texture(&ctx, "not a link").is_none());
        }
        let store = ctx.data_mut(|data| {
            data.get_temp_mut_or_default::<Shared>(egui::Id::new(STORE_ID))
                .clone()
        });
        let mut store = store.lock().unwrap();
        assert_eq!(store.rejected.len(), 2);
        assert!(store.slots.is_empty() && store.queue.is_none());
        assert_eq!(store.disk.pending.load(Ordering::SeqCst), 0);

        // An accepted link has a slot, and is never parsed again.
        let link = "https://cdn.discordapp.com/avatars/222/a.png?size=64";
        store.slots.insert(link.to_owned(), Slot::Failed);
        drop(store);
        assert!(texture(&ctx, link).is_none());
        let store = ctx.data_mut(|data| {
            data.get_temp_mut_or_default::<Shared>(egui::Id::new(STORE_ID))
                .clone()
        });
        let store = store.lock().unwrap();
        assert_eq!(store.rejected.len(), 2);
        assert!(store.queue.is_none());
    }

    #[test]
    fn a_full_cache_drops_the_picture_asked_for_longest_ago_and_keeps_the_rest() {
        let link = |n: usize| format!("https://cdn.discordapp.com/avatars/{n}/a.png");
        let mut store = Store::default();
        for n in 0..MAX_LINKS {
            store.slots.insert(link(n), Slot::Failed);
            // Picture 7 was last on screen in frame 1, the others in frame 2 or later.
            store
                .asked
                .insert(link(n), if n == 7 { 1 } else { 2 + n as u64 });
        }
        assert!(make_room(&mut store, 1000));
        assert_eq!(store.slots.len(), MAX_LINKS - 1);
        assert!(!store.slots.contains_key(&link(7)) && !store.asked.contains_key(&link(7)));
        // There is room now, so nothing else goes.
        assert!(make_room(&mut store, 1000));
        assert_eq!(store.slots.len(), MAX_LINKS - 1);

        // A picture still loading is not dropped: its worker would bring it back.
        store.slots.insert(link(7), Slot::Loading);
        store.asked.insert(link(7), 0);
        assert!(make_room(&mut store, 1000));
        assert!(store.slots.contains_key(&link(7)) && !store.slots.contains_key(&link(0)));
    }

    #[test]
    fn pictures_on_screen_this_frame_are_not_dropped_for_one_more() {
        let link = |n: usize| format!("https://cdn.discordapp.com/avatars/{n}/a.png");
        let mut store = Store::default();
        for n in 0..MAX_LINKS {
            store.slots.insert(link(n), Slot::Failed);
            store.asked.insert(link(n), 5);
        }
        // All of them were asked for in frame 5: one more does not fit.
        assert!(!make_room(&mut store, 5));
        assert_eq!(store.slots.len(), MAX_LINKS);
        // A frame later they can make room again.
        assert!(make_room(&mut store, 6));
        assert_eq!(store.slots.len(), MAX_LINKS - 1);
    }

    fn seen(disk: &Disk, link: &str, bytes: &[u8]) {
        let mut state = disk.state.lock().unwrap();
        state.seen.insert(link.to_owned(), bytes.to_vec());
        state.dirty = true;
    }

    #[test]
    fn the_cache_is_written_once_the_queue_drains_after_a_download() {
        let a = "https://cdn.discordapp.com/avatars/1/a.png";
        let b = "https://cdn.discordapp.com/avatars/2/b.png";
        let disk = Disk::default();
        disk.pending.store(2, Ordering::SeqCst);
        seen(&disk, a, b"first");
        // Another link is still loading.
        assert!(snapshot(&disk).is_none());
        assert_eq!(disk.pending.load(Ordering::SeqCst), 1);
        seen(&disk, b, b"second");
        let (number, packed) = snapshot(&disk).unwrap();
        assert_eq!(number, 1);
        let entries = unpack(&packed).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(
            (entries[a].as_slice(), entries[b].as_slice()),
            (&b"first"[..], &b"second"[..])
        );
        // Nothing new since: nothing to write, and the count stays at zero.
        assert!(snapshot(&disk).is_none());
        assert_eq!(disk.pending.load(Ordering::SeqCst), 0);
        // A picture read back from the cache does not make it worth writing.
        disk.pending.store(1, Ordering::SeqCst);
        disk.state
            .lock()
            .unwrap()
            .seen
            .insert(a.to_owned(), b"first".to_vec());
        assert!(snapshot(&disk).is_none());
    }

    #[test]
    fn an_older_snapshot_never_replaces_a_newer_one() {
        let disk = Disk::default();
        disk.pending.store(1, Ordering::SeqCst);
        seen(
            &disk,
            "https://cdn.discordapp.com/avatars/1/a.png",
            b"first",
        );
        let (older, _) = snapshot(&disk).unwrap();
        disk.pending.store(1, Ordering::SeqCst);
        seen(
            &disk,
            "https://cdn.discordapp.com/avatars/2/b.png",
            b"second",
        );
        let (newer, packed) = snapshot(&disk).unwrap();
        assert!(newer > older);
        assert_eq!(unpack(&packed).unwrap().len(), 2);

        let mut file = Vec::new();
        // A newer snapshot that could not be written leaves room for an older one.
        write_snapshot(&disk, newer, || false);
        write_snapshot(&disk, older, || {
            file.push(older);
            true
        });
        write_snapshot(&disk, newer, || {
            file.push(newer);
            true
        });
        write_snapshot(&disk, older, || {
            file.push(older);
            true
        });
        assert_eq!(file, [older, newer]);
    }

    #[test]
    fn nothing_the_ui_thread_takes_is_held_while_the_cache_is_written() {
        let disk = Arc::new(Disk::default());
        disk.pending.store(1, Ordering::SeqCst);
        seen(
            &disk,
            "https://cdn.discordapp.com/avatars/1/a.png",
            b"first",
        );
        let (number, _) = snapshot(&disk).unwrap();
        let (writing_tx, writing_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let worker = std::thread::spawn({
            let disk = Arc::clone(&disk);
            move || {
                write_snapshot(&disk, number, || {
                    writing_tx.send(()).unwrap();
                    // The write takes as long as the test needs.
                    let _ = done_rx.recv();
                    true
                });
            }
        });
        writing_rx.recv().unwrap();
        // Mid-write: a link can be queued and a picture noted without waiting.
        disk.pending.fetch_add(1, Ordering::SeqCst);
        assert!(disk.state.try_lock().is_ok());
        done_tx.send(()).unwrap();
        worker.join().unwrap();
        assert_eq!(*disk.written.lock().unwrap(), number);
    }

    #[test]
    fn the_cache_file_round_trips_and_rejects_damage() {
        let link =
            "https://cdn.discordapp.com/avatars/222/0123456789abcdef0123456789abcdef.png?size=64";
        let packed = pack(&[
            (link, b"png-bytes"),
            ("https://example.com/x.png", b"other"),
        ]);
        let entries = unpack(&packed).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[link], b"png-bytes");
        assert!(unpack(&packed[..packed.len() - 1]).is_none());
        assert!(unpack(&[0, 5, b'a']).is_none());
        assert_eq!(unpack(&[]).unwrap().len(), 0);
    }

    #[test]
    fn decodes_small_pngs_and_rejects_anything_else() {
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(64, 64, image::Rgba([1, 2, 3, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        assert_eq!(decode(&png).unwrap().size, [64, 64]);
        let mut big = Vec::new();
        image::RgbaImage::new(512, 8)
            .write_to(&mut std::io::Cursor::new(&mut big), image::ImageFormat::Png)
            .unwrap();
        assert!(decode(&big).is_err());
        assert!(decode(b"GIF89a").is_err());
    }
}
