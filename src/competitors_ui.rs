//! Streams › RWF Guilds: other guilds' progress pulls with their broadcast
//! and the guild's notes. Pull data is Raider.IO's (linked back, as its
//! terms ask); there are no deaths or cooldowns without the guild's logs.

use crate::boss_timeline::{self, BossNotes};
use crate::competitors::{
    self, Boss, Overview, Pull, Pulls, Setup, Show, StreamRole, Video, HEROIC, MYTHIC,
};
use crate::stream_player::{PlaybackCommand, ProviderSessions, StreamPlayer};
use crate::stream_preferences::Preferences;
use crate::stream_widgets::{ACCENT, MUTED, TEXT};
use crate::streams::{self, Provider};
use eframe::egui::{self, Color32, RichText};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How far a stream runs behind Raider.IO's pull times. Measured on Liquid's
/// YouTube archives (Ula'tek Mythic, checked on the stream's own encounter
/// timer): pull 296 showed 4.5 s, pulls 170 and 177 6 and 7 s after Raider.IO's
/// start; one other archive ran 16 s ahead. A pull opens at its start plus
/// this delay, and note times count from that same point.
const STREAM_DELAY_MS: i64 = 5_000;

/// Which pulls the pull list shows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum VideoFilter {
    #[default]
    All,
    With,
    Without,
}

impl VideoFilter {
    const ALL: [(Self, &'static str); 3] = [
        (Self::All, "All"),
        (Self::With, "Video"),
        (Self::Without, "No video"),
    ];

    fn keeps(self, pull: &Pull) -> bool {
        match self {
            Self::All => true,
            Self::With => !pull.videos.is_empty(),
            Self::Without => pull.videos.is_empty(),
        }
    }
}

const RAIL_WIDTH: f32 = 340.0;
const PULL_ROW: f32 = 26.0;
const KILL: Color32 = Color32::from_rgb(69, 211, 127);
const LATE: Color32 = Color32::from_rgb(230, 184, 96);
const ERROR: Color32 = Color32::from_rgb(237, 82, 93);
const SELECTED: Color32 = Color32::from_rgb(62, 32, 36);
const PULLS_REFRESH: Duration = Duration::from_secs(5 * 60);
const NOTES_REFRESH: Duration = Duration::from_secs(15);
const RETRY: Duration = Duration::from_secs(20);

type Reply<T> = mpsc::Receiver<Result<T, streams::Error>>;

#[derive(Clone, PartialEq, Eq, Hash)]
struct PullsKey {
    guild: String,
    raid: String,
    difficulty: u64,
}

#[derive(Clone, PartialEq, Eq)]
struct NotesKey {
    guild: String,
    encounter: u64,
    difficulty: u64,
}

/// What the list shows of one boss's pulls.
#[derive(Debug, PartialEq)]
struct BossView {
    /// Whether each pull went lower than all before it.
    bests: Vec<bool>,
    nights: Vec<Night>,
}

/// A guild's pulls as loaded, with what the view shows of them worked out
/// once. A raid holds thousands of pulls with a video per stream each, so
/// this is shared and read in place, never copied or rescanned per frame.
#[derive(Debug, PartialEq)]
struct Loaded {
    pulls: Pulls,
    /// Every stream that has video in the tier, with its role: the guild
    /// stream, tanks, healers, DPS, then streams with no role, each in the
    /// officers' order.
    streams: Vec<(String, Option<StreamRole>)>,
    /// One per boss, in the order of `pulls.bosses`.
    views: Vec<BossView>,
}

impl From<Pulls> for Loaded {
    fn from(pulls: Pulls) -> Self {
        let mut listed: HashMap<&str, (usize, Option<StreamRole>)> = HashMap::new();
        for (place, (name, role)) in pulls.povs.iter().enumerate() {
            listed.entry(name).or_insert((place, *role));
        }
        let mut seen = HashSet::new();
        let mut streams = Vec::new();
        for video in pulls
            .bosses
            .iter()
            .flat_map(|boss| &boss.pulls)
            .flat_map(|pull| &pull.videos)
        {
            if seen.insert(video.pov.as_str()) {
                let (place, role) = listed
                    .get(video.pov.as_str())
                    .map_or((usize::MAX, None), |(place, role)| (*place, *role));
                streams.push((place, video.pov.clone(), role));
            }
        }
        streams.sort_by_key(|(place, _, role)| {
            (
                role.map_or(StreamRole::ALL.len(), |role| role as usize),
                *place,
            )
        });
        let views = pulls
            .bosses
            .iter()
            .map(|boss| BossView {
                bests: new_bests(&boss.pulls),
                nights: nights(&boss.pulls),
            })
            .collect();
        Self {
            streams: streams
                .into_iter()
                .map(|(_, name, role)| (name, role))
                .collect(),
            views,
            pulls,
        }
    }
}

impl std::ops::Deref for Loaded {
    type Target = Pulls;
    fn deref(&self) -> &Pulls {
        &self.pulls
    }
}

impl Loaded {
    fn boss(&self, encounter: Option<u64>) -> Option<(usize, &Boss)> {
        self.pulls
            .bosses
            .iter()
            .enumerate()
            .find(|(_, boss)| Some(boss.encounter) == encounter)
    }

    /// The pull with this id on this boss, and its place in the boss's pulls.
    fn pull(&self, encounter: Option<u64>, id: Option<u64>) -> Option<(usize, &Pull)> {
        let (_, boss) = self.boss(encounter)?;
        boss.pulls
            .iter()
            .enumerate()
            .find(|(_, pull)| Some(pull.id) == id)
    }
}

struct Target {
    video: competitors::Video,
    seconds: f64,
    autoplay: bool,
}

pub struct CompetitorsUi {
    overview: Option<Rc<Overview>>,
    overview_work: Option<Reply<Overview>>,
    overview_retry: Option<Instant>,
    tier: Option<String>,
    difficulty: u64,
    guild: Option<String>,
    pulls: Option<(PullsKey, Rc<Loaded>, Instant)>,
    /// Every guild, raid and difficulty read this session, so switching back
    /// shows at once while a refresh runs.
    pulls_cache: HashMap<PullsKey, (Rc<Loaded>, Instant)>,
    pulls_work: Option<(PullsKey, Reply<Loaded>)>,
    pulls_retry: Option<(PullsKey, Instant)>,
    boss: Option<u64>,
    pull: Option<u64>,
    scroll_to: Option<usize>,
    notes: Option<(NotesKey, Rc<BossNotes>, Instant)>,
    notes_work: Option<(NotesKey, Reply<BossNotes>, bool)>,
    notes_save: Option<BossNotes>,
    notes_error: Option<String>,
    note_time: String,
    note_text: String,
    notice: Option<String>,
    /// The POV picked last; pulls without it play their first POV.
    pov: Option<String>,
    video_filter: VideoFilter,
    /// Only pulls that set a new best.
    bests_only: bool,
    /// Where the pull's seek bar is being dragged, in fight time.
    scrub_ms: Option<i64>,
    /// The video sync an officer is typing, by pull.
    sync_edit: Option<(u64, String)>,
    /// Raid nights folded in the list, by boss and the night's first pull.
    closed_nights: HashSet<(u64, usize)>,
    // Officers' setup panel: open while `setup_open`, edited in `setup`.
    setup_open: bool,
    setup: Option<Setup>,
    /// The setup as the server has it, for Discard and "Unsaved changes".
    setup_saved: Option<Setup>,
    /// The guild open in the setup, and the Raider.IO link pasted for it.
    setup_pick: usize,
    guild_link: String,
    /// Goes up when a guild or stream row is removed or the setup is read
    /// again, so a field never inherits the undo history or focus of the
    /// field that stood in its place.
    setup_generation: u64,
    /// Guilds and channels officers typed, checked with the server.
    checks: HashMap<competitors::Lookup, CheckState>,
    /// Checks in line, each with the moment it may start.
    check_queue: VecDeque<(competitors::Lookup, Instant)>,
    setup_work: Option<(Reply<Setup>, bool)>,
    setup_error: Option<String>,
    // The broadcast player, shown only while this view is open.
    target: Option<Target>,
    loaded: Option<String>,
    seek: Option<PlaybackCommand>,
    player: Option<StreamPlayer>,
    /// The player is paused and hidden for another tab of Brick.
    kept: bool,
    player_work: Option<Reply<(String, crate::guild::Access, Preferences)>>,
    player_error: Option<String>,
    /// The video and moment the player page was asked for.
    requested: Option<(String, f64)>,
    /// The pull whose video was stopped at its end.
    ended: Option<u64>,
    rect: Option<egui::Rect>,
    // The member's own bookmarks: the rail's Bookmarks tab, the form open on
    // one, and the bookmark waiting for its guild's pulls to load.
    bookmarks: crate::bookmarks::Store,
    bookmark_edit: Option<crate::bookmarks_ui::Editor>,
    bookmark_pending: Option<crate::bookmarks::Bookmark>,
    /// The mark of the bookmark being edited is being dragged on the seek bar.
    mark_drag: bool,
}

impl Default for CompetitorsUi {
    fn default() -> Self {
        Self {
            overview: None,
            overview_work: None,
            overview_retry: None,
            tier: None,
            difficulty: MYTHIC,
            guild: None,
            pulls: None,
            pulls_cache: HashMap::new(),
            pulls_work: None,
            pulls_retry: None,
            boss: None,
            pull: None,
            scroll_to: None,
            notes: None,
            notes_work: None,
            notes_save: None,
            notes_error: None,
            note_time: String::new(),
            note_text: String::new(),
            notice: None,
            pov: None,
            video_filter: VideoFilter::All,
            bests_only: false,
            scrub_ms: None,
            sync_edit: None,
            closed_nights: HashSet::new(),
            setup_open: false,
            setup: None,
            setup_saved: None,
            setup_pick: 0,
            guild_link: String::new(),
            setup_generation: 0,
            checks: HashMap::new(),
            check_queue: VecDeque::new(),
            setup_work: None,
            setup_error: None,
            target: None,
            loaded: None,
            seek: None,
            player: None,
            kept: false,
            player_work: None,
            player_error: None,
            ended: None,
            requested: None,
            rect: None,
            bookmarks: crate::bookmarks::Store::default(),
            bookmark_edit: None,
            bookmark_pending: None,
            mark_drag: false,
        }
    }
}

fn spawn<T: Send + 'static>(
    ctx: &egui::Context,
    work: impl FnOnce(&crate::guild::Access) -> Result<T, streams::Error> + Send + 'static,
) -> Reply<T> {
    let (tx, rx) = mpsc::channel();
    let ctx = ctx.clone();
    crate::guild::spawn(move || {
        let _ = tx.send(crate::streams_ui::access_token().and_then(|access| work(&access)));
        ctx.request_repaint();
    });
    rx
}

fn take<T>(work: &mut Option<Reply<T>>) -> Option<Result<T, streams::Error>> {
    let result = match work.as_ref()?.try_recv() {
        Ok(result) => result,
        Err(mpsc::TryRecvError::Empty) => return None,
        Err(mpsc::TryRecvError::Disconnected) => Err(streams::Error::from(
            "Brick stopped loading. It will try again.".to_string(),
        )),
    };
    *work = None;
    Some(result)
}

/// Height of a row of buttons, boxes and dropdowns.
/// A thin upright line between groups of controls on one row.
fn divider(ui: &mut egui::Ui, height: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(1.0, height), egui::Sense::hover());
    let stroke = ui.visuals().widgets.noninteractive.bg_stroke;
    ui.painter().vline(rect.center().x, rect.y_range(), stroke);
}

const CONTROL_ROW: f32 = 30.0;
/// About how tall every box in the setup's field rows is: text fields,
/// dropdowns and buttons alike, so their edges line up.
const FIELD_HEIGHT: f32 = CONTROL_ROW - 2.0;
const SCRUB_ROW: f32 = 22.0;
/// Field labels in the setup.
const TEXT_SOFT: Color32 = Color32::from_rgb(183, 194, 208);

enum CheckState {
    /// In line, after this many failed tries.
    Waiting(u8),
    Running(Reply<Option<competitors::Found>>, u8),
    Done(Option<competitors::Found>),
    Failed,
}

/// Setup checks that run at once. The server reads Twitch and YouTube a few
/// channels at a time, so more would only wait there.
const CHECKS_AT_ONCE: usize = 4;
/// How often one setup check is tried before it shows as failed.
const CHECK_TRIES: u8 = 3;
const CHECK_RETRY: Duration = Duration::from_secs(3);

/// The officer's nudge for one pull on one stream recording.
fn stream_sync(notes: &BossNotes, pull: &Pull, video: &Video) -> i64 {
    if let Some(offset) = notes
        .stream_syncs
        .get(&pull.id)
        .and_then(|videos| videos.get(&video.key()))
    {
        return *offset;
    }
    let first = pull
        .videos
        .first()
        .is_some_and(|first| first.key() == video.key());
    let moved = notes.stream_syncs.contains_key(&pull.id);
    if first && !moved {
        notes.syncs.get(&pull.id).copied().unwrap_or(0)
    } else {
        0
    }
}

/// Every guild and channel in a setup, to check when it opens.
fn setup_lookups(setup: Option<&Setup>) -> Vec<competitors::Lookup> {
    let mut lookups = Vec::new();
    for guild in setup.iter().flat_map(|setup| &setup.guilds) {
        lookups.push(competitors::Lookup::Guild {
            region: guild.region.clone(),
            realm: competitors::realm_slug(&guild.realm),
            guild: guild.guild.trim().to_owned(),
        });
        for pov in &guild.povs {
            if !pov.twitch.trim().is_empty() {
                lookups.push(competitors::Lookup::Twitch(pov.twitch.trim().to_owned()));
            }
            if !pov.youtube.trim().is_empty() {
                lookups.push(competitors::Lookup::Youtube(pov.youtube.trim().to_owned()));
            }
        }
    }
    lookups
}

/// "✓ Team Liquid MMO", "Not found on …", "Checking…" or nothing.
fn found_label(ui: &mut egui::Ui, state: Option<&CheckState>, missing: &str) {
    match state {
        Some(CheckState::Done(Some(found))) => {
            // One line of text tall, not as tall as the fields around it.
            let line = ui.text_style_height(&egui::TextStyle::Body);
            let size = egui::vec2(ui.available_width(), line);
            ui.allocate_ui_with_layout(
                size,
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    tick(ui, KILL);
                    ui.label(RichText::new(&found.name).color(KILL));
                },
            );
        }
        Some(CheckState::Done(None)) => {
            ui.label(RichText::new(missing).color(ERROR));
        }
        Some(CheckState::Waiting(_) | CheckState::Running(..)) => {
            ui.label(RichText::new("Checking…").color(MUTED));
        }
        Some(CheckState::Failed) => {
            ui.label(RichText::new("Couldn't check right now").color(MUTED));
        }
        None => {}
    }
}

fn setup_card(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::new()
        .fill(PANEL)
        .stroke(egui::Stroke::new(1.0_f32, Color32::from_rgb(47, 52, 61)))
        .corner_radius(8.0)
        .inner_margin(egui::Margin::symmetric(18, 14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 8.0;
            add(ui);
        });
}

/// A numbered step heading.
fn step(ui: &mut egui::Ui, number: u32, title: &str) {
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(24.0, 24.0), egui::Sense::hover());
        ui.painter().circle_filled(rect.center(), 12.0, ACCENT);
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            number.to_string(),
            egui::FontId::proportional(13.0),
            Color32::from_rgb(21, 23, 28),
        );
        ui.label(RichText::new(title).size(15.0).strong().color(TEXT));
    });
}

/// The space above and below a field's line of text that makes the field
/// about `FIELD_HEIGHT` tall. TextEdit's `min_size` only widens it.
fn field_margin(ui: &egui::Ui) -> i8 {
    ((FIELD_HEIGHT - ui.text_style_height(&egui::TextStyle::Body)) / 2.0).round() as i8
}

/// How tall `field` makes a text field; dropdowns and buttons beside it are
/// given the same height.
fn field_height(ui: &egui::Ui) -> f32 {
    ui.text_style_height(&egui::TextStyle::Body) + 2.0 * f32::from(field_margin(ui))
}

/// A one-line text field as tall as the dropdowns and buttons beside it,
/// with its text centred in the box.
fn field<'t>(ui: &egui::Ui, edit: egui::TextEdit<'t>) -> egui::TextEdit<'t> {
    edit.margin(egui::Margin::symmetric(4, field_margin(ui)))
        .vertical_align(egui::Align::Center)
}

/// A field with its label above it.
fn labelled(ui: &mut egui::Ui, label: &str, width: f32, add: impl FnOnce(&mut egui::Ui)) {
    ui.allocate_ui_with_layout(
        egui::vec2(width, 52.0),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            ui.label(RichText::new(label).small().color(TEXT_SOFT));
            add(ui);
        },
    );
}

/// An on/off pill: ticked and outlined in the accent when on, grey when off.
fn chip(ui: &mut egui::Ui, label: &str, on: bool) -> egui::Response {
    let font = egui::FontId::proportional(14.0);
    let color = if on { TEXT } else { MUTED };
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, color);
    let tick_width = if on { 20.0 } else { 0.0 };
    let size = egui::vec2(galley.size().x + tick_width + 32.0, 32.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let hovered = response.hovered();
    let painter = ui.painter();
    painter.rect(
        rect,
        16.0,
        if on {
            SELECTED
        } else {
            Color32::from_rgb(35, 39, 47)
        },
        egui::Stroke::new(
            1.0_f32,
            if on {
                ACCENT
            } else if hovered {
                Color32::from_rgb(90, 96, 110)
            } else {
                Color32::from_rgb(47, 52, 61)
            },
        ),
        egui::StrokeKind::Inside,
    );
    let mut x = rect.left() + 16.0;
    if on {
        let mark =
            egui::Rect::from_min_size(egui::pos2(x, rect.center().y - 6.0), egui::vec2(12.0, 12.0));
        let point = |px: f32, py: f32| mark.left_top() + egui::vec2(px * 12.0, py * 12.0);
        painter.line(
            vec![point(0.1, 0.55), point(0.4, 0.85), point(0.95, 0.15)],
            egui::Stroke::new(2.0_f32, TEXT),
        );
        x += tick_width;
    }
    painter.galley(
        egui::pos2(x, rect.center().y - galley.size().y / 2.0),
        galley,
        color,
    );
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(if on {
            "Shown. Click to hide."
        } else {
            "Hidden. Click to show."
        })
}

/// A painted check mark, so it never depends on the font.
fn tick(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
    let point = |x: f32, y: f32| rect.left_top() + egui::vec2(x * rect.width(), y * rect.height());
    ui.painter().line(
        vec![point(0.12, 0.55), point(0.4, 0.82), point(0.9, 0.2)],
        egui::Stroke::new(2.0_f32, color),
    );
}

/// A small on/off switch.
fn toggle(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    let (rect, mut response) = ui.allocate_exact_size(egui::vec2(34.0, 20.0), egui::Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    let painter = ui.painter();
    painter.rect_filled(
        rect,
        10.0,
        if *on {
            ACCENT
        } else {
            Color32::from_rgb(58, 63, 74)
        },
    );
    let x = if *on {
        rect.right() - 10.0
    } else {
        rect.left() + 10.0
    };
    painter.circle_filled(egui::pos2(x, rect.center().y), 7.0, TEXT);
    response
}
const KNOB: f32 = 6.0;
/// How near the pointer must be to a bookmark's mark to drag it.
const MARK_GRAB: f32 = 9.0;
/// Room the officers' video sync box takes on the seek bar's row.
const SYNC_WIDTH: f32 = 170.0;

/// A video sync as officers type it: seconds, signed, up to one decimal.
fn format_sync(offset_ms: i64) -> String {
    if offset_ms == 0 {
        return "0".into();
    }
    let text = format!("{:+.1}", offset_ms as f64 / 1000.0);
    text.trim_end_matches(".0").to_owned()
}

/// Reads a typed video sync: "2.5", "+2.5", "-1", "−1.5 s". `None` when it is
/// not a number or is more than the server keeps.
fn parse_sync(text: &str) -> Option<i64> {
    let text = text
        .trim()
        .trim_end_matches('s')
        .trim()
        .replace('−', "-")
        .replace(',', ".");
    let text = if text.is_empty() {
        "0".to_string()
    } else {
        text
    };
    let seconds: f64 = text.parse().ok().filter(|s: &f64| s.is_finite())?;
    let ms = (seconds * 10.0).round() as i64 * 100;
    (ms.abs() <= boss_timeline::MAX_SYNC_MS).then_some(ms)
}

/// A row whose controls all share one height and sit centred on it.
fn control_row<R>(ui: &mut egui::Ui, height: f32, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let size = egui::vec2(ui.available_width(), height);
    ui.allocate_ui_with_layout(
        size,
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_size(size);
            ui.spacing_mut().interact_size.y = height - 2.0;
            add(ui)
        },
    )
    .inner
}

/// A dropdown button whose list never scrolls or resizes while it is open.
fn dropdown(
    ui: &mut egui::Ui,
    id: impl std::hash::Hash,
    text: RichText,
    width: f32,
    contents: impl FnOnce(&mut egui::Ui),
) {
    let button = ui.add(
        egui::Button::new(text)
            .right_text(RichText::new("⏷").small())
            .min_size(egui::vec2(width, ui.spacing().interact_size.y)),
    );
    egui::Popup::menu(&button)
        .id(egui::Id::new(id))
        .width(button.rect.width())
        .close_behavior(egui::PopupCloseBehavior::CloseOnClick)
        .show(|ui| {
            ui.set_min_width(button.rect.width());
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            contents(ui);
        });
}

/// The WoW role icon, or the guild stream's own icon.
pub(crate) fn role_texture(ctx: &egui::Context, role: StreamRole) -> egui::TextureHandle {
    use crate::profile::RaidRole;
    let raid = match role {
        StreamRole::Guild => None,
        StreamRole::Tank => Some(RaidRole::Tank),
        StreamRole::Healer => Some(RaidRole::Healer),
        StreamRole::Dps => Some(RaidRole::Dps),
    };
    if let Some(raid) = raid {
        return crate::profile::role_texture(ctx, raid);
    }
    let id = egui::Id::new("competitor-guild-stream-texture");
    if let Some(texture) = ctx.data(|data| data.get_temp::<egui::TextureHandle>(id)) {
        return texture;
    }
    let image = image::load_from_memory(include_bytes!("assets/roles/guild.png"))
        .expect("bundled guild stream icon")
        .to_rgba8();
    let color = egui::ColorImage::from_rgba_unmultiplied(
        [image.width() as usize, image.height() as usize],
        image.as_raw(),
    );
    let texture = ctx.load_texture("Guild stream", color, egui::TextureOptions::LINEAR);
    ctx.data_mut(|data| data.insert_temp(id, texture.clone()));
    texture
}

/// A button's text with the role's icon in front of it.
fn with_role_icon<'a>(ui: &egui::Ui, role: Option<StreamRole>, text: RichText) -> egui::Button<'a> {
    match role {
        Some(role) => egui::Button::image_and_text(
            egui::Image::new(&role_texture(ui.ctx(), role))
                .fit_to_exact_size(egui::vec2(16.0, 16.0)),
            text,
        ),
        None => egui::Button::new(text),
    }
}

/// A stream's role in the setup: Tank, Healer, DPS or None, with its icon.
fn role_dropdown(ui: &mut egui::Ui, id: impl std::hash::Hash, role: &mut Option<StreamRole>) {
    let text = RichText::new(role.map_or("None", StreamRole::label)).color(if role.is_some() {
        TEXT
    } else {
        MUTED
    });
    let button = ui.add(
        with_role_icon(ui, *role, text)
            .right_text(RichText::new("⏷").small())
            .wrap_mode(egui::TextWrapMode::Extend)
            .min_size(egui::vec2(110.0, 0.0)),
    );
    egui::Popup::menu(&button)
        .id(egui::Id::new(id))
        .width(button.rect.width())
        .close_behavior(egui::PopupCloseBehavior::CloseOnClick)
        .show(|ui| {
            ui.set_min_width(button.rect.width());
            for option in StreamRole::ALL.map(Some).into_iter().chain([None]) {
                let label = RichText::new(option.map_or("None", StreamRole::label));
                if ui
                    .add(
                        with_role_icon(ui, option, label)
                            .selected(*role == option)
                            .frame_when_inactive(false),
                    )
                    .clicked()
                {
                    *role = option;
                }
            }
        });
}

fn clock(seconds: i64) -> String {
    let s = seconds.max(0);
    format!("{}:{:02}", s / 60, s % 60)
}

/// "Thu 3 Sep, 20:42 CEST", in the time Brick shows everywhere.
fn when(start_ms: i64) -> String {
    crate::stream_time::pull_start_time(start_ms).map_or_else(String::new, |(at, zone)| {
        format!(
            "{} {} {}, {:02}:{:02} {zone}",
            &at.weekday().to_string()[..3],
            at.day(),
            &at.month().to_string()[..3],
            at.hour(),
            at.minute()
        )
    })
}

fn day(start_ms: i64) -> String {
    crate::stream_time::pull_start_time(start_ms).map_or_else(String::new, |(at, _)| {
        format!(
            "{} {} {}",
            &at.weekday().to_string()[..3],
            at.day(),
            &at.month().to_string()[..3]
        )
    })
}

/// A raid night ends when the guild stops pulling for a few hours; guilds
/// from other regions raid across midnight here.
const NIGHT_GAP_MS: i64 = 3 * 3600 * 1000;

/// One raid night: its first and last pull, its day and start time.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Night {
    first: usize,
    last: usize,
    day: String,
    start: String,
}

/// The raid nights of a boss's pulls, oldest first.
fn nights(pulls: &[Pull]) -> Vec<Night> {
    let mut nights: Vec<Night> = Vec::new();
    for (index, pull) in pulls.iter().enumerate() {
        let new = index == 0 || pull.start_ms - pulls[index - 1].end_ms > NIGHT_GAP_MS;
        if new {
            let start = crate::stream_time::pull_start_time(pull.start_ms)
                .map_or_else(String::new, |(at, _)| {
                    format!("{:02}:{:02}", at.hour(), at.minute())
                });
            nights.push(Night {
                first: index,
                last: index,
                day: day(pull.start_ms),
                start,
            });
        } else if let Some(night) = nights.last_mut() {
            night.last = index;
        }
    }
    nights
}

fn pull_color(pull: &Pull) -> Color32 {
    if pull.kill {
        KILL
    } else if pull.phase.as_deref().is_some_and(|phase| phase != "P1") {
        LATE
    } else {
        TEXT
    }
}

impl CompetitorsUi {
    /// Serves a player kept for the member's return from another tab: its
    /// Pause is only sent once the page is ready, and `poll_playback` keeps
    /// asking for the frames that takes. Nothing else on this page runs.
    pub fn rest(&mut self, ctx: &egui::Context) {
        let Some(player) = &mut self.player else {
            return;
        };
        player.poll_playback(ctx);
        let waiting = crate::stream_player::pump_events();
        if player.failure().is_some() || (self.kept && !player.may_stay_hidden(true)) {
            // Closed as leaving this tab closed it before: the video is asked
            // for again when they come back.
            self.stop();
            return;
        }
        // Nothing else asks for frames on another tab. A hidden player is
        // served at the pace `StreamsUi::repaint_after` gives one, and on
        // Linux at the visible pace until its Pause is confirmed.
        let pace = if cfg!(target_os = "linux") && (waiting || !player.resting()) {
            33
        } else {
            500
        };
        ctx.request_repaint_after(Duration::from_millis(pace));
    }

    pub fn stop(&mut self) {
        self.kept = false;
        self.player = None;
        self.player_work = None;
        self.requested = None;
        self.loaded = None;
        self.seek = None;
        self.rect = None;
    }

    pub fn fullscreen(&self) -> bool {
        self.player
            .as_ref()
            .is_some_and(StreamPlayer::is_fullscreen)
    }

    pub fn draw_fullscreen(&mut self, rect: egui::Rect, exit: bool) {
        self.rect = Some(rect);
        if exit {
            if let Some(player) = &self.player {
                player.exit_fullscreen();
            }
        }
    }

    /// The signed-in member's book of bookmarks.
    pub fn set_bookmarks(&mut self, store: crate::bookmarks::Store) {
        self.bookmarks = store;
        self.bookmark_edit = None;
        self.bookmark_pending = None;
    }

    /// Opens a bookmark's guild, boss, pull and stream at its time. The pull
    /// plays once that guild's pulls are read.
    pub fn open_bookmark(&mut self, bookmark: &crate::bookmarks::Bookmark) {
        self.open_bookmark_at(bookmark, bookmark.at_ms);
    }

    fn open_bookmark_at(&mut self, bookmark: &crate::bookmarks::Bookmark, at_ms: i64) {
        let crate::bookmarks::Source::Rwf {
            guild,
            raid,
            difficulty,
            encounter,
            pov,
            ..
        } = &bookmark.source
        else {
            return;
        };
        self.setup_open = false;
        self.guild = Some(guild.clone());
        self.tier = Some(raid.clone());
        self.difficulty = *difficulty;
        self.boss = Some(*encounter);
        self.pov = Some(pov.clone());
        self.player_error = None;
        let mut pending = bookmark.clone();
        pending.at_ms = at_ms;
        self.bookmark_pending = Some(pending);
        self.play_pending_bookmark();
    }

    /// Plays the waiting bookmark if its guild's pulls are the ones open.
    fn play_pending_bookmark(&mut self) {
        let Some(bookmark) = self.bookmark_pending.clone() else {
            return;
        };
        let crate::bookmarks::Source::Rwf {
            guild,
            raid,
            difficulty,
            encounter,
            pull,
            ..
        } = &bookmark.source
        else {
            self.bookmark_pending = None;
            return;
        };
        let (encounter, pull) = (*encounter, *pull);
        if Some(guild) != self.guild.as_ref()
            || Some(raid) != self.tier.as_ref()
            || *difficulty != self.difficulty
        {
            // The member opened another guild, raid or difficulty while this
            // one's pulls were read: the bookmark is not played over it.
            self.bookmark_pending = None;
            return;
        }
        let Some(loaded) = self
            .pulls
            .as_ref()
            .filter(|(key, _, _)| self.is_open(key))
            .map(|(_, loaded, _)| Rc::clone(loaded))
        else {
            return;
        };
        self.bookmark_pending = None;
        match loaded.pull(Some(encounter), Some(pull)) {
            Some((index, found)) => {
                self.boss = Some(encounter);
                self.pull = Some(found.id);
                self.scroll_to = Some(index);
                self.ended = None;
                self.notice = None;
                self.seek_to(found, bookmark.at_ms, true);
            }
            None => self.notice = Some("That pull is no longer in the list.".into()),
        }
    }

    /// Whether `bookmark` is on the pull now open.
    fn on_open_pull(&self, bookmark: &crate::bookmarks::Bookmark) -> bool {
        matches!(&bookmark.source, crate::bookmarks::Source::Rwf {
            guild, raid, difficulty, encounter, pull, ..
        } if Some(guild) == self.guild.as_ref()
            && Some(raid) == self.tier.as_ref()
            && *difficulty == self.difficulty
            && Some(*encounter) == self.boss
            && Some(*pull) == self.pull)
    }

    /// Saves the moment now playing of the open pull's stream, without
    /// stopping the video, and opens its strip under the player.
    fn add_bookmark(&mut self, index: usize, pull: &Pull, boss_name: &str) {
        let (Some(guild), Some(raid), Some(encounter)) =
            (self.guild.clone(), self.tier.clone(), self.boss)
        else {
            return;
        };
        let Some(video) = self.video_of(pull) else {
            return;
        };
        let length_ms = (pull.end_ms - pull.start_ms).max(1000);
        let guild_name = self
            .overview
            .as_ref()
            .and_then(|overview| overview.guilds.iter().find(|entry| entry.id == guild))
            .map(|entry| entry.name.clone())
            .unwrap_or_default();
        let role = self
            .pulls
            .as_ref()
            .and_then(|(_, loaded, _)| loaded.streams.iter().find(|(name, _)| *name == video.pov))
            .and_then(|(_, role)| *role);
        let bookmark = crate::bookmarks::Bookmark {
            id: 0,
            name: String::new(),
            at_ms: self.fight_ms().unwrap_or(0).clamp(0, length_ms),
            boss: boss_name.to_owned(),
            pull_number: index as u32 + 1,
            result: pull.progress(),
            length_ms,
            raider: video.pov.clone(),
            role: role.map(|role| crate::bookmarks_ui::role_name(role).to_owned()),
            guild_name,
            lists: Vec::new(),
            source: crate::bookmarks::Source::Rwf {
                guild,
                raid,
                difficulty: self.difficulty,
                encounter,
                pull: pull.id,
                pov: video.pov.clone(),
            },
        };
        let Some(id) = self.bookmarks.change(|book| book.add(bookmark)).flatten() else {
            // The book is full, or the pull is one the server would not keep.
            self.notice = self.bookmarks.read(|book| book.refusal().to_owned());
            return;
        };
        self.bookmark_edit = self
            .bookmarks
            .read(|book| book.get(id).map(crate::bookmarks_ui::Editor::open))
            .flatten();
    }

    /// The loaded pulls, to read while this view changes.
    fn loaded(&self) -> Option<Rc<Loaded>> {
        self.pulls.as_ref().map(|(_, loaded, _)| Rc::clone(loaded))
    }

    fn selection(&self) -> Option<(&Pulls, &Boss)> {
        let (_, loaded, _) = self.pulls.as_ref()?;
        let (_, boss) = loaded.boss(self.boss)?;
        Some((&loaded.pulls, boss))
    }

    fn selected_pull(&self) -> Option<(usize, &Pull)> {
        let (_, loaded, _) = self.pulls.as_ref()?;
        loaded.pull(self.boss, self.pull)
    }

    /// Whether the open guild, raid and difficulty are the ones in `key`.
    fn is_open(&self, key: &PullsKey) -> bool {
        self.guild.as_ref() == Some(&key.guild)
            && self.tier.as_ref() == Some(&key.raid)
            && self.difficulty == key.difficulty
    }

    fn pulls_key(&self) -> Option<PullsKey> {
        Some(PullsKey {
            guild: self.guild.clone()?,
            raid: self.tier.clone()?,
            difficulty: self.difficulty,
        })
    }

    /// The next pull the list shows, before (`-1`) or after (`1`) `index`.
    fn step(&self, index: usize, direction: isize) -> Option<usize> {
        let (_, loaded, _) = self.pulls.as_ref()?;
        let (at, boss) = loaded.boss(self.boss)?;
        let bests = &loaded.views[at].bests;
        let keeps = |i: &usize| self.keeps(&boss.pulls, bests, *i);
        if direction < 0 {
            (0..index).rev().find(keeps)
        } else {
            (index + 1..boss.pulls.len()).find(keeps)
        }
    }

    fn show(&self) -> Show {
        self.overview
            .as_ref()
            .map(|overview| overview.show)
            .unwrap_or_default()
    }

    /// The pull's broadcast from the picked POV, else its first one.
    fn video_of<'a>(&self, pull: &'a Pull) -> Option<&'a Video> {
        pull.videos
            .iter()
            .find(|video| Some(&video.pov) == self.pov.as_ref())
            .or_else(|| pull.videos.first())
    }

    fn notes_key(&self) -> Option<NotesKey> {
        if !self.show().notes {
            return None;
        }
        Some(NotesKey {
            guild: self.guild.clone()?,
            encounter: self.boss?,
            difficulty: self.difficulty,
        })
    }

    pub fn tick(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        if let Some(result) = take(&mut self.overview_work) {
            match result {
                Ok(overview) => {
                    // Officers may have hidden the open tier or guild.
                    if !overview
                        .tiers
                        .iter()
                        .any(|tier| Some(&tier.slug) == self.tier.as_ref())
                    {
                        self.tier = overview.tiers.first().map(|tier| tier.slug.clone());
                        self.boss = None;
                    }
                    if !overview
                        .guilds
                        .iter()
                        .any(|guild| Some(&guild.id) == self.guild.as_ref())
                    {
                        self.guild = overview.guilds.first().map(|guild| guild.id.clone());
                        self.boss = None;
                    }
                    self.overview = Some(Rc::new(overview));
                    self.notice = None;
                }
                Err(error) => {
                    self.notice = Some(error.message);
                    self.overview_retry = Some(now + RETRY);
                }
            }
        }
        if self.overview.is_none()
            && self.overview_work.is_none()
            && self.overview_retry.is_none_or(|at| at <= now)
        {
            self.overview_work = Some(spawn(ctx, competitors::fetch_overview));
        }

        if let Some((rx, saving)) = &mut self.setup_work {
            let saving = *saving;
            let mut work = Some(std::mem::replace(rx, mpsc::channel().1));
            match take(&mut work) {
                Some(Ok(setup)) => {
                    self.setup_work = None;
                    self.setup_error = None;
                    if saving {
                        // Everyone's view follows on its next read; ours follows now.
                        self.setup_open = false;
                        self.setup = None;
                        self.setup_saved = None;
                        self.pulls_cache.clear();
                        self.overview = None;
                        self.overview_retry = None;
                        self.pulls = None;
                        self.notes = None;
                    } else {
                        // Opens on the guild whose pulls were open.
                        self.setup_pick = setup
                            .guilds
                            .iter()
                            .position(|guild| Some(&guild.id) == self.guild.as_ref())
                            .unwrap_or(0);
                        self.setup_saved = Some(setup.clone());
                        self.setup = Some(setup);
                        self.guild_link.clear();
                        self.setup_generation += 1;
                        // Show what the saved guilds and channels are.
                        for lookup in setup_lookups(self.setup.as_ref()) {
                            self.ask(lookup, false);
                        }
                    }
                }
                Some(Err(error)) => {
                    self.setup_work = None;
                    self.setup_error = Some(error.message);
                }
                None => {
                    if let Some(work) = work {
                        self.setup_work = Some((work, saving));
                    }
                }
            }
        }
        self.poll_checks(ctx);
        if self.setup_open
            && self.setup.is_none()
            && self.setup_work.is_none()
            && self.setup_error.is_none()
        {
            self.setup_work = Some((spawn(ctx, competitors::fetch_setup), false));
        }

        if let Some((key, rx)) = &mut self.pulls_work {
            let key = key.clone();
            let mut work = Some(std::mem::replace(rx, mpsc::channel().1));
            if let Some(result) = take(&mut work) {
                self.pulls_work = None;
                match result {
                    Ok(pulls) if self.is_open(&key) => {
                        let pulls = Rc::new(pulls);
                        self.pulls_cache
                            .insert(key.clone(), (Rc::clone(&pulls), now));
                        self.adopt_pulls(key, pulls);
                        self.notice = None;
                    }
                    Ok(pulls) => {
                        self.pulls_cache.insert(key, (Rc::new(pulls), now));
                    }
                    Err(error) => {
                        self.notice = Some(error.message);
                        self.pulls_retry = Some((key, now + RETRY));
                    }
                }
            } else if let Some(work) = work {
                self.pulls_work = Some((key, work));
            }
        }
        if let Some(key) = self.pulls_key() {
            let shown = self
                .pulls
                .as_ref()
                .is_some_and(|(loaded, _, _)| *loaded == key);
            if let Some((pulls, read)) = self.pulls_cache.get(&key).filter(|_| !shown).cloned() {
                self.adopt_pulls(key.clone(), pulls);
                if let Some((_, _, at)) = &mut self.pulls {
                    *at = read;
                }
            }
            let stale = self.pulls.as_ref().is_none_or(|(loaded, _, read)| {
                *loaded != key || now.duration_since(*read) >= PULLS_REFRESH
            });
            let waiting = self
                .pulls_retry
                .as_ref()
                .is_some_and(|(retry, at)| *retry == key && *at > now);
            let busy = self.pulls_work.as_ref().is_some_and(|(k, _)| *k == key);
            if stale && !waiting && !busy {
                let (guild, raid, difficulty) =
                    (key.guild.clone(), key.raid.clone(), key.difficulty);
                self.pulls_work = Some((
                    key,
                    spawn(ctx, move |access| {
                        // The lists the view shows are worked out here, off
                        // the thread that draws.
                        competitors::fetch_pulls(access, &guild, &raid, difficulty)
                            .map(Loaded::from)
                    }),
                ));
            }
        }

        if let Some((key, rx, saving)) = &mut self.notes_work {
            let (key, saving) = (key.clone(), *saving);
            let mut work = Some(std::mem::replace(rx, mpsc::channel().1));
            if let Some(result) = take(&mut work) {
                self.notes_work = None;
                match result {
                    Ok(notes) if Some(&key) == self.notes_key().as_ref() => {
                        let pull = self.selected_pull().map(|(_, pull)| pull.clone());
                        let before = pull.as_ref().map(|pull| self.sync_ms(pull));
                        if let Some(queued) = self.notes_save.as_mut().filter(|_| saving) {
                            // Edits made while this save ran go out next, on
                            // top of what it saved.
                            queued.revision = notes.revision;
                            if let Some((_, shown, read)) = &mut self.notes {
                                Rc::make_mut(shown).revision = notes.revision;
                                *read = now;
                            }
                        } else if saving || self.notes_save.is_none() {
                            // A read never replaces an officer's unsaved edit.
                            self.notes = Some((key, Rc::new(notes), now));
                            self.notes_error = None;
                        }
                        if let Some(pull) = pull {
                            if before != Some(self.sync_ms(&pull)) && self.target.is_some() {
                                let at = self.fight_ms().unwrap_or(0);
                                let autoplay = self.target.as_ref().is_some_and(|t| t.autoplay);
                                self.seek_to(&pull, at, autoplay);
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(error) => {
                        self.notes_error = Some(error.message);
                        if saving {
                            // Reload what the server has after a refused save.
                            self.notes = None;
                        } else if let Some((_, _, read)) = &mut self.notes {
                            *read = now;
                        }
                    }
                }
            } else if let Some(work) = work {
                self.notes_work = Some((key, work, saving));
            }
        }
        if self.notes_work.is_none() {
            if let Some(next) = self.notes_save.take() {
                if let Some(key) = self.notes_key().filter(|key| {
                    key.encounter == next.encounter && key.difficulty == next.difficulty
                }) {
                    let guild = key.guild.clone();
                    self.notes_work = Some((
                        key,
                        spawn(ctx, move |access| {
                            competitors::save_notes(access, &guild, &next)
                        }),
                        true,
                    ));
                }
            } else if let Some(key) = self.notes_key() {
                let due = self.notes.as_ref().is_none_or(|(loaded, _, read)| {
                    *loaded != key || now.duration_since(*read) >= NOTES_REFRESH
                });
                if due {
                    let guild = key.guild.clone();
                    let (encounter, difficulty) = (key.encounter, key.difficulty);
                    self.notes_work = Some((
                        key,
                        spawn(ctx, move |access| {
                            competitors::fetch_notes(access, &guild, encounter, difficulty)
                        }),
                        false,
                    ));
                }
            }
        }
        if self.notes_key().is_some() {
            ctx.request_repaint_after(NOTES_REFRESH);
        }

        if let Some(player) = &mut self.player {
            player.poll_playback(ctx);
            crate::stream_player::pump_events();
            if let Some(error) = player.failure() {
                self.player = None;
                self.loaded = None;
                self.player_error = Some(error);
            }
        }
    }

    fn adopt_pulls(&mut self, key: PullsKey, pulls: Rc<Loaded>) {
        let boss = self
            .boss
            .filter(|encounter| pulls.bosses.iter().any(|boss| boss.encounter == *encounter))
            .or_else(|| {
                // Open on the boss they are progressing, else the last killed one.
                pulls
                    .bosses
                    .iter()
                    .find(|boss| !boss.pulls.is_empty() && boss.killed().is_none())
                    .or_else(|| {
                        pulls
                            .bosses
                            .iter()
                            .rev()
                            .find(|boss| !boss.pulls.is_empty())
                    })
                    .map(|boss| boss.encounter)
            });
        let fresh = self.boss != boss;
        self.boss = boss;
        self.pulls = Some((key, pulls, Instant::now()));
        if fresh || self.selected_pull().is_none() {
            self.open_boss_default();
        }
        self.play_pending_bookmark();
    }

    fn open_boss_default(&mut self) {
        let index = self.selection().and_then(|(_, boss)| {
            boss.killed()
                .map(|_| boss.pulls.len() - 1)
                .or_else(|| boss.pulls.len().checked_sub(1))
        });
        match index {
            Some(index) => self.select(index, true),
            None => {
                self.pull = None;
                self.target = None;
            }
        }
    }

    fn select(&mut self, index: usize, autoplay: bool) {
        let Some(loaded) = self.loaded() else {
            return;
        };
        let Some(pull) = loaded
            .boss(self.boss)
            .and_then(|(_, boss)| boss.pulls.get(index))
        else {
            return;
        };
        self.pull = Some(pull.id);
        self.scroll_to = Some(index);
        self.player_error = None;
        self.seek_to(pull, 0, autoplay);
    }

    /// Plays `pull` from `offset_ms` into the fight.
    fn seek_to(&mut self, pull: &Pull, offset_ms: i64, autoplay: bool) {
        let Some(video) = self.video_of(pull) else {
            self.target = None;
            return;
        };
        let start = video.seconds as i64 * 1000 + STREAM_DELAY_MS + self.sync_ms(pull);
        let seconds = ((start + offset_ms).max(0)) as f64 / 1000.0;
        if self.player.is_some() && self.loaded.as_deref().is_some_and(|key| video.is(key)) {
            self.seek = Some(if autoplay {
                PlaybackCommand::Seek(seconds)
            } else {
                PlaybackCommand::SeekPaused(seconds)
            });
        }
        self.target = Some(Target {
            video: video.clone(),
            seconds,
            autoplay,
        });
    }

    /// Fight time now playing, for "Now" on a note.
    fn fight_ms(&self) -> Option<i64> {
        let (_, pull) = self.selected_pull()?;
        let video = self.video_of(pull)?;
        let state = self.player.as_ref()?.playback_state();
        let start = video.seconds as i64 * 1000 + STREAM_DELAY_MS + self.sync_ms(pull);
        (state.ready && self.loaded.as_deref().is_some_and(|key| video.is(key)))
            .then(|| (state.seconds * 1000.0).round() as i64 - start)
            .filter(|ms| *ms >= 0)
    }

    /// An officer's video nudge for the pull on the stream now picked, on top
    /// of the usual delay. Each stream keeps its own; a nudge saved before
    /// streams had their own belongs to the pull's first stream.
    fn sync_ms(&self, pull: &Pull) -> i64 {
        let (Some((_, notes, _)), Some(video)) = (&self.notes, self.video_of(pull)) else {
            return 0;
        };
        stream_sync(notes, pull, video)
    }

    /// Sets the pull's video sync on the stream now picked and keeps playing
    /// the same moment.
    fn set_sync(&mut self, pull: &Pull, offset_ms: i64) {
        let (Some((_, notes, _)), Some(video)) = (&self.notes, self.video_of(pull)) else {
            return;
        };
        if offset_ms == self.sync_ms(pull) {
            return;
        }
        let mut next = BossNotes::clone(notes);
        // An older pull-wide nudge moves onto the stream it was set for.
        if let (Some(old), Some(first)) = (next.syncs.remove(&pull.id), pull.videos.first()) {
            next.stream_syncs
                .entry(pull.id)
                .or_default()
                .entry(first.key())
                .or_insert(old);
        }
        let offset = offset_ms.clamp(-boss_timeline::MAX_SYNC_MS, boss_timeline::MAX_SYNC_MS);
        let videos = next.stream_syncs.entry(pull.id).or_default();
        if offset == 0 {
            videos.remove(&video.key());
        } else {
            videos.insert(video.key(), offset);
        }
        if videos.is_empty() {
            next.stream_syncs.remove(&pull.id);
        }
        let at = self.fight_ms().unwrap_or(0);
        self.store_notes(next);
        self.seek_to(pull, at, true);
    }

    /// `keep`: the member is on another tab of Brick. The player is paused and
    /// hidden as it is while this page has no video to show, and shows the
    /// same video where it was when they come back.
    pub fn update_player(
        &mut self,
        frame: &eframe::Frame,
        ctx: &egui::Context,
        allowed: bool,
        keep: bool,
        sessions: &Rc<ProviderSessions>,
    ) {
        let (Some(rect), Some(target), true) = (self.rect, self.target.as_ref(), allowed) else {
            // On another tab a video stays only while its page is quiet
            // (`may_stay_hidden`), and is sent its Pause once.
            let kept = keep
                && self
                    .player
                    .as_ref()
                    .is_some_and(|player| player.may_stay_hidden(self.kept));
            if let Some(player) = &mut self.player {
                if !(kept && self.kept) {
                    let _ = player.command(PlaybackCommand::Pause);
                }
                player.set_visible(false);
            }
            self.kept = kept;
            if !allowed && !kept {
                self.stop();
            }
            return;
        };
        self.kept = false;
        let provider = match target.video.provider {
            competitors::Provider::Twitch => Provider::Twitch,
            competitors::Provider::Youtube => Provider::Youtube,
        };
        if !sessions.ready(&provider) {
            // The sign-in store asks for a frame when it has been read.
            return;
        }
        if let Some(result) = take(&mut self.player_work) {
            let requested = self.requested.take();
            match result {
                // Picked another video while this one was on its way: skip it
                // and ask for the one now picked.
                Ok(_)
                    if requested
                        .as_ref()
                        .is_some_and(|(key, _)| !target.video.is(key)) => {}
                Ok((url, token, preferences)) => {
                    let reused = self.player.as_mut().is_some_and(|player| {
                        player.can_reuse_for_url(&url)
                            && player.load_replay(ctx, &url, &token).is_ok()
                    });
                    if !reused {
                        let _replaced = self.player.take().map(StreamPlayer::standby);
                        match StreamPlayer::new_with_sessions(
                            frame,
                            ctx,
                            &url,
                            &token,
                            rect,
                            ctx.pixels_per_point(),
                            Some(preferences),
                            sessions.clone(),
                        ) {
                            Ok(mut player) => {
                                player.follow_sound(crate::stream_sound::shared());
                                self.player = Some(player);
                            }
                            Err(error) => self.player_error = Some(error),
                        }
                    }
                    self.loaded = self.player.as_ref().map(|_| target.video.key());
                    // Picked another moment of the same video while it loaded.
                    let (seconds, autoplay) = (target.seconds, target.autoplay);
                    self.seek = requested
                        .filter(|(_, asked)| (asked - seconds).abs() > 0.5)
                        .map(|_| {
                            if autoplay {
                                PlaybackCommand::Seek(seconds)
                            } else {
                                PlaybackCommand::SeekPaused(seconds)
                            }
                        });
                }
                Err(error) => {
                    self.player_error = Some(error.message);
                    self.loaded = None;
                }
            }
        } else if !self
            .loaded
            .as_deref()
            .is_some_and(|key| target.video.is(key))
            && self.player_work.is_none()
            && self.player_error.is_none()
        {
            let (video, seconds, autoplay) =
                (target.video.clone(), target.seconds, target.autoplay);
            self.requested = Some((video.key(), seconds));
            self.player_work = Some(spawn(ctx, move |access| {
                let url = competitors::player_url(access, &video, seconds, autoplay)?;
                // Read the remembered sound here, off the GUI thread.
                let _ = crate::stream_sound::shared();
                Ok((url, access.clone(), Preferences::load()))
            }));
        }
        if let Some(player) = &mut self.player {
            if let Err(error) = player.set_bounds(rect, ctx.pixels_per_point()) {
                self.player_error = Some(error);
            }
            player.set_visible(self.loaded.is_some());
            // A new video takes its seek once it can play.
            if player.playback_state().ready {
                if let Some(command) = self.seek.take() {
                    if let Err(error) = player.command(command) {
                        self.player_error = Some(error);
                    }
                }
            } else if self.seek.is_some() {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
            player.update_overlays(ctx);
        }
    }

    pub fn draw(&mut self, ui: &mut egui::Ui) {
        self.rect = None;
        let Some(overview) = self.overview.clone() else {
            let message = self.notice.clone().unwrap_or_else(|| "Loading…".into());
            ui.label(RichText::new(message).color(MUTED));
            return;
        };
        self.draw_filters(ui, &overview);
        ui.add_space(10.0);
        if self.setup_open {
            self.draw_setup(ui);
            return;
        }
        if let Some(notice) = &self.notice {
            ui.label(RichText::new(notice).small().color(MUTED));
        }
        if self
            .pulls
            .as_ref()
            .is_none_or(|(key, _, _)| !self.is_open(key))
        {
            ui.label(RichText::new("Loading pulls…").color(MUTED));
            return;
        }
        let empty = self
            .pulls
            .as_ref()
            .is_some_and(|(_, pulls, _)| pulls.bosses.iter().all(|boss| boss.pulls.is_empty()));
        if empty {
            self.draw_empty(ui, &overview);
            return;
        }
        let height = ui.available_height().max(360.0);
        ui.horizontal_top(|ui| {
            let left = (ui.available_width() - RAIL_WIDTH - 16.0).max(320.0);
            ui.allocate_ui_with_layout(
                egui::vec2(left, height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(left);
                    self.draw_video(ui, height);
                },
            );
            ui.add_space(8.0);
            ui.allocate_ui_with_layout(
                egui::vec2(RAIL_WIDTH, height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(RAIL_WIDTH);
                    self.draw_rail(ui);
                },
            );
        });
    }

    /// When the guild has no pulls in this raid and difficulty: say so, and
    /// offer the other difficulty and the raid before this one.
    fn draw_empty(&mut self, ui: &mut egui::Ui, overview: &Overview) {
        let guild = overview
            .guilds
            .iter()
            .find(|guild| self.guild.as_ref() == Some(&guild.id))
            .map_or("This guild", |guild| guild.name.as_str());
        let at = overview
            .tiers
            .iter()
            .position(|tier| Some(&tier.slug) == self.tier.as_ref());
        let tier = at.map_or("this raid", |at| overview.tiers[at].name.as_str());
        let (difficulty, other, other_name) = if self.difficulty == MYTHIC {
            ("Mythic", HEROIC, "Heroic")
        } else {
            ("Heroic", MYTHIC, "Mythic")
        };
        let older = at.and_then(|at| overview.tiers.get(at + 1));
        let width = ui.available_width();
        ui.add_space(60.0);
        ui.vertical_centered(|ui| {
            ui.set_max_width(width.min(560.0));
            egui::Frame::new()
                .fill(PANEL)
                .stroke(egui::Stroke::new(1.0_f32, Color32::from_rgb(47, 52, 61)))
                .corner_radius(8.0)
                .inner_margin(egui::Margin::symmetric(28, 24))
                .show(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "{guild} hasn't pulled a {difficulty} boss in {tier} yet"
                            ))
                            .size(17.0)
                            .strong()
                            .color(TEXT),
                        );
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(
                                "New pulls appear here by themselves, a few minutes after Raider.IO logs them.",
                            )
                            .color(MUTED),
                        );
                        ui.add_space(14.0);
                        ui.horizontal(|ui| {
                            let buttons = if older.is_some() { 2.0 } else { 1.0 };
                            let used = buttons * 200.0 + (buttons - 1.0) * 8.0;
                            ui.add_space(((ui.available_width() - used) / 2.0).max(0.0));
                            if ui
                                .add_sized(
                                    egui::vec2(200.0, 32.0),
                                    egui::Button::new(format!("See {other_name}")),
                                )
                                .clicked()
                            {
                                self.difficulty = other;
                                self.boss = None;
                            }
                            if let Some(older) = older {
                                if ui
                                    .add_sized(
                                        egui::vec2(200.0, 32.0),
                                        egui::Button::new(
                                            RichText::new(format!("See {}", older.name)),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(&older.name)
                                    .clicked()
                                {
                                    self.tier = Some(older.slug.clone());
                                    self.boss = None;
                                }
                            }
                        });
                    });
                });
        });
    }

    fn draw_filters(&mut self, ui: &mut egui::Ui, overview: &Overview) {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().interact_size.y = 32.0;
            let current = overview
                .tiers
                .iter()
                .find(|tier| Some(&tier.slug) == self.tier.as_ref())
                .map_or("Tier", |tier| tier.name.as_str());
            dropdown(ui, "competitor-tier", RichText::new(current), 220.0, |ui| {
                for tier in &overview.tiers {
                    if ui
                        .selectable_label(Some(&tier.slug) == self.tier.as_ref(), &tier.name)
                        .clicked()
                    {
                        self.tier = Some(tier.slug.clone());
                        self.boss = None;
                    }
                }
            });
            ui.add_space(8.0);
            for (difficulty, label) in [(HEROIC, "Heroic"), (MYTHIC, "Mythic")] {
                if crate::stream_widgets::tab(ui, label, self.difficulty == difficulty, 72.0)
                    .clicked()
                {
                    self.difficulty = difficulty;
                    self.boss = None;
                }
            }
            ui.add_space(8.0);
            divider(ui, 24.0);
            ui.add_space(8.0);
            for guild in &overview.guilds {
                if crate::stream_widgets::tab(
                    ui,
                    &guild.name,
                    self.guild.as_ref() == Some(&guild.id),
                    84.0,
                )
                .clicked()
                {
                    self.guild = Some(guild.id.clone());
                    self.boss = None;
                }
            }
            ui.add_space(8.0);
            divider(ui, 24.0);
            ui.add_space(8.0);
            self.draw_stream_picker(ui);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if overview.can_edit
                    && crate::stream_widgets::tab(ui, "Setup", self.setup_open, 72.0).clicked()
                {
                    self.setup_open = !self.setup_open;
                    self.setup = None;
                    self.setup_error = None;
                    self.setup_work = None;
                    self.guild_link.clear();
                }
                ui.add_space(8.0);
                ui.hyperlink_to(RichText::new("Raider.IO").small(), "https://raider.io");
                ui.label(RichText::new("Pulls from").small().color(MUTED));
            });
        });
    }

    /// The role officers gave a stream, for its icon.
    #[cfg(test)]
    fn stream_role(&self, name: &str) -> Option<StreamRole> {
        self.pulls
            .as_ref()
            .and_then(|(_, pulls, _)| pulls.povs.iter().find(|(pov, _)| pov == name))
            .and_then(|(_, role)| *role)
    }

    /// The stream picker's names, in its order.
    #[cfg(test)]
    fn streams(&self) -> Vec<String> {
        self.pulls
            .iter()
            .flat_map(|(_, loaded, _)| &loaded.streams)
            .map(|(name, _)| name.clone())
            .collect()
    }

    fn draw_stream_picker(&mut self, ui: &mut egui::Ui) {
        let loaded = self.loaded();
        let streams = loaded
            .as_ref()
            .map_or(&[][..], |loaded| loaded.streams.as_slice());
        // The stream picked last if this tier has it, else the first one.
        let current = self
            .pov
            .as_ref()
            .and_then(|pov| streams.iter().find(|(name, _)| name == pov))
            .or_else(|| streams.first());
        let Some((current, role)) = current else {
            ui.add_enabled(
                false,
                egui::Button::new("No videos").min_size(egui::vec2(160.0, 0.0)),
            );
            return;
        };
        let mut picked = None;
        let button = ui.add(
            with_role_icon(ui, *role, RichText::new(current))
                .right_text(RichText::new("⏷").small())
                .min_size(egui::vec2(160.0, ui.spacing().interact_size.y)),
        );
        egui::Popup::menu(&button)
            .id(egui::Id::new("competitor-pov"))
            .width(button.rect.width())
            .close_behavior(egui::PopupCloseBehavior::CloseOnClick)
            .show(|ui| {
                ui.set_min_width(button.rect.width());
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                // A whole roster of streams scrolls instead of running off the window.
                egui::ScrollArea::vertical()
                    .max_height(420.0)
                    .show(ui, |ui| {
                        for (name, role) in streams {
                            let item = with_role_icon(ui, *role, RichText::new(name))
                                .selected(name == current)
                                .frame_when_inactive(false)
                                .min_size(egui::vec2(ui.available_width(), 0.0));
                            if ui.add(item).clicked() {
                                picked = Some(name.clone());
                            }
                        }
                    });
            });
        let Some(pov) = picked.filter(|pov| pov != current) else {
            return;
        };
        // The new stream opens at the same moment of the fight.
        let at = self.fight_ms().unwrap_or(0);
        self.pov = Some(pov);
        self.player_error = None;
        if let Some((_, pull)) = loaded
            .as_ref()
            .and_then(|loaded| loaded.pull(self.boss, self.pull))
        {
            self.seek_to(pull, at, true);
        }
    }

    fn draw_video(&mut self, ui: &mut egui::Ui, height: f32) {
        let width = ui.available_width();
        let video_height = (width * 9.0 / 16.0).min(height - 260.0).max(200.0);
        let (rect, _) =
            ui.allocate_exact_size(egui::vec2(width, video_height), egui::Sense::hover());
        ui.painter()
            .rect_filled(rect, 5.0, Color32::from_rgb(10, 12, 16));
        let loaded = self.loaded();
        let selected = loaded
            .as_ref()
            .and_then(|loaded| loaded.pull(self.boss, self.pull));
        let message = match &selected {
            None => Some("Pick a pull"),
            Some((_, pull)) if pull.videos.is_empty() => Some("No video for this pull"),
            Some(_) => self
                .player_error
                .as_deref()
                .or_else(|| self.loaded.is_none().then_some("Loading video…")),
        };
        if let Some(message) = message {
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                message,
                egui::FontId::proportional(15.0),
                MUTED,
            );
        }
        if selected
            .as_ref()
            .is_some_and(|(_, pull)| !pull.videos.is_empty())
        {
            self.rect = Some(rect);
        }
        let Some((index, pull)) = selected else {
            return;
        };
        let boss_name = loaded
            .as_ref()
            .and_then(|loaded| loaded.boss(self.boss))
            .map_or("", |(_, boss)| boss.name.as_str());
        let show = self.show();
        if !pull.videos.is_empty() {
            ui.add_space(6.0);
            self.draw_scrub(ui, pull);
        }
        ui.add_space(8.0);
        let mut bookmark = false;
        let length_ms = (pull.end_ms - pull.start_ms).max(1000);
        egui::Frame::new()
            .fill(Color32::from_rgb(29, 32, 38))
            .corner_radius(5.0)
            .inner_margin(egui::Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                control_row(ui, CONTROL_ROW, |ui| {
                    ui.label(
                        RichText::new(format!("{boss_name} · Pull {}", index + 1))
                            .strong()
                            .color(TEXT),
                    );
                    if show.progress || pull.kill {
                        ui.label(
                            RichText::new(pull.progress())
                                .strong()
                                .color(pull_color(pull)),
                        );
                    }
                    if show.duration {
                        ui.label(RichText::new(clock(pull.duration_seconds())).color(TEXT));
                    }
                    if let Some(deaths) = pull.deaths.filter(|_| show.deaths) {
                        ui.label(RichText::new(format!("{deaths} deaths")).color(TEXT));
                    }
                    if show.time {
                        ui.label(RichText::new(when(pull.start_ms)).color(MUTED));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let (next, previous) = (self.step(index, 1), self.step(index, -1));
                        bookmark = ui
                            .add_enabled(
                                !pull.videos.is_empty() && self.bookmarks.ready(),
                                egui::Button::new(
                                    RichText::new(format!(
                                        "Bookmark at {}",
                                        clock(self.fight_ms().unwrap_or(0).min(length_ms) / 1000)
                                    ))
                                    .color(TEXT),
                                )
                                .stroke(egui::Stroke::new(1.0_f32, crate::bookmarks_ui::MARK)),
                            )
                            .on_hover_text("Save this moment of this stream")
                            .clicked();
                        ui.add_space(8.0);
                        if ui
                            .add_enabled(next.is_some(), egui::Button::new("Next"))
                            .clicked()
                        {
                            self.select(next.unwrap_or(index), true);
                        }
                        if ui
                            .add_enabled(previous.is_some(), egui::Button::new("Previous"))
                            .clicked()
                        {
                            self.select(previous.unwrap_or(index), true);
                        }
                    });
                });
            });
        if bookmark {
            self.add_bookmark(index, pull, boss_name);
        }
        self.draw_bookmark_strip(ui);
        ui.add_space(8.0);
        self.draw_notes(ui, pull);
    }

    /// A seek bar over this pull alone, from its start to its end, with the
    /// boss's notes marked on it.
    fn draw_scrub(&mut self, ui: &mut egui::Ui, pull: &Pull) {
        let length_ms = (pull.end_ms - pull.start_ms).max(1000);
        let playing = self.fight_ms();
        let running = self
            .player
            .as_ref()
            .is_some_and(|player| player.playback_state().playing);
        if running {
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }
        // The video stops where the pull ends; pressing play again plays on.
        match playing {
            Some(at) if at >= length_ms => {
                if running && self.ended != Some(pull.id) && self.scrub_ms.is_none() {
                    self.ended = Some(pull.id);
                    self.seek_to(pull, length_ms, false);
                }
            }
            Some(_) if self.ended == Some(pull.id) => self.ended = None,
            _ => {}
        }
        let notes: Vec<i64> = self
            .notes
            .as_ref()
            .map(|(_, notes, _)| notes.notes.iter().map(|note| note.at_ms).collect())
            .unwrap_or_default();
        let font = egui::FontId::proportional(12.5);
        let officer = self
            .notes
            .as_ref()
            .is_some_and(|(_, notes, _)| notes.can_edit);
        let mut seek = None;
        let mut synced = None;
        let marks: Vec<(u64, i64)> = self
            .bookmarks
            .read(|book| {
                book.bookmarks
                    .iter()
                    .filter(|bookmark| self.on_open_pull(bookmark))
                    .map(|bookmark| (bookmark.id, bookmark.at_ms))
                    .collect()
            })
            .unwrap_or_default();
        control_row(ui, SCRUB_ROW, |ui| {
            let now = self.scrub_ms.or(playing).unwrap_or(0).max(0);
            let shown = now.min(length_ms);
            // The clock stops at the pull's end, with the knob.
            ui.add_sized(
                egui::vec2(44.0, SCRUB_ROW),
                egui::Label::new(
                    RichText::new(clock(shown / 1000))
                        .font(font.clone())
                        .color(TEXT),
                ),
            );
            let reserve = if officer { 52.0 + SYNC_WIDTH } else { 52.0 };
            let width = (ui.available_width() - reserve).max(40.0);
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(width, SCRUB_ROW), egui::Sense::click_and_drag());
            // The knob's radius stays inside the bar at either end.
            let track = egui::Rect::from_center_size(
                rect.center(),
                egui::vec2((rect.width() - 2.0 * KNOB).max(1.0), 6.0),
            );
            let at = |ms: i64| track.left() + track.width() * (ms as f32 / length_ms as f32);
            let painter = ui.painter_at(rect.expand(2.0));
            painter.rect_filled(track, 3.0, BAR);
            let done = egui::Rect::from_min_max(track.min, egui::pos2(at(shown), track.max.y));
            painter.rect_filled(done, 3.0, ACCENT.gamma_multiply(0.7));
            for note in notes.iter().filter(|note| **note <= length_ms) {
                painter.vline(
                    at(*note),
                    egui::Rangef::new(track.top() - 5.0, track.bottom() + 5.0),
                    egui::Stroke::new(2.0_f32, LATE),
                );
            }
            // The member's bookmarks on this pull. The one whose form is open
            // shows where the form's time is and can be dragged.
            let mut handle = None;
            for (id, saved_ms) in &marks {
                let editing = self.bookmark_edit.as_ref().filter(|form| form.id == *id);
                let ms = editing
                    .and_then(|form| form.at_ms())
                    .unwrap_or(*saved_ms)
                    .clamp(0, length_ms);
                let x = at(ms);
                let (half, top) = if editing.is_some() {
                    (5.0, 9.0)
                } else {
                    (3.5, 7.0)
                };
                let tip = egui::pos2(x, track.top() - 1.0);
                painter.add(egui::Shape::convex_polygon(
                    vec![
                        egui::pos2(x - half, tip.y - top),
                        egui::pos2(x + half, tip.y - top),
                        tip,
                    ],
                    crate::bookmarks_ui::MARK,
                    if editing.is_some() {
                        egui::Stroke::new(1.0_f32, TEXT)
                    } else {
                        egui::Stroke::NONE
                    },
                ));
                if editing.is_some() {
                    painter.vline(
                        x,
                        egui::Rangef::new(track.top() - 1.0, track.bottom() + 4.0),
                        egui::Stroke::new(2.0_f32, crate::bookmarks_ui::MARK),
                    );
                    handle = Some(x);
                }
            }
            painter.circle_filled(egui::pos2(at(shown), track.center().y), KNOB, TEXT);
            let pointer = |pos: egui::Pos2| {
                (((pos.x - track.left()) / track.width()).clamp(0.0, 1.0) * length_ms as f32) as i64
            };
            if response.drag_started() {
                // Where the mouse went down, not where it had got to by the
                // time the move counted as a drag.
                let pressed = ui
                    .input(|input| input.pointer.press_origin())
                    .or(response.interact_pointer_pos());
                self.mark_drag = handle
                    .zip(pressed)
                    .is_some_and(|(x, pos)| (pos.x - x).abs() <= MARK_GRAB);
            }
            if self.mark_drag {
                if let (Some(pos), Some(form)) =
                    (response.interact_pointer_pos(), self.bookmark_edit.as_mut())
                {
                    form.set_ms(pointer(pos));
                }
                if response.drag_stopped() {
                    self.mark_drag = false;
                    // The video shows the moment the mark was dropped on.
                    seek = self.bookmark_edit.as_ref().and_then(|form| form.at_ms());
                }
            } else {
                if response.dragged() {
                    if let Some(pos) = response.interact_pointer_pos() {
                        self.scrub_ms = Some(pointer(pos));
                    }
                }
                if response.drag_stopped() || response.clicked() {
                    seek = response
                        .interact_pointer_pos()
                        .map(pointer)
                        .or(self.scrub_ms);
                    self.scrub_ms = None;
                }
            }
            if let Some(pos) = response.hover_pos() {
                response.clone().on_hover_text(clock(pointer(pos) / 1000));
            }
            ui.add_sized(
                egui::vec2(44.0, SCRUB_ROW),
                egui::Label::new(
                    RichText::new(clock(length_ms / 1000))
                        .font(font.clone())
                        .color(MUTED),
                ),
            );
            if officer {
                // Officers type how far this pull's video is off, in seconds.
                ui.add_space(8.0);
                divider(ui, 16.0);
                ui.add_space(8.0);
                ui.label(RichText::new("Video sync").font(font.clone()).color(MUTED));
                let editing = self
                    .sync_edit
                    .as_ref()
                    .is_some_and(|(id, _)| *id == pull.id);
                if !editing {
                    self.sync_edit = None;
                }
                let current = format_sync(self.sync_ms(pull));
                let mut text = self
                    .sync_edit
                    .as_ref()
                    .map_or_else(|| current.clone(), |(_, text)| text.clone());
                let response = ui.add(
                    egui::TextEdit::singleline(&mut text)
                        .id_salt(("competitor-sync", pull.id))
                        .desired_width(52.0)
                        .horizontal_align(egui::Align::Center)
                        .font(font.clone())
                        .text_color(if current == "0" { TEXT } else { LATE }),
                );
                ui.label(RichText::new("s").font(font).color(MUTED));
                if response.has_focus() || response.changed() {
                    self.sync_edit = Some((pull.id, text.clone()));
                }
                if response.lost_focus() {
                    synced = parse_sync(&text);
                    self.sync_edit = None;
                }
                response.on_hover_text("Seconds this pull's video is off, like 2.5 or -1");
            }
        });
        if let Some(ms) = seek {
            self.seek_to(pull, ms, true);
        }
        if let Some(offset) = synced {
            self.set_sync(pull, offset);
        }
    }

    fn draw_notes(&mut self, ui: &mut egui::Ui, pull: &Pull) {
        let Some((_, notes, _)) = self
            .notes
            .as_ref()
            .filter(|(key, _, _)| Some(key) == self.notes_key().as_ref())
        else {
            return;
        };
        // Shared, so the notes are read while this view changes.
        let notes = Rc::clone(notes);
        let saving = self
            .notes_work
            .as_ref()
            .is_some_and(|(_, _, saving)| *saving)
            || self.notes_save.is_some();
        egui::Frame::new()
            .fill(Color32::from_rgb(29, 32, 38))
            .corner_radius(5.0)
            .inner_margin(egui::Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("NOTES").small().strong().color(MUTED));
                if notes.can_edit {
                    control_row(ui, CONTROL_ROW, |ui| {
                        ui.add(
                            crate::stream_widgets::field(
                                ui,
                                egui::TextEdit::singleline(&mut self.note_time),
                            )
                            .hint_text("1:20")
                            .desired_width(52.0),
                        );
                        if ui
                            .add_enabled(self.fight_ms().is_some(), egui::Button::new("Now"))
                            .clicked()
                        {
                            if let Some(ms) = self.fight_ms() {
                                self.note_time = clock(ms / 1000);
                            }
                        }
                        let add = ui.add_enabled(!saving, egui::Button::new("Add note"));
                        ui.add(
                            crate::stream_widgets::field(
                                ui,
                                egui::TextEdit::singleline(&mut self.note_text),
                            )
                            .hint_text("Note")
                            .char_limit(boss_timeline::MAX_NOTE_TEXT)
                            .desired_width(f32::INFINITY),
                        );
                        if add.clicked() {
                            let added = boss_timeline::parse_clock(&self.note_time)
                                .ok_or_else(|| "Enter a time like 1:20.".to_string())
                                .and_then(|at_ms| notes.with_note(at_ms, &self.note_text));
                            match added {
                                Ok(next) => {
                                    self.store_notes(next);
                                    self.note_text.clear();
                                }
                                Err(error) => self.notes_error = Some(error),
                            }
                        }
                    });
                }
                if let Some(error) = &self.notes_error {
                    ui.label(RichText::new(error).small().color(ERROR));
                }
                let mut seek = None;
                let mut remove = None;
                egui::ScrollArea::vertical()
                    .id_salt(("competitor-notes", notes.encounter, notes.difficulty))
                    .max_height(ui.available_height().max(60.0))
                    .show(ui, |ui| {
                        for (index, note) in notes.notes.iter().enumerate() {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new(clock(note.at_ms / 1000)).small().color(MUTED),
                                );
                                if notes.can_edit
                                    && ui
                                        .add_enabled(!saving, egui::Button::new("Remove").small())
                                        .clicked()
                                {
                                    remove = Some(index);
                                }
                                if ui
                                    .add(egui::Label::new(&note.text).sense(egui::Sense::click()))
                                    .clicked()
                                {
                                    seek = Some(note.at_ms);
                                }
                            });
                        }
                    });
                if let Some(index) = remove {
                    self.store_notes(notes.without(index));
                }
                if let Some(at_ms) = seek {
                    self.player_error = None;
                    self.seek_to(pull, at_ms, true);
                }
            });
    }

    fn store_notes(&mut self, next: BossNotes) {
        if let Some((_, notes, _)) = &mut self.notes {
            *notes = Rc::new(next.clone());
        }
        self.notes_save = Some(next);
        self.notes_error = None;
    }

    fn draw_setup(&mut self, ui: &mut egui::Ui) {
        let saving = self.setup_work.as_ref().is_some_and(|(_, saving)| *saving);
        if self.setup.is_none() {
            match self.setup_error.clone() {
                Some(error) => {
                    ui.label(RichText::new(error).color(ERROR));
                    if ui.button("Try again").clicked() {
                        self.setup_error = None;
                    }
                }
                None => {
                    ui.label(RichText::new("Loading…").color(MUTED));
                }
            }
            return;
        }
        let ctx = ui.ctx().clone();
        let mut asks: Vec<competitors::Lookup> = Vec::new();
        let (mut save, mut discard, mut close, mut reload) = (false, false, false, false);
        let unsaved = self.setup != self.setup_saved;
        let problem = self.setup.as_ref().and_then(|setup| setup.problem());

        // Title row: what this is, then Save, Discard and Close.
        control_row(ui, 34.0, |ui| {
            ui.label(
                RichText::new("RWF Guilds setup")
                    .size(18.0)
                    .strong()
                    .color(TEXT),
            );
            ui.add_space(8.0);
            ui.label(
                RichText::new("Officers only. Changes reach everyone right away.").color(MUTED),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                close = ui
                    .add_enabled(!saving, egui::Button::new("Close"))
                    .clicked();
                discard = ui
                    .add_enabled(!saving && unsaved, egui::Button::new("Discard"))
                    .clicked();
                let label = RichText::new(if saving { "Saving…" } else { "Save" }).strong();
                save = ui
                    .add_enabled(
                        !saving && unsaved && problem.is_none(),
                        egui::Button::new(label).fill(ACCENT),
                    )
                    .clicked();
                if problem.is_none() && self.setup_error.is_some() && !saving {
                    // A save the server refused, most often because another
                    // officer saved first: saving again can't work until the
                    // setup is read again.
                    reload = ui
                        .button("Reload")
                        .on_hover_text("Read the setup again. Your unsaved changes are dropped.")
                        .clicked();
                }
                if let Some(message) = problem.as_deref().or(self.setup_error.as_deref()) {
                    ui.label(RichText::new(message).color(ERROR));
                } else if unsaved {
                    ui.label(RichText::new("Unsaved changes").color(LATE));
                }
            });
        });
        ui.add_space(10.0);

        let height = ui.available_height();
        // Nothing typed while a save is on its way would be part of it.
        ui.add_enabled_ui(!saving, |ui| {
            ui.horizontal_top(|ui| {
                // Left: the guilds we follow, each with a show switch.
                ui.allocate_ui_with_layout(
                    egui::vec2(280.0, height),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(280.0);
                        ui.label(
                            RichText::new("GUILDS WE FOLLOW")
                                .small()
                                .strong()
                                .color(MUTED),
                        );
                        ui.add_space(4.0);
                        let setup = self.setup.as_mut().expect("setup is loaded");
                        let mut pick = None;
                        for (index, guild) in setup.guilds.iter_mut().enumerate() {
                            let on = index == self.setup_pick;
                            let streams = guild.povs.len();
                            let place = format!(
                                "{} · {} · {streams} stream{}",
                                guild.region.to_uppercase(),
                                guild.realm,
                                if streams == 1 { "" } else { "s" }
                            );
                            let response = egui::Frame::new()
                                .fill(if on { SELECTED } else { PANEL })
                                .stroke(egui::Stroke::new(
                                    1.0_f32,
                                    if on { ACCENT } else { Color32::TRANSPARENT },
                                ))
                                .corner_radius(6.0)
                                .inner_margin(egui::Margin::symmetric(12, 8))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        ui.vertical(|ui| {
                                            let name = if guild.name.trim().is_empty() {
                                                "New guild"
                                            } else {
                                                guild.name.as_str()
                                            };
                                            ui.label(RichText::new(name).strong().color(TEXT));
                                            ui.label(RichText::new(place).small().color(MUTED));
                                        });
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                toggle(ui, &mut guild.visible)
                                                    .on_hover_text("Show this guild to raiders");
                                            },
                                        );
                                    });
                                })
                                .response
                                .interact(egui::Sense::click());
                            if response.clicked() {
                                pick = Some(index);
                            }
                            ui.add_space(4.0);
                        }
                        ui.label(
                            RichText::new(
                                "The switch hides a guild from raiders without deleting it.",
                            )
                            .small()
                            .color(MUTED),
                        );
                        ui.add_space(6.0);
                        if setup.guilds.len() < 32
                            && ui
                                .add_sized(
                                    egui::vec2(280.0, 30.0),
                                    egui::Button::new("+ Add a guild"),
                                )
                                .clicked()
                        {
                            setup.add_guild();
                            pick = Some(setup.guilds.len() - 1);
                        }
                        if let Some(index) = pick {
                            self.setup_pick = index;
                            self.guild_link.clear();
                        }
                    },
                );
                ui.add_space(18.0);

                // Right: the picked guild, step by step, then the shared settings.
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), height),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("competitor-setup")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                // Room for the scroll bar, so card edges stay in view.
                                ui.set_max_width(ui.available_width() - 14.0);
                                // Each guild's fields are its own: a field of
                                // one guild never takes over what was typed or
                                // undone in the same place of another.
                                let own = (
                                    self.setup
                                        .as_ref()
                                        .and_then(|setup| setup.guilds.get(self.setup_pick))
                                        .map(|guild| guild.id.clone()),
                                    self.setup_generation,
                                );
                                ui.push_id(own, |ui| self.draw_setup_guild(ui, &mut asks));
                                ui.add_space(12.0);
                                self.draw_setup_shared(ui);
                            });
                    },
                );
            })
        });

        for lookup in asks {
            self.ask(lookup, true);
        }
        if reload {
            self.setup = None;
            self.setup_saved = None;
            self.setup_error = None;
            self.guild_link.clear();
        }
        if save {
            let next = self.setup.clone().expect("setup is loaded");
            self.setup_error = None;
            self.setup_work = Some((
                spawn(&ctx, move |access| competitors::save_setup(access, &next)),
                true,
            ));
        }
        if discard {
            self.setup = self.setup_saved.clone();
            self.setup_error = None;
            self.guild_link.clear();
            self.setup_generation += 1;
        }
        if close {
            self.setup_open = false;
            self.setup = None;
            self.setup_saved = None;
            self.setup_error = None;
            self.guild_link.clear();
        }
    }

    /// Steps 1 and 2 for the picked guild.
    fn draw_setup_guild(&mut self, ui: &mut egui::Ui, asks: &mut Vec<competitors::Lookup>) {
        let checks = &self.checks;
        let Some(setup) = self.setup.as_mut() else {
            return;
        };
        if self.setup_pick >= setup.guilds.len() {
            self.setup_pick = 0;
        }
        let Some(guild) = setup.guilds.get_mut(self.setup_pick) else {
            ui.label(RichText::new("Add a guild to follow its progress pulls.").color(MUTED));
            return;
        };
        let mut remove_guild = false;
        let mut rows_moved = false;
        let guild_lookup =
            (!guild.realm.trim().is_empty() && !guild.guild.trim().is_empty()).then(|| {
                competitors::Lookup::Guild {
                    region: guild.region.clone(),
                    realm: competitors::realm_slug(&guild.realm),
                    guild: guild.guild.trim().to_owned(),
                }
            });

        setup_card(ui, |ui| {
            step(ui, 1, "Which guild is it?");
            ui.label(RichText::new("Paste the guild's Raider.IO link").color(TEXT_SOFT));
            control_row(ui, CONTROL_ROW, |ui| {
                let link = ui.add(
                    field(ui, egui::TextEdit::singleline(&mut self.guild_link))
                        .hint_text("https://raider.io/guilds/us/illidan/Liquid")
                        .desired_width(ui.available_width() - 220.0),
                );
                if link.changed() {
                    if let Some((region, realm, name)) =
                        competitors::raiderio_guild(&self.guild_link)
                    {
                        guild.region = region.clone();
                        guild.realm = realm.clone();
                        guild.guild = name.clone();
                        if guild.name.trim().is_empty() {
                            guild.name = name.clone();
                        }
                        asks.push(competitors::Lookup::Guild {
                            region,
                            realm,
                            guild: name,
                        });
                    }
                }
                if let Some(lookup) = &guild_lookup {
                    found_label(ui, checks.get(lookup), "Not found on Raider.IO");
                }
            });
            ui.label(
                RichText::new(
                    "Brick fills in the rest. Pulls come from Raider.IO by themselves, a few minutes after each pull.",
                )
                .small()
                .color(MUTED),
            );
            ui.add_space(6.0);
            let mut changed = false;
            ui.horizontal_top(|ui| {
                ui.spacing_mut().interact_size.y = field_height(ui);
                labelled(ui, "Name raiders see", 200.0, |ui| {
                    ui.add(
                        field(ui, egui::TextEdit::singleline(&mut guild.name))
                            .desired_width(200.0)
                            .char_limit(40),
                    );
                });
                labelled(ui, "Region", 80.0, |ui| {
                    let region = RichText::new(guild.region.to_uppercase());
                    dropdown(ui, "competitor-region", region, 80.0, |ui| {
                        for region in competitors::REGIONS {
                            if ui
                                .selectable_value(
                                    &mut guild.region,
                                    region.to_string(),
                                    region.to_uppercase(),
                                )
                                .clicked()
                            {
                                changed = true;
                            }
                        }
                    });
                });
                labelled(ui, "Realm", 180.0, |ui| {
                    changed |= ui
                        .add(
                            field(ui, egui::TextEdit::singleline(&mut guild.realm))
                                .desired_width(180.0)
                                .char_limit(64),
                        )
                        .lost_focus();
                });
                labelled(ui, "Guild name on Raider.IO", 200.0, |ui| {
                    changed |= ui
                        .add(
                            field(ui, egui::TextEdit::singleline(&mut guild.guild))
                                .desired_width(200.0)
                                .char_limit(40),
                        )
                        .lost_focus();
                });
            });
            if changed {
                if let Some(lookup) = (!guild.realm.trim().is_empty()
                    && !guild.guild.trim().is_empty())
                .then(|| competitors::Lookup::Guild {
                    region: guild.region.clone(),
                    realm: competitors::realm_slug(&guild.realm),
                    guild: guild.guild.trim().to_owned(),
                }) {
                    asks.push(lookup);
                }
            }
        });
        ui.add_space(12.0);

        setup_card(ui, |ui| {
            step(ui, 2, "Where do they stream?");
            ui.label(
                RichText::new(
                    "Brick lines up each pull with the stream's saved videos by time. Add YouTube if the guild keeps its streams there: Twitch deletes past broadcasts after about 60 days.",
                )
                .small()
                .color(MUTED),
            );
            ui.add_space(4.0);
            let mut remove_pov = None;
            let pick = self.setup_pick;
            for (number, pov) in guild.povs.iter_mut().enumerate() {
                egui::Frame::new()
                    .fill(Color32::from_rgb(21, 23, 28))
                    .stroke(egui::Stroke::new(1.0_f32, Color32::from_rgb(47, 52, 61)))
                    .corner_radius(6.0)
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().interact_size.y = field_height(ui);
                            // Room for the "✓ found" line under the links in
                            // every row, so rows keep one height with or
                            // without it.
                            let gap = ui.spacing().item_spacing.y;
                            ui.set_min_height(
                                ui.text_style_height(&egui::TextStyle::Small)
                                    + gap
                                    + field_height(ui)
                                    + gap
                                    + ui.text_style_height(&egui::TextStyle::Body),
                            );
                            labelled(ui, "Role", 110.0, |ui| {
                                role_dropdown(
                                    ui,
                                    ("competitor-pov-role", pick, number),
                                    &mut pov.role,
                                );
                            });
                            labelled(ui, "Stream name", 150.0, |ui| {
                                ui.add(
                                    field(ui, egui::TextEdit::singleline(&mut pov.name))
                                        .hint_text("Guild stream")
                                        .desired_width(150.0)
                                        .char_limit(40),
                                );
                            });
                            let wide = ((ui.available_width() - 110.0) / 2.0).max(160.0);
                            labelled(ui, "Twitch channel link", wide, |ui| {
                                let edit = ui.add(
                                    field(ui, egui::TextEdit::singleline(&mut pov.twitch))
                                        .hint_text("twitch.tv/teamliquid")
                                        .desired_width(wide),
                                );
                                // Tidied and checked whenever the field
                                // is not being typed in, however focus left
                                // it: Tab, a click on Save, a row removed.
                                if !pov.twitch.trim().is_empty() && !edit.has_focus() {
                                    let tidy = competitors::twitch_from(&pov.twitch);
                                    if tidy != pov.twitch {
                                        pov.twitch = tidy;
                                    }
                                    let lookup = competitors::Lookup::Twitch(pov.twitch.clone());
                                    if edit.lost_focus() || checks.get(&lookup).is_none() {
                                        asks.push(lookup.clone());
                                    }
                                    found_label(ui, checks.get(&lookup), "Not found on Twitch");
                                }
                            });
                            labelled(ui, "YouTube channel link (optional)", wide, |ui| {
                                let edit = ui.add(
                                    field(ui, egui::TextEdit::singleline(&mut pov.youtube))
                                        .hint_text("youtube.com/@TeamLiquidMMO")
                                        .desired_width(wide),
                                );
                                if !pov.youtube.trim().is_empty() && !edit.has_focus() {
                                    let tidy = competitors::youtube_from(&pov.youtube);
                                    if tidy != pov.youtube {
                                        pov.youtube = tidy;
                                    }
                                    let lookup = competitors::Lookup::Youtube(pov.youtube.clone());
                                    // A handle still standing is asked for
                                    // again: its id may be known by now.
                                    if edit.lost_focus()
                                        || checks.get(&lookup).is_none()
                                        || (pov.youtube.starts_with('@')
                                            && matches!(
                                                checks.get(&lookup),
                                                Some(CheckState::Done(Some(_)))
                                            ))
                                    {
                                        asks.push(lookup.clone());
                                    }
                                    found_label(ui, checks.get(&lookup), "Not found on YouTube");
                                }
                            });
                            // An empty label above it, so it sits level with
                            // the fields rather than with their labels.
                            labelled(ui, " ", 80.0, |ui| {
                                if ui.button("Remove").clicked() {
                                    remove_pov = Some(number);
                                }
                            });
                        });
                    });
                ui.add_space(6.0);
            }
            if let Some(number) = remove_pov {
                guild.povs.remove(number);
                rows_moved = true;
            }
            if guild.povs.len() < competitors::MAX_POVS
                && ui
                    .button("+ Add another stream (like a player's own channel)")
                    .clicked()
            {
                guild.povs.push(competitors::Pov::default());
            }
        });
        ui.add_space(8.0);
        let name = if guild.name.trim().is_empty() {
            "this guild".to_string()
        } else {
            guild.name.clone()
        };
        if ui
            .button(RichText::new(format!("Remove {name}")).color(ERROR))
            .clicked()
        {
            remove_guild = true;
        }
        if remove_guild {
            setup.guilds.remove(self.setup_pick);
            self.setup_pick = self.setup_pick.saturating_sub(1);
            self.guild_link.clear();
            rows_moved = true;
        }
        if rows_moved {
            self.setup_generation += 1;
        }
    }

    /// Raids in the list and what raiders see, for every guild.
    fn draw_setup_shared(&mut self, ui: &mut egui::Ui) {
        let Some(setup) = self.setup.as_mut() else {
            return;
        };
        ui.horizontal_top(|ui| {
            let half = (ui.available_width() - 14.0) / 2.0;
            if !setup.tiers.is_empty() {
                ui.allocate_ui_with_layout(egui::vec2(half, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                    setup_card(ui, |ui| {
                        ui.label(RichText::new("Raids in the list").strong().color(TEXT));
                        ui.label(
                            RichText::new(
                                "New raids show up by themselves. Switch off the ones nobody needs.",
                            )
                            .small()
                            .color(MUTED),
                        );
                        ui.horizontal_wrapped(|ui| {
                            for tier in &mut setup.tiers {
                                if chip(ui, &tier.name, !tier.hidden).clicked() {
                                    tier.hidden = !tier.hidden;
                                }
                            }
                        });
                    });
                });
                ui.add_space(14.0);
            }
            ui.allocate_ui_with_layout(egui::vec2(half, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
                setup_card(ui, |ui| {
                    ui.label(RichText::new("What raiders see on each pull").strong().color(TEXT));
                    ui.horizontal_wrapped(|ui| {
                        for (label, on) in setup.show.switches() {
                            if chip(ui, label, *on).clicked() {
                                *on = !*on;
                            }
                        }
                    });
                });
            });
        });
    }

    /// Puts one setup check in line, unless it is there or already ran. What
    /// the officer just typed goes `first`; a saved setup's checks follow.
    fn ask(&mut self, lookup: competitors::Lookup, first: bool) {
        // A handle that was found before is its channel id at once.
        if let (
            competitors::Lookup::Youtube(typed),
            Some(CheckState::Done(Some(competitors::Found { id: Some(id), .. }))),
        ) = (&lookup, self.checks.get(&lookup))
        {
            let (typed, id) = (typed.clone(), id.clone());
            self.keep_channel_id(&typed, &id);
            return;
        }
        if matches!(&lookup, competitors::Lookup::Youtube(id) if id.is_empty())
            || matches!(&lookup, competitors::Lookup::Twitch(login) if login.is_empty())
            || matches!(
                self.checks.get(&lookup),
                Some(CheckState::Waiting(_) | CheckState::Running(..) | CheckState::Done(Some(_)))
            )
            // "Not found" is asked again when the officer types it again:
            // they may have just fixed the channel. The server does the same.
            || (!first && matches!(self.checks.get(&lookup), Some(CheckState::Done(None))))
        {
            return;
        }
        // What the server would refuse as no guild or channel isn't asked.
        if !lookup.askable() {
            self.checks.insert(lookup, CheckState::Done(None));
            return;
        }
        self.checks.insert(lookup.clone(), CheckState::Waiting(0));
        let entry = (lookup, Instant::now());
        if first {
            self.check_queue.push_front(entry);
        } else {
            self.check_queue.push_back(entry);
        }
    }

    /// The setup keeps a YouTube channel by its id: every stream typed as
    /// the handle `typed` gets `id`.
    fn keep_channel_id(&mut self, typed: &str, id: &str) {
        if typed == id {
            return;
        }
        for pov in self
            .setup
            .iter_mut()
            .flat_map(|setup| setup.guilds.iter_mut())
            .flat_map(|guild| guild.povs.iter_mut())
            .filter(|pov| pov.youtube == typed)
        {
            pov.youtube = id.to_owned();
        }
    }

    /// Collects finished setup checks and starts the next ones in line. A
    /// YouTube @handle that was found turns into its channel id, which is what
    /// the setup keeps.
    fn poll_checks(&mut self, ctx: &egui::Context) {
        let running: Vec<competitors::Lookup> = self
            .checks
            .iter()
            .filter(|(_, state)| matches!(state, CheckState::Running(..)))
            .map(|(lookup, _)| lookup.clone())
            .collect();
        let mut busy = running.len();
        for lookup in running {
            let Some(CheckState::Running(rx, tries)) = self.checks.get_mut(&lookup) else {
                continue;
            };
            let tries = *tries;
            let mut work = Some(std::mem::replace(rx, mpsc::channel().1));
            let result = take(&mut work);
            match result {
                None => {
                    if let Some(work) = work {
                        self.checks.insert(lookup, CheckState::Running(work, tries));
                    }
                    continue;
                }
                Some(Ok(found)) => {
                    if let (competitors::Lookup::Youtube(typed), Some(id)) =
                        (&lookup, found.as_ref().and_then(|found| found.id.clone()))
                    {
                        if *typed != id {
                            self.keep_channel_id(typed, &id);
                            self.checks.insert(
                                competitors::Lookup::Youtube(id),
                                CheckState::Done(found.clone()),
                            );
                        }
                    }
                    self.checks.insert(lookup, CheckState::Done(found));
                }
                // A busy server or provider: try again shortly, a few times.
                Some(Err(_)) if tries + 1 < CHECK_TRIES => {
                    self.checks
                        .insert(lookup.clone(), CheckState::Waiting(tries + 1));
                    self.check_queue
                        .push_back((lookup, Instant::now() + CHECK_RETRY));
                }
                Some(Err(_)) => {
                    self.checks.insert(lookup, CheckState::Failed);
                }
            }
            busy -= 1;
        }
        // A whole roster is a few hundred checks: run a few at a time.
        let now = Instant::now();
        while busy < CHECKS_AT_ONCE {
            let Some(next) = self.check_queue.iter().position(|(_, due)| *due <= now) else {
                break;
            };
            let Some((lookup, _)) = self.check_queue.remove(next) else {
                break;
            };
            let Some(CheckState::Waiting(tries)) = self.checks.get(&lookup) else {
                continue;
            };
            let tries = *tries;
            let query = lookup.clone();
            let work = spawn(ctx, move |access| competitors::check(access, &query));
            self.checks.insert(lookup, CheckState::Running(work, tries));
            busy += 1;
        }
        if let Some(due) = self.check_queue.iter().map(|(_, due)| *due).min() {
            if due > now {
                ctx.request_repaint_after(due - now);
            }
        }
    }

    fn draw_rail(&mut self, ui: &mut egui::Ui) {
        // Read in place: the pulls are shared, and this view changes below.
        let Some(loaded) = self.loaded() else {
            return;
        };
        let Some((at, boss)) = loaded.boss(self.boss) else {
            return;
        };
        let rows = boss.pulls.as_slice();
        let (encounter, boss_name) = (boss.encounter, boss.name.as_str());
        let kill = boss.killed().map(|kill| day(kill.start_ms));
        let best = boss.best().map(|index| rows[index].progress());
        let show = self.show();
        let bests = loaded.views[at].bests.as_slice();
        let whole;
        let nights: &[Night] = if show.nights {
            &loaded.views[at].nights
        } else {
            whole = [Night {
                first: 0,
                last: rows.len().saturating_sub(1),
                day: String::new(),
                start: String::new(),
            }];
            &whole
        };
        let selected = self.selected_pull().map(|(index, _)| index);
        let mut chosen_boss = None;
        let mut jump = None;
        // The boss card: a boss picker, the boss's result and its progress.
        egui::Frame::new()
            .fill(PANEL)
            .corner_radius(5.0)
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                control_row(ui, CONTROL_ROW, |ui| {
                    dropdown(
                        ui,
                        "competitor-boss",
                        RichText::new(boss_name).strong().color(TEXT),
                        ui.available_width(),
                        |ui| {
                            for boss in &loaded.bosses {
                                let (name, count) = (&boss.name, boss.pulls.len());
                                let text = match boss.killed().map(|kill| day(kill.start_ms)) {
                                    Some(day) => format!("{name}   {count} pulls · {day}"),
                                    None => format!("{name}   {count} pulls"),
                                };
                                let label = ui.add_enabled(
                                    count > 0,
                                    egui::Button::selectable(boss.encounter == encounter, text),
                                );
                                if label.clicked() {
                                    chosen_boss = Some(boss.encounter);
                                }
                            }
                        },
                    );
                });
                control_row(ui, 22.0, |ui| {
                    ui.label(RichText::new(format!("{} pulls", rows.len())).color(MUTED));
                    ui.with_layout(
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| match (&kill, &best) {
                            (Some(day), _) => {
                                ui.label(
                                    RichText::new(format!("Killed {day}")).strong().color(KILL),
                                );
                            }
                            (None, Some(best)) if show.progress => {
                                ui.label(
                                    RichText::new(format!("Best {best}")).strong().color(LATE),
                                );
                            }
                            _ => {}
                        },
                    );
                });
                if show.progress && rows.len() > 1 {
                    ui.add_space(6.0);
                    if let Some(index) = progress_chart(ui, rows, nights, selected) {
                        jump = Some(index);
                    }
                }
            });
        if let Some(id) = chosen_boss.filter(|id| *id != encounter) {
            self.boss = Some(id);
            self.open_boss_default();
            return;
        }
        ui.add_space(8.0);

        // Filters: video, and only the pulls that set a new best.
        let both = rows.iter().any(|pull| pull.videos.is_empty())
            && rows.iter().any(|pull| !pull.videos.is_empty());
        if !both {
            self.video_filter = VideoFilter::All;
        }
        if !show.progress {
            self.bests_only = false;
        }
        let (mut filter, mut bests_only) = (self.video_filter, self.bests_only);
        control_row(ui, CONTROL_ROW, |ui| {
            if both {
                egui::Frame::new()
                    .fill(PANEL)
                    .corner_radius(5.0)
                    .inner_margin(egui::Margin::same(2))
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        ui.spacing_mut().interact_size.y = CONTROL_ROW - 6.0;
                        for (choice, label) in VideoFilter::ALL {
                            let count = rows.iter().filter(|pull| choice.keeps(pull)).count();
                            let text = RichText::new(format!("{label} {count}")).small();
                            if ui
                                .add(egui::Button::selectable(filter == choice, text))
                                .clicked()
                            {
                                filter = choice;
                            }
                        }
                    });
            }
            if show.progress {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let text = RichText::new("★ New bests").small().color(if bests_only {
                        LATE
                    } else {
                        TEXT
                    });
                    if ui.add(egui::Button::selectable(bests_only, text)).clicked() {
                        bests_only = !bests_only;
                    }
                });
            }
        });
        if (filter, bests_only) != (self.video_filter, self.bests_only) {
            self.video_filter = filter;
            self.bests_only = bests_only;
            self.scroll_to = selected;
        }
        if let Some(index) = jump {
            if !self.keeps(rows, bests, index) {
                // A jump to a pull the filters hide shows every pull again.
                self.video_filter = VideoFilter::All;
                self.bests_only = false;
            }
            self.closed_nights
                .remove(&(encounter, night_of(nights, index)));
            self.select(index, true);
        }
        ui.add_space(6.0);

        // Newest first, one section per raid night.
        let mut entries = Vec::new();
        for (number, night) in nights.iter().enumerate().rev() {
            let shown: Vec<usize> = (night.first..=night.last)
                .rev()
                .filter(|index| self.keeps(rows, bests, *index))
                .collect();
            let filtered = self.video_filter != VideoFilter::All || self.bests_only;
            if shown.is_empty() && filtered {
                continue;
            }
            if show.nights {
                entries.push(Entry::Night(number, shown.len()));
            }
            if !self.closed_nights.contains(&(encounter, night.first)) {
                entries.extend(shown.into_iter().map(Entry::Pull));
            }
        }
        let selected = self.selected_pull().map(|(index, _)| index);
        let mut area = egui::ScrollArea::vertical()
            .id_salt(("competitor-pulls", encounter))
            .auto_shrink([false, false])
            .max_height(ui.available_height().max(120.0));
        if let Some(index) = self.scroll_to.take() {
            // Rows are fixed height, so 500+ pulls stay cheap; keep a few above.
            if let Some(row) = entries
                .iter()
                .position(|entry| *entry == Entry::Pull(index))
            {
                // The list leaves the usual gap between its rows.
                let offset = (row as f32 - 4.0).max(0.0) * (PULL_ROW + ui.spacing().item_spacing.y);
                area = area.vertical_scroll_offset(offset);
            }
        }
        let mut clicked = None;
        let mut toggled = None;
        egui::Frame::new()
            .fill(PANEL)
            .corner_radius(5.0)
            .show(ui, |ui| {
                area.show_rows(ui, PULL_ROW, entries.len(), |ui, range| {
                    for entry in &entries[range] {
                        let (rect, response) = ui.allocate_exact_size(
                            egui::vec2(ui.available_width(), PULL_ROW),
                            egui::Sense::click(),
                        );
                        match *entry {
                            Entry::Night(number, count) => {
                                let night = &nights[number];
                                let open = !self.closed_nights.contains(&(encounter, night.first));
                                let best = night_best(&rows[night.first..=night.last]);
                                draw_night(ui, rect, &response, night, open, count, best, show);
                                if response.clicked() {
                                    toggled = Some(night.first);
                                }
                            }
                            Entry::Pull(index) => {
                                let on = selected == Some(index);
                                draw_pull_row(
                                    ui,
                                    rect,
                                    &response,
                                    index,
                                    &rows[index],
                                    bests[index],
                                    on,
                                    show,
                                );
                                if response.clicked() {
                                    clicked = Some(index);
                                }
                            }
                        }
                    }
                });
            });
        if let Some(first) = toggled {
            if !self.closed_nights.remove(&(encounter, first)) {
                self.closed_nights.insert((encounter, first));
            }
        }
        if let Some(index) = clicked {
            self.select(index, true);
            self.scroll_to = None;
        }
    }

    /// The strip under the player for the bookmark that was just made.
    fn draw_bookmark_strip(&mut self, ui: &mut egui::Ui) {
        let Some(id) = self.bookmark_edit.as_ref().map(|form| form.id) else {
            return;
        };
        let saved = self.bookmarks.read(|book| book.get(id).cloned()).flatten();
        let Some(bookmark) = saved.filter(|bookmark| self.on_open_pull(bookmark)) else {
            // Another pull was opened, or the bookmark is gone.
            self.bookmark_edit = None;
            return;
        };
        let now = self.fight_ms();
        let store = self.bookmarks.clone();
        let Some(form) = self.bookmark_edit.as_mut() else {
            return;
        };
        ui.add_space(8.0);
        match crate::bookmarks_ui::strip(ui, form, &bookmark, &store, now) {
            Some(crate::bookmarks_ui::EditorAction::Seek(at_ms)) => {
                self.open_bookmark_at(&bookmark, at_ms);
            }
            Some(_) => self.bookmark_edit = None,
            None => {}
        }
    }

    /// Whether the list's filters show pull `index`.
    fn keeps(&self, rows: &[Pull], bests: &[bool], index: usize) -> bool {
        self.video_filter.keeps(&rows[index]) && (!self.bests_only || bests[index])
    }
}

/// The rail's panels.
const PANEL: Color32 = Color32::from_rgb(29, 32, 38);
const NIGHT_ROW: Color32 = Color32::from_rgb(35, 39, 47);
const BAR: Color32 = Color32::from_rgb(42, 46, 55);
const BAR_FILL: Color32 = Color32::from_rgb(92, 101, 116);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Entry {
    /// A raid night's header, with how many of its pulls the filters show.
    Night(usize, usize),
    Pull(usize),
}

/// Pulls that took the boss lower than any pull before them.
fn new_bests(pulls: &[Pull]) -> Vec<bool> {
    let mut best = f64::INFINITY;
    pulls
        .iter()
        .map(|pull| {
            let left = if pull.kill {
                0.0
            } else {
                pull.percent.unwrap_or(f64::INFINITY)
            };
            let new = left < best;
            best = best.min(left);
            new
        })
        .collect()
}

/// The night's lowest result, as the list shows it.
fn night_best(pulls: &[Pull]) -> Option<&Pull> {
    pulls.iter().find(|pull| pull.kill).or_else(|| {
        pulls
            .iter()
            .filter(|pull| pull.percent.is_some())
            .min_by(|a, b| {
                a.percent
                    .unwrap_or(100.0)
                    .total_cmp(&b.percent.unwrap_or(100.0))
            })
    })
}

fn night_of(nights: &[Night], index: usize) -> usize {
    nights
        .iter()
        .rev()
        .find(|night| night.first <= index)
        .map_or(0, |night| night.first)
}

/// Every pull's result as a dot, the best so far as a line, nights split by
/// faint lines. A click picks the nearest pull.
fn progress_chart(
    ui: &mut egui::Ui,
    rows: &[Pull],
    nights: &[Night],
    selected: Option<usize>,
) -> Option<usize> {
    let size = egui::vec2(ui.available_width(), 56.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let inner = rect.shrink(4.0);
    let step = inner.width() / (rows.len() - 1) as f32;
    let x = |index: usize| inner.left() + index as f32 * step;
    let y = |left: f64| inner.top() + (left.clamp(0.0, 100.0) / 100.0) as f32 * inner.height();
    let painter = ui.painter_at(rect);
    let faint = egui::Stroke::new(1.0_f32, Color32::from_rgb(47, 52, 61));
    for night in nights.iter().skip(1) {
        painter.vline(x(night.first) - step / 2.0, rect.y_range(), faint);
    }
    let mut best = f64::INFINITY;
    let mut line = Vec::new();
    for (index, pull) in rows.iter().enumerate() {
        let left = if pull.kill { Some(0.0) } else { pull.percent };
        let Some(left) = left else {
            continue;
        };
        let color = if pull.kill { KILL } else { BAR_FILL };
        painter.circle_filled(egui::pos2(x(index), y(left)), 1.3, color);
        best = best.min(left);
        line.push(egui::pos2(x(index), y(best)));
    }
    painter.add(egui::Shape::line(line, egui::Stroke::new(1.5_f32, LATE)));
    if let Some(index) = selected {
        painter.vline(x(index), rect.y_range(), egui::Stroke::new(1.0_f32, ACCENT));
    }
    let pick = |pos: egui::Pos2| {
        (((pos.x - inner.left()) / step).round().max(0.0) as usize).min(rows.len() - 1)
    };
    if let Some(pos) = response.hover_pos() {
        let index = pick(pos);
        response
            .clone()
            .on_hover_text(format!("Pull {} · {}", index + 1, rows[index].progress()));
    }
    response
        .clicked()
        .then(|| response.interact_pointer_pos())
        .flatten()
        .map(pick)
}

#[allow(clippy::too_many_arguments)]
fn draw_night(
    ui: &egui::Ui,
    rect: egui::Rect,
    response: &egui::Response,
    night: &Night,
    open: bool,
    count: usize,
    best: Option<&Pull>,
    show: Show,
) {
    let painter = ui.painter();
    let fill = if response.hovered() {
        Color32::from_rgb(42, 46, 55)
    } else {
        NIGHT_ROW
    };
    painter.rect_filled(rect, 0.0, fill);
    let y = rect.center().y;
    let font = egui::FontId::proportional(12.5);
    // A small triangle: down while open, right while folded.
    let c = egui::pos2(rect.left() + 14.0, y);
    let points = if open {
        vec![
            c + egui::vec2(-4.0, -2.0),
            c + egui::vec2(4.0, -2.0),
            c + egui::vec2(0.0, 3.0),
        ]
    } else {
        vec![
            c + egui::vec2(-2.0, -4.0),
            c + egui::vec2(3.0, 0.0),
            c + egui::vec2(-2.0, 4.0),
        ]
    };
    painter.add(egui::Shape::convex_polygon(
        points,
        MUTED,
        egui::Stroke::NONE,
    ));
    let day = painter.text(
        egui::pos2(rect.left() + 26.0, y),
        egui::Align2::LEFT_CENTER,
        &night.day,
        egui::FontId::proportional(13.0),
        TEXT,
    );
    painter.text(
        egui::pos2(day.right() + 8.0, y),
        egui::Align2::LEFT_CENTER,
        &night.start,
        font.clone(),
        MUTED,
    );
    if let Some(best) = best.filter(|_| show.progress) {
        painter.text(
            egui::pos2(rect.right() - 10.0, y),
            egui::Align2::RIGHT_CENTER,
            best.progress(),
            font.clone(),
            if best.kill { KILL } else { LATE },
        );
    }
    painter.text(
        egui::pos2(rect.right() - 86.0, y),
        egui::Align2::RIGHT_CENTER,
        if count == 1 {
            "1 pull".to_string()
        } else {
            format!("{count} pulls")
        },
        font,
        MUTED,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_pull_row(
    ui: &egui::Ui,
    rect: egui::Rect,
    response: &egui::Response,
    index: usize,
    pull: &Pull,
    new_best: bool,
    on: bool,
    show: Show,
) {
    let painter = ui.painter();
    if on {
        painter.rect_filled(rect, 0.0, SELECTED);
        painter.rect_filled(
            egui::Rect::from_min_size(rect.min, egui::vec2(3.0, rect.height())),
            0.0,
            ACCENT,
        );
    } else if response.hovered() {
        painter.rect_filled(rect, 0.0, Color32::from_rgb(38, 42, 50));
    }
    // Pulls without video stay listed, dimmed.
    let dim = |color: Color32| {
        if pull.videos.is_empty() {
            color.gamma_multiply(0.55)
        } else {
            color
        }
    };
    let y = rect.center().y;
    let font = egui::FontId::proportional(13.0);
    painter.text(
        egui::pos2(rect.left() + 10.0, y),
        egui::Align2::LEFT_CENTER,
        format!("#{}", index + 1),
        font.clone(),
        dim(MUTED),
    );
    if show.progress || pull.kill {
        if new_best && show.progress {
            painter.text(
                egui::pos2(rect.left() + 56.0, y),
                egui::Align2::CENTER_CENTER,
                "★",
                egui::FontId::proportional(11.0),
                dim(LATE),
            );
        }
        let bar = egui::Rect::from_min_max(
            egui::pos2(rect.left() + 68.0, y - 3.0),
            egui::pos2(rect.right() - 160.0, y + 3.0),
        );
        if show.progress && bar.width() > 20.0 {
            let done = if pull.kill {
                1.0
            } else {
                pull.percent
                    .map_or(0.0, |left| (1.0 - left / 100.0).clamp(0.0, 1.0)) as f32
            };
            painter.rect_filled(bar, 3.0, BAR);
            let fill =
                egui::Rect::from_min_size(bar.min, egui::vec2(bar.width() * done, bar.height()));
            let color = if pull.kill {
                KILL
            } else if new_best {
                LATE
            } else {
                BAR_FILL
            };
            painter.rect_filled(fill, 3.0, dim(color));
        }
        painter.text(
            egui::pos2(rect.right() - 98.0, y),
            egui::Align2::RIGHT_CENTER,
            pull.progress(),
            font.clone(),
            dim(pull_color(pull)),
        );
    }
    if show.duration {
        painter.text(
            egui::pos2(rect.right() - 54.0, y),
            egui::Align2::RIGHT_CENTER,
            clock(pull.duration_seconds()),
            font.clone(),
            dim(TEXT),
        );
    }
    if show.time {
        let time = crate::stream_time::pull_start_time(pull.start_ms)
            .map(|(at, _)| format!("{:02}:{:02}", at.hour(), at.minute()))
            .unwrap_or_default();
        painter.text(
            egui::pos2(rect.right() - 10.0, y),
            egui::Align2::RIGHT_CENTER,
            time,
            font,
            dim(MUTED),
        );
    }
    if pull.videos.is_empty() {
        response.clone().on_hover_text("No video");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pulls() -> Pulls {
        // Liquid's last Ula'tek prog night pulls 294, 295 then 296 (real times, UTC).
        // 294 and 295 fell after the part of the Day 16 stream YouTube kept.
        competitors::parse_pulls(&json!({
            "guild": "liquid", "raid": "the-venomous-abyss", "difficulty": 5,
            "bosses": [
                { "encounter": 3470, "name": "Nek'zali the Soulcoiler", "pulls": [
                    { "id": 1, "startMs": 1_787_526_830_550_i64, "endMs": 1_787_527_290_550_i64, "kill": true, "percent": 0, "videos": [] } ] },
                { "encounter": 3492, "name": "Ula'tek", "pulls": [
                    { "id": 2, "startMs": 1_788_417_594_682_i64, "endMs": 1_788_417_703_682_i64, "kill": false, "percent": 85.42, "phase": "P1", "videos": [] },
                    { "id": 3, "startMs": 1_788_417_762_324_i64, "endMs": 1_788_418_250_324_i64, "kill": false, "percent": 32.35, "phase": "P3", "videos": [] },
                    { "id": 4, "startMs": 1_788_456_318_991_i64, "endMs": 1_788_456_455_991_i64, "kill": false, "percent": 81, "phase": "P1",
                      "videos": [{ "pov": "Guild stream", "provider": "youtube", "id": "7GfnGVMNexI", "seconds": 2689 }] } ] }
            ]
        }))
        .unwrap()
    }

    fn opened() -> CompetitorsUi {
        let mut ui = CompetitorsUi {
            guild: Some("liquid".into()),
            tier: Some("the-venomous-abyss".into()),
            ..Default::default()
        };
        let key = ui.pulls_key().unwrap();
        ui.adopt_pulls(key, Rc::new(pulls().into()));
        ui
    }

    #[test]
    fn a_bookmark_saves_the_stream_pull_and_time_and_opens_its_form() {
        let mut ui = opened();
        let (index, pull) = ui
            .selected_pull()
            .map(|(i, pull)| (i, pull.clone()))
            .unwrap();
        ui.add_bookmark(index, &pull, "Ula'tek");
        let book = ui.bookmarks.snapshot();
        let saved = &book.bookmarks[0];
        // No video is playing in a test, so the bookmark is the pull's start.
        assert_eq!(
            (
                saved.at_ms,
                saved.pull_number,
                saved.raider.as_str(),
                saved.boss.as_str()
            ),
            (0, 3, "Guild stream", "Ula'tek")
        );
        assert_eq!(
            (saved.result.as_str(), saved.length_ms),
            ("81% P1", 137_000)
        );
        assert_eq!(
            saved.source,
            crate::bookmarks::Source::Rwf {
                guild: "liquid".into(),
                raid: "the-venomous-abyss".into(),
                difficulty: MYTHIC,
                encounter: 3492,
                pull: 4,
                pov: "Guild stream".into(),
            }
        );
        assert_eq!(
            ui.bookmark_edit.as_ref().map(|form| form.id),
            Some(saved.id)
        );
        assert!(ui.on_open_pull(saved));
        // A pull without video has nothing to bookmark.
        ui.select(0, true);
        let (index, pull) = ui
            .selected_pull()
            .map(|(i, pull)| (i, pull.clone()))
            .unwrap();
        ui.add_bookmark(index, &pull, "Ula'tek");
        assert_eq!(ui.bookmarks.snapshot().bookmarks.len(), 1);
    }

    #[test]
    fn a_bookmark_opens_its_pull_and_stream_at_its_time() {
        let mut ui = opened();
        let (index, pull) = ui
            .selected_pull()
            .map(|(i, pull)| (i, pull.clone()))
            .unwrap();
        ui.add_bookmark(index, &pull, "Ula'tek");
        let id = ui.bookmarks.snapshot().bookmarks[0].id;
        ui.bookmarks.change(|book| book.set_time(id, 80_000));
        let saved = ui.bookmarks.snapshot().get(id).unwrap().clone();
        // Somewhere else in the same guild: it plays at once.
        ui.boss = Some(3470);
        ui.open_boss_default();
        ui.open_bookmark(&saved);
        assert_eq!((ui.boss, ui.pull), (Some(3492), Some(4)));
        assert_eq!(
            ui.target.as_ref().map(|target| target.seconds),
            Some(2774.0)
        );
        assert!(ui.bookmark_pending.is_none());
        // From another guild's pulls: it waits for its own guild's to load.
        ui.guild = Some("echo".into());
        ui.target = None;
        ui.open_bookmark(&saved);
        assert_eq!(ui.guild.as_deref(), Some("liquid"));
        ui.pulls = None;
        ui.target = None;
        ui.open_bookmark(&saved);
        assert!(ui.bookmark_pending.is_some() && ui.target.is_none());
        let key = ui.pulls_key().unwrap();
        ui.adopt_pulls(key, Rc::new(pulls().into()));
        assert_eq!(ui.pull, Some(4));
        assert_eq!(
            ui.target.as_ref().map(|target| target.seconds),
            Some(2774.0)
        );
        // A pull that is gone says so.
        let mut gone = saved.clone();
        if let crate::bookmarks::Source::Rwf { pull, .. } = &mut gone.source {
            *pull = 99;
        }
        ui.open_bookmark(&gone);
        assert_eq!(
            ui.notice.as_deref(),
            Some("That pull is no longer in the list.")
        );
    }

    #[test]
    fn the_stream_list_puts_the_guild_stream_then_tanks_healers_and_dps_first() {
        let mut body = json!({
            "guild": "liquid", "raid": "the-venomous-abyss", "difficulty": 5,
            "povs": [{ "name": "Heals", "role": "healer" }, { "name": "Tank", "role": "tank" }, { "name": "Pew", "role": "dps" }, { "name": "Echo", "role": "guild" }],
            "bosses": [{ "encounter": 3492, "name": "Ula'tek", "pulls": [
                { "id": 2, "startMs": 1_788_417_594_682_i64, "endMs": 1_788_417_703_682_i64, "kill": false, "percent": 85.42, "videos": [] } ] }]
        });
        body["bosses"][0]["pulls"][0]["videos"] = json!(["None", "Pew", "Heals", "Tank", "Echo"]
            .iter()
            .enumerate()
            .map(|(number, pov)| json!({ "pov": pov, "provider": "twitch", "id": format!("26170000{number}"), "seconds": 10 }))
            .collect::<Vec<_>>());
        let mut ui = CompetitorsUi {
            guild: Some("liquid".into()),
            tier: Some("the-venomous-abyss".into()),
            ..Default::default()
        };
        let key = ui.pulls_key().unwrap();
        ui.adopt_pulls(
            key,
            Rc::new(competitors::parse_pulls(&body).unwrap().into()),
        );
        assert_eq!(ui.streams(), ["Echo", "Tank", "Heals", "Pew", "None"]);
        assert_eq!(ui.stream_role("Heals"), Some(StreamRole::Healer));
        assert_eq!(ui.stream_role("None"), None);
    }

    #[test]
    fn a_video_is_kept_for_another_tab_only_while_its_page_is_quiet() {
        let frame = eframe::Frame::_new_kittest();
        let ctx = egui::Context::default();
        let sessions = Rc::new(ProviderSessions::default());
        let video = competitors::Video {
            pov: "Guild stream".into(),
            provider: competitors::Provider::Twitch,
            id: "123".into(),
            seconds: 60,
        };
        let watching = |ready: bool| {
            let mut ui = CompetitorsUi::default();
            let mut player = StreamPlayer::detached();
            player.report(true, ready, ready);
            ui.player = Some(player);
            ui.loaded = Some(video.key());
            ui.seek = Some(PlaybackCommand::SeekPaused(90.0));
            ui
        };
        let hidden = |ui: &mut CompetitorsUi, playing: bool| {
            ui.player.as_mut().unwrap().report(false, true, playing);
        };
        let asked = |ui: &CompetitorsUi| ui.player.as_ref().unwrap().asked();

        // On another tab of Brick nothing about the video is forgotten, and
        // its Pause goes out once: a Pause sent again every frame could never
        // be found unconfirmed.
        let mut ui = watching(true);
        ui.update_player(&frame, &ctx, false, true, &sessions);
        assert!(ui.kept);
        assert_eq!(asked(&ui), 1);
        hidden(&mut ui, false);
        ui.rest(&ctx);
        ui.update_player(&frame, &ctx, false, true, &sessions);
        ui.update_player(&frame, &ctx, false, true, &sessions);
        assert!(ui.player.is_some() && ui.kept);
        assert_eq!(asked(&ui), 1);
        assert_eq!(ui.loaded, Some(video.key()));
        assert!(ui.seek.is_some());
        // Back on the page the player is the page's again, and the next time
        // they leave it is paused again.
        ui.rect = Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(640.0, 360.0),
        ));
        ui.target = Some(Target {
            video: video.clone(),
            seconds: 60.0,
            autoplay: false,
        });
        ui.update_player(&frame, &ctx, true, false, &sessions);
        assert!(ui.player.is_some() && !ui.kept);
        ui.player.as_mut().unwrap().report(true, true, true);
        let before = asked(&ui);
        ui.update_player(&frame, &ctx, false, true, &sessions);
        assert!(ui.kept);
        assert_eq!(asked(&ui), before + 1);
        // Its page plays although it is hidden: closed, as leaving the tab
        // closed it before.
        hidden(&mut ui, true);
        ui.rest(&ctx);
        assert!(ui.player.is_none() && ui.loaded.is_none() && !ui.kept);

        // The same from the frame that draws, whichever comes first.
        let mut ui = watching(true);
        ui.update_player(&frame, &ctx, false, true, &sessions);
        hidden(&mut ui, true);
        ui.update_player(&frame, &ctx, false, true, &sessions);
        assert!(ui.player.is_none() && !ui.kept);

        // The page plays on and never confirms the Pause: kept for the time
        // every command gets, then closed.
        let mut ui = watching(true);
        ui.update_player(&frame, &ctx, false, true, &sessions);
        let player = ui.player.as_mut().unwrap();
        player.pause_unconfirmed_for(StreamPlayer::PAUSE_GRACE / 2);
        hidden(&mut ui, true);
        ui.rest(&ctx);
        assert!(ui.player.is_some());
        let player = ui.player.as_mut().unwrap();
        player.pause_unconfirmed_for(StreamPlayer::PAUSE_GRACE);
        ui.rest(&ctx);
        assert!(ui.player.is_none());

        // Something is still asked of the page as they leave, or it is still
        // opening, or the video was only asked for: closed as before.
        let mut ui = watching(true);
        let player = ui.player.as_mut().unwrap();
        player.pause_unconfirmed_for(Duration::ZERO);
        ui.update_player(&frame, &ctx, false, true, &sessions);
        assert!(ui.player.is_none() && ui.loaded.is_none() && ui.seek.is_none());
        let mut ui = watching(false);
        ui.update_player(&frame, &ctx, false, true, &sessions);
        assert!(ui.player.is_none() && ui.loaded.is_none() && ui.seek.is_none());
        let mut ui = CompetitorsUi::default();
        ui.loaded = Some(video.key());
        ui.update_player(&frame, &ctx, false, true, &sessions);
        assert!(ui.loaded.is_none());

        // Brick's window hidden, or another page of this tab: closed as before.
        let mut ui = watching(true);
        ui.update_player(&frame, &ctx, false, true, &sessions);
        ui.update_player(&frame, &ctx, false, false, &sessions);
        assert!(ui.player.is_none() && ui.loaded.is_none() && ui.seek.is_none());
    }

    #[test]
    fn setup_checks_wait_in_line_and_what_was_just_typed_goes_first() {
        let mut ui = CompetitorsUi::default();
        let twitch = |name: &str| competitors::Lookup::Twitch(name.into());
        ui.ask(twitch("saved_one"), false);
        ui.ask(twitch("saved_two"), false);
        ui.ask(twitch("saved_one"), false);
        ui.ask(twitch(""), false);
        ui.ask(twitch("typed"), true);
        let line: Vec<_> = ui.check_queue.iter().map(|(lookup, _)| lookup).collect();
        assert_eq!(
            line,
            [&twitch("typed"), &twitch("saved_one"), &twitch("saved_two")]
        );
        assert!(ui
            .checks
            .values()
            .all(|state| matches!(state, CheckState::Waiting(0))));
        // A found channel is not asked again. A failed check is, and so is
        // "not found" when the officer types it again.
        let found = || {
            CheckState::Done(Some(competitors::Found {
                name: "Found".into(),
                id: None,
            }))
        };
        ui.checks.insert(twitch("typed"), found());
        ui.checks.insert(twitch("saved_one"), CheckState::Failed);
        ui.checks
            .insert(twitch("saved_two"), CheckState::Done(None));
        ui.check_queue.clear();
        ui.ask(twitch("typed"), true);
        ui.ask(twitch("saved_one"), true);
        ui.ask(twitch("saved_two"), false);
        let line: Vec<_> = ui.check_queue.iter().map(|(lookup, _)| lookup).collect();
        assert_eq!(line, [&twitch("saved_one")]);
        ui.ask(twitch("saved_two"), true);
        assert_eq!(ui.check_queue.len(), 2);
    }

    #[test]
    fn a_name_the_server_would_refuse_is_not_found_without_asking() {
        let mut ui = CompetitorsUi::default();
        let lookup = competitors::Lookup::Youtube("youtube.com/c/Liquid".into());
        ui.ask(lookup.clone(), true);
        assert!(ui.check_queue.is_empty());
        assert!(matches!(
            ui.checks.get(&lookup),
            Some(CheckState::Done(None))
        ));
    }

    #[test]
    fn a_handle_found_before_is_its_channel_id_at_once() {
        let mut ui = CompetitorsUi::default();
        let mut setup = competitors::Setup::default();
        let pov = |youtube: &str| competitors::Pov {
            name: "Guild stream".into(),
            youtube: youtube.into(),
            ..Default::default()
        };
        setup.guilds.push(competitors::SetupGuild {
            id: "liquid".into(),
            povs: vec![pov("@TeamLiquidMMO"), pov("@Other")],
            ..Default::default()
        });
        ui.setup = Some(setup);
        let handle = competitors::Lookup::Youtube("@TeamLiquidMMO".into());
        ui.checks.insert(
            handle.clone(),
            CheckState::Done(Some(competitors::Found {
                name: "Team Liquid MMO".into(),
                id: Some("UCANKeVhjyPq-BihWPg_k9Hw".into()),
            })),
        );
        ui.ask(handle, true);
        assert!(ui.check_queue.is_empty());
        let povs = &ui.setup.as_ref().unwrap().guilds[0].povs;
        assert_eq!(povs[0].youtube, "UCANKeVhjyPq-BihWPg_k9Hw");
        assert_eq!(povs[1].youtube, "@Other");
    }

    #[test]
    fn loaded_pulls_keep_what_the_list_shows_of_each_boss() {
        let pulls = pulls();
        let loaded = Loaded::from(pulls.clone());
        assert_eq!(loaded.views.len(), pulls.bosses.len());
        for (boss, view) in pulls.bosses.iter().zip(&loaded.views) {
            assert_eq!(view.bests, new_bests(&boss.pulls));
            assert_eq!(view.nights, nights(&boss.pulls));
        }
        // Every stream with video, once, whatever pull it first appears on.
        let mut seen: Vec<&str> = Vec::new();
        for video in pulls
            .bosses
            .iter()
            .flat_map(|boss| &boss.pulls)
            .flat_map(|pull| &pull.videos)
        {
            if !seen.contains(&video.pov.as_str()) {
                seen.push(&video.pov);
            }
        }
        let mut listed: Vec<&str> = loaded
            .streams
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(listed.len(), seen.len());
        listed.sort_unstable();
        seen.sort_unstable();
        assert_eq!(listed, seen);
    }

    #[test]
    fn opens_on_the_boss_in_progress_at_its_latest_pull() {
        let ui = opened();
        assert_eq!(ui.boss, Some(3492));
        assert_eq!(
            ui.selected_pull().map(|(index, pull)| (index, pull.id)),
            Some((2, 4))
        );
        let target = ui.target.as_ref().unwrap();
        assert_eq!(
            (target.video.key().as_str(), target.seconds, target.autoplay),
            ("youtube/7GfnGVMNexI", 2694.0, true)
        );
    }

    #[test]
    fn a_pull_without_video_clears_the_player_target() {
        let mut ui = opened();
        ui.select(0, true);
        assert!(ui.target.is_none());
        assert_eq!(ui.pull, Some(2));
        assert_eq!(ui.scroll_to, Some(0));
    }

    #[test]
    fn a_note_plays_from_its_fight_time() {
        let mut ui = opened();
        let pull = ui.selected_pull().unwrap().1.clone();
        ui.seek_to(&pull, 80_000, true);
        let target = ui.target.as_ref().unwrap();
        assert_eq!((target.seconds, target.autoplay), (2774.0, true));
        // Without a loaded player there is nothing to seek yet; the load uses the target.
        assert!(ui.seek.is_none());
    }

    #[test]
    fn a_picked_pov_stays_picked_and_others_fall_back_to_the_first() {
        let mut ui = opened();
        let mut pull = ui.selected_pull().unwrap().1.clone();
        let mut second = pull.videos[0].clone();
        second.pov = "Raider".into();
        second.provider = competitors::Provider::Twitch;
        second.id = "2617000001".into();
        pull.videos.push(second);
        assert_eq!(
            ui.video_of(&pull).map(|video| video.pov.as_str()),
            Some("Guild stream")
        );
        ui.pov = Some("Raider".into());
        assert_eq!(
            ui.video_of(&pull).map(|video| video.key()),
            Some("twitch/2617000001".into())
        );
        pull.videos.truncate(1);
        assert_eq!(
            ui.video_of(&pull).map(|video| video.pov.as_str()),
            Some("Guild stream")
        );
    }

    #[test]
    fn switched_off_notes_are_never_read() {
        let mut ui = opened();
        assert!(ui.notes_key().is_some());
        ui.overview = Some(Rc::new(Overview {
            show: Show {
                notes: false,
                ..Show::default()
            },
            ..Overview::default()
        }));
        assert!(ui.notes_key().is_none());
    }

    #[test]
    fn the_video_filter_steps_over_hidden_pulls() {
        let mut ui = opened();
        // Pulls 294 and 295 have no video; 296 has one.
        assert_eq!(ui.step(0, 1), Some(1));
        ui.video_filter = VideoFilter::With;
        assert_eq!(ui.step(0, 1), Some(2));
        assert_eq!(ui.step(2, -1), None);
        ui.video_filter = VideoFilter::Without;
        assert_eq!(ui.step(1, 1), None);
        assert_eq!(ui.step(1, -1), Some(0));
    }

    #[test]
    fn a_pull_opens_at_its_start_on_the_stream() {
        let ui = opened();
        // Pull 296 starts 2689 s into the archive; the stream shows it a few seconds later.
        assert_eq!(
            ui.target.as_ref().map(|target| target.seconds),
            Some(2694.0)
        );
    }

    #[test]
    fn raid_nights_split_at_long_breaks() {
        let pulls = pulls();
        let nights = nights(&pulls.bosses[1].pulls);
        // 06:39 and 06:42 UTC end one night; 17:25 UTC starts the next, the same local day.
        assert_eq!(
            nights
                .iter()
                .map(|night| (night.first, night.last))
                .collect::<Vec<_>>(),
            [(0, 1), (2, 2)]
        );
        assert_eq!(
            (nights[0].day.as_str(), nights[0].start.as_str()),
            ("Thu 3 Sep", "08:39")
        );
        assert_eq!(
            (nights[1].day.as_str(), nights[1].start.as_str()),
            ("Thu 3 Sep", "19:25")
        );
        assert_eq!(when(1_788_460_943_743), "Thu 3 Sep, 20:42 CEST");
    }

    fn notes(can_edit: bool) -> BossNotes {
        BossNotes {
            encounter: 3492,
            difficulty: MYTHIC,
            revision: 3,
            notes: Vec::new(),
            can_edit,
            syncs: Default::default(),
            stream_syncs: Default::default(),
        }
    }

    #[test]
    fn new_bests_are_the_pulls_that_went_lower_than_all_before() {
        let pulls = pulls();
        // 85.42%, then 32.35%, then 81% (not a new best).
        assert_eq!(new_bests(&pulls.bosses[1].pulls), [true, true, false]);
        let night = &pulls.bosses[1].pulls[..2];
        assert_eq!(night_best(night).map(|pull| pull.id), Some(3));
    }

    #[test]
    fn the_new_bests_filter_steps_over_other_pulls() {
        let mut ui = opened();
        ui.bests_only = true;
        assert_eq!(ui.step(0, 1), Some(1));
        assert_eq!(ui.step(1, 1), None);
    }

    #[test]
    fn an_officers_video_sync_moves_the_pull_and_keeps_note_times() {
        let mut ui = opened();
        let key = ui.notes_key().unwrap();
        ui.notes = Some((key, notes(true).into(), Instant::now()));
        let pull = ui.selected_pull().unwrap().1.clone();
        ui.set_sync(&pull, 3000);
        // 2689 s into the archive, 5 s usual delay, nudged 3 s later.
        assert_eq!(
            ui.target.as_ref().map(|target| target.seconds),
            Some(2697.0)
        );
        let video = pull.videos[0].key();
        assert_eq!(
            ui.notes_save.as_ref().unwrap().stream_syncs[&4].get(&video),
            Some(&3000)
        );
        // A note 80 s into the fight plays 80 s after the nudged start.
        ui.seek_to(&pull, 80_000, true);
        assert_eq!(
            ui.target.as_ref().map(|target| target.seconds),
            Some(2777.0)
        );
        ui.set_sync(&pull, 0);
        assert!(ui.notes_save.as_ref().unwrap().stream_syncs.is_empty());
    }

    #[test]
    fn each_stream_keeps_its_own_video_sync() {
        let mut ui = opened();
        let key = ui.notes_key().unwrap();
        let pull = ui.selected_pull().unwrap().1.clone();
        let mut other = pull.clone();
        let mut player = other.videos[0].clone();
        player.pov = "PlayerX".into();
        player.provider = competitors::Provider::Twitch;
        player.id = "2551234567".into();
        other.videos.push(player.clone());
        // A nudge saved before streams had their own stays on the first stream.
        let mut saved = notes(true);
        saved.syncs.insert(pull.id, 3000);
        ui.notes = Some((key, saved.into(), Instant::now()));
        assert_eq!(ui.sync_ms(&other), 3000);
        ui.pov = Some("PlayerX".into());
        assert_eq!(ui.sync_ms(&other), 0);
        ui.set_sync(&other, -1500);
        let stored = &ui.notes.as_ref().unwrap().1;
        assert!(stored.syncs.is_empty());
        assert_eq!(stored.stream_syncs[&pull.id][&player.key()], -1500);
        assert_eq!(stored.stream_syncs[&pull.id][&pull.videos[0].key()], 3000);
        assert_eq!(ui.sync_ms(&other), -1500);
        ui.pov = None;
        assert_eq!(ui.sync_ms(&other), 3000);
    }

    #[test]
    fn a_sync_saved_by_the_server_reads_back() {
        let body = json!({
            "encounter": 3492, "difficulty": 5, "revision": 2, "notes": [],
            "syncs": { "4": 3000, "9": -2000 }, "canEdit": true,
        });
        let notes = BossNotes::parse(&body).unwrap();
        assert_eq!(
            notes.syncs.into_iter().collect::<Vec<_>>(),
            [(4, 3000), (9, -2000)]
        );
        let stream = json!({
            "encounter": 3492, "difficulty": 5, "revision": 2, "notes": [], "syncs": {},
            "streamSyncs": { "4": { "youtube/7GfnGVMNexI": 2500 } },
        });
        assert_eq!(
            BossNotes::parse(&stream).unwrap().stream_syncs[&4]["youtube/7GfnGVMNexI"],
            2500
        );
        // Our own boss notes have none.
        let own = json!({ "encounter": 3492, "difficulty": 5, "revision": 2, "notes": [] });
        assert!(BossNotes::parse(&own).unwrap().syncs.is_empty());
        let wrong = json!({ "encounter": 3492, "difficulty": 5, "revision": 2, "notes": [], "syncs": { "4": 600_001 } });
        assert!(BossNotes::parse(&wrong).is_none());
    }

    #[test]
    fn a_typed_video_sync_reads_as_tenths_of_a_second() {
        assert_eq!(parse_sync("2.5"), Some(2500));
        assert_eq!(parse_sync("+2.5 s"), Some(2500));
        assert_eq!(parse_sync("−1"), Some(-1000));
        assert_eq!(parse_sync("-0,3"), Some(-300));
        assert_eq!(parse_sync(""), Some(0));
        assert_eq!(parse_sync("601"), None);
        assert_eq!(parse_sync("abc"), None);
        assert_eq!(format_sync(2500), "+2.5");
        assert_eq!(format_sync(-1000), "-1");
        assert_eq!(format_sync(0), "0");
    }

    /// Every text in the painted frame, with where it was drawn.
    fn painted_text(shapes: &[egui::epaint::ClippedShape]) -> Vec<(String, egui::Rect)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Text(text) => {
                    out.push((
                        text.galley.text().to_owned(),
                        egui::Rect::from_min_size(text.pos, text.galley.size()),
                    ));
                }
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| walk(shape, out)),
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in shapes {
            walk(&clipped.shape, &mut out);
        }
        out
    }

    #[test]
    fn setup_stream_rows_line_up_like_the_guild_fields() {
        let pov = |name: &str, twitch: &str| competitors::Pov {
            name: name.into(),
            twitch: twitch.into(),
            youtube: String::new(),
            role: Some(StreamRole::Tank),
        };
        let mut view = CompetitorsUi::default();
        let mut setup = Setup::default();
        setup.guilds.push(competitors::SetupGuild {
            name: "Echo".into(),
            region: "eu".into(),
            realm: "tarren-mill".into(),
            guild: "Echo".into(),
            visible: true,
            // The first stream's Twitch channel was found, the second has none.
            povs: vec![
                pov("Meeres", "meerestv"),
                pov("Uggz", ""),
                pov("Hearth", ""),
            ],
            ..Default::default()
        });
        view.setup = Some(setup);
        view.checks.insert(
            competitors::Lookup::Twitch("meerestv".into()),
            CheckState::Done(Some(competitors::Found {
                name: "MeeresTV".into(),
                id: None,
            })),
        );
        let ctx = egui::Context::default();
        let input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1500.0, 1200.0),
            )),
            ..Default::default()
        };
        let mut output = None;
        for _ in 0..3 {
            output = Some(ctx.run_ui(input(), |ui| {
                let mut asks = Vec::new();
                view.draw_setup_guild(ui, &mut asks);
            }));
        }
        let texts = painted_text(&output.unwrap().shapes);
        let all = |wanted: &str| -> Vec<egui::Rect> {
            texts
                .iter()
                .filter(|(text, _)| text == wanted)
                .map(|(_, rect)| *rect)
                .collect()
        };
        let one = |wanted: &str| all(wanted)[0];

        // Section 1: every label on one line, every box's text on one line.
        let labels = [
            "Name raiders see",
            "Region",
            "Realm",
            "Guild name on Raider.IO",
        ];
        for label in labels {
            assert!(
                (one(label).top() - one("Name raiders see").top()).abs() < 0.5,
                "{label}"
            );
        }
        let guild_row = one("tarren-mill").center().y;
        assert!((one("EU").center().y - guild_row).abs() < 1.0);

        // Section 2: the same, in each stream row, with the Remove button too.
        let labels = [
            "Role",
            "Stream name",
            "Twitch channel link",
            "YouTube channel link (optional)",
        ];
        for label in labels {
            assert_eq!(all(label).len(), 3, "{label}");
            for (row, rect) in all(label).iter().enumerate() {
                assert!(
                    (rect.top() - all("Role")[row].top()).abs() < 0.5,
                    "{label} in row {row}"
                );
            }
        }
        let first_row = one("Meeres").center().y;
        for text in ["Tank", "meerestv", "youtube.com/@TeamLiquidMMO", "Remove"] {
            assert!((one(text).center().y - first_row).abs() < 1.0, "{text}");
        }
        // A row is as tall with the "✓ found" line under Twitch as without it.
        let roles = all("Role");
        let gaps = (
            roles[1].top() - roles[0].top(),
            roles[2].top() - roles[1].top(),
        );
        assert!((gaps.0 - gaps.1).abs() < 0.5, "{gaps:?}");
        // The boxes are as tall in both sections.
        assert!(
            (one("Meeres").center().y - roles[0].top() - (guild_row - one("Realm").top())).abs()
                < 1.0
        );
    }
}
