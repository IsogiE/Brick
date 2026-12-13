//! Streams › RWF Guilds: other guilds' progress pulls with their broadcast
//! and the guild's notes. Pull data is Raider.IO's (linked back, as its
//! terms ask); there are no deaths or cooldowns without the guild's logs.

use crate::boss_timeline::{self, BossNotes};
use crate::competitors::{self, Boss, Overview, Pull, Pulls, Setup, Show, Video, HEROIC, MYTHIC};
use crate::stream_player::{PlaybackCommand, ProviderSessions, StreamPlayer};
use crate::stream_preferences::Preferences;
use crate::stream_widgets::{ACCENT, MUTED, TEXT};
use crate::streams::{self, Provider};
use eframe::egui::{self, Color32, RichText};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How far a stream runs behind Raider.IO's pull times. Measured on Liquid's
/// YouTube archives (Ula'tek Mythic, checked on the stream's own encounter
/// timer): pull 296 showed 4.5 s, pulls 170 and 177 6 and 7 s after Raider.IO's
/// start; one other archive ran 16 s ahead. A pull opens at its start plus
/// this delay, and note times count from that same point.
const STREAM_DELAY_MS: i64 = 5_000;

/// Height of the pull list's header row.
const HEADER_ROW: f32 = 26.0;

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
        (Self::All, "All pulls"),
        (Self::With, "With video"),
        (Self::Without, "No video"),
    ];

    fn keeps(self, pull: &Pull) -> bool {
        match self {
            Self::All => true,
            Self::With => !pull.videos.is_empty(),
            Self::Without => pull.videos.is_empty(),
        }
    }

    fn label(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(filter, _)| *filter == self)
            .map_or("", |(_, label)| label)
    }
}

const RAIL_WIDTH: f32 = 340.0;
const PULL_ROW: f32 = 26.0;
const BOSS_ROW: f32 = 26.0;
const KILL: Color32 = Color32::from_rgb(69, 211, 127);
const LATE: Color32 = Color32::from_rgb(230, 184, 96);
const ERROR: Color32 = Color32::from_rgb(237, 82, 93);
const SELECTED: Color32 = Color32::from_rgb(62, 32, 36);
const PULLS_REFRESH: Duration = Duration::from_secs(5 * 60);
const NOTES_REFRESH: Duration = Duration::from_secs(15);
const RETRY: Duration = Duration::from_secs(20);

type Reply<T> = mpsc::Receiver<Result<T, streams::Error>>;

#[derive(Clone, PartialEq, Eq)]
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

struct Target {
    video: competitors::Video,
    seconds: f64,
    autoplay: bool,
}

pub struct CompetitorsUi {
    overview: Option<Overview>,
    overview_work: Option<Reply<Overview>>,
    overview_retry: Option<Instant>,
    tier: Option<String>,
    difficulty: u64,
    guild: Option<String>,
    pulls: Option<(PullsKey, Pulls, Instant)>,
    pulls_work: Option<(PullsKey, Reply<Pulls>)>,
    pulls_retry: Option<(PullsKey, Instant)>,
    boss: Option<u64>,
    pull: Option<u64>,
    scroll_to: Option<usize>,
    notes: Option<(NotesKey, BossNotes, Instant)>,
    notes_work: Option<(NotesKey, Reply<BossNotes>, bool)>,
    notes_save: Option<BossNotes>,
    notes_error: Option<String>,
    note_time: String,
    note_text: String,
    notice: Option<String>,
    /// The POV picked last; pulls without it play their first POV.
    pov: Option<String>,
    video_filter: VideoFilter,
    /// The next scroll puts the chosen pull at the top (a night's first pull).
    scroll_top: bool,
    // Officers' setup panel: open while `setup_open`, edited in `setup`.
    setup_open: bool,
    setup: Option<Setup>,
    setup_work: Option<(Reply<Setup>, bool)>,
    setup_error: Option<String>,
    // The broadcast player, shown only while this view is open.
    target: Option<Target>,
    loaded: Option<String>,
    seek: Option<PlaybackCommand>,
    player: Option<StreamPlayer>,
    player_work: Option<Reply<(String, crate::guild::Access, Preferences)>>,
    player_error: Option<String>,
    rect: Option<egui::Rect>,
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
            scroll_top: false,
            setup_open: false,
            setup: None,
            setup_work: None,
            setup_error: None,
            target: None,
            loaded: None,
            seek: None,
            player: None,
            player_work: None,
            player_error: None,
            rect: None,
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

/// The first pull of each raid night, labelled by its start.
fn nights(pulls: &[Pull]) -> Vec<(String, usize)> {
    let mut nights = Vec::new();
    for (index, pull) in pulls.iter().enumerate() {
        let new = index == 0 || pull.start_ms - pulls[index - 1].end_ms > NIGHT_GAP_MS;
        if new {
            let label = crate::stream_time::pull_start_time(pull.start_ms)
                .map_or_else(String::new, |(at, _)| {
                    format!("{} {:02}:{:02}", day(pull.start_ms), at.hour(), at.minute())
                });
            nights.push((label, index));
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
    pub fn stop(&mut self) {
        self.player = None;
        self.player_work = None;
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

    fn selection(&self) -> Option<(&Pulls, &Boss)> {
        let (_, pulls, _) = self.pulls.as_ref()?;
        let boss = pulls
            .bosses
            .iter()
            .find(|boss| Some(boss.encounter) == self.boss)?;
        Some((pulls, boss))
    }

    fn selected_pull(&self) -> Option<(usize, &Pull)> {
        let (_, boss) = self.selection()?;
        boss.pulls
            .iter()
            .enumerate()
            .find(|(_, pull)| Some(pull.id) == self.pull)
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
        let (_, boss) = self.selection()?;
        let keeps = |i: &usize| self.video_filter.keeps(&boss.pulls[*i]);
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
                    self.overview = Some(overview);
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
                        self.overview = None;
                        self.overview_retry = None;
                        self.pulls = None;
                        self.notes = None;
                    } else {
                        self.setup = Some(setup);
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
                    Ok(pulls) if Some(&key) == self.pulls_key().as_ref() => {
                        self.adopt_pulls(key, pulls);
                        self.notice = None;
                    }
                    Ok(_) => {}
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
                        competitors::fetch_pulls(access, &guild, &raid, difficulty)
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
                        // A read never replaces an officer's unsaved edit.
                        if saving || self.notes_save.is_none() {
                            self.notes = Some((key, notes, now));
                            self.notes_error = None;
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

    fn adopt_pulls(&mut self, key: PullsKey, pulls: Pulls) {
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
    }

    fn open_boss_default(&mut self) {
        let index = self.selection().and_then(|(_, boss)| {
            boss.killed()
                .map(|_| boss.pulls.len() - 1)
                .or_else(|| boss.pulls.len().checked_sub(1))
        });
        match index {
            Some(index) => self.select(index, false),
            None => {
                self.pull = None;
                self.target = None;
            }
        }
    }

    fn select(&mut self, index: usize, autoplay: bool) {
        let Some(pull) = self
            .selection()
            .and_then(|(_, boss)| boss.pulls.get(index))
            .cloned()
        else {
            return;
        };
        self.pull = Some(pull.id);
        self.scroll_to = Some(index);
        self.player_error = None;
        self.seek_to(&pull, 0, autoplay);
    }

    /// Plays `pull` from `offset_ms` into the fight.
    fn seek_to(&mut self, pull: &Pull, offset_ms: i64, autoplay: bool) {
        let Some(video) = self.video_of(pull).cloned() else {
            self.target = None;
            return;
        };
        let seconds =
            ((video.seconds as i64 * 1000 + STREAM_DELAY_MS + offset_ms).max(0)) as f64 / 1000.0;
        if self.player.is_some() && self.loaded.as_deref() == Some(video.key().as_str()) {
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
        (state.ready && self.loaded.as_deref() == Some(video.key().as_str()))
            .then(|| {
                ((state.seconds - video.seconds as f64) * 1000.0).round() as i64 - STREAM_DELAY_MS
            })
            .filter(|ms| *ms >= 0)
    }

    pub fn update_player(
        &mut self,
        frame: &eframe::Frame,
        ctx: &egui::Context,
        allowed: bool,
        sessions: &Rc<ProviderSessions>,
    ) {
        let (Some(rect), Some(target), true) = (self.rect, self.target.as_ref(), allowed) else {
            if let Some(player) = &mut self.player {
                let _ = player.command(PlaybackCommand::Pause);
                player.set_visible(false);
            }
            if !allowed {
                self.stop();
            }
            return;
        };
        let provider = match target.video.provider {
            competitors::Provider::Twitch => Provider::Twitch,
            competitors::Provider::Youtube => Provider::Youtube,
        };
        if !sessions.ready(&provider) {
            ctx.request_repaint_after(Duration::from_millis(50));
            return;
        }
        if let Some(result) = take(&mut self.player_work) {
            match result {
                Ok((url, token, preferences)) => {
                    let reused = self.player.as_mut().is_some_and(|player| {
                        player.can_reuse_for_url(&url)
                            && player.load_replay(ctx, &url, &token).is_ok()
                    });
                    if !reused {
                        self.player = None;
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
                            Ok(player) => self.player = Some(player),
                            Err(error) => self.player_error = Some(error),
                        }
                    }
                    self.loaded = self.player.as_ref().map(|_| target.video.key());
                    self.seek = None;
                }
                Err(error) => {
                    self.player_error = Some(error.message);
                    self.loaded = None;
                }
            }
        } else if self.loaded.as_deref() != Some(target.video.key().as_str())
            && self.player_work.is_none()
            && self.player_error.is_none()
        {
            let (video, seconds, autoplay) =
                (target.video.clone(), target.seconds, target.autoplay);
            self.player_work = Some(spawn(ctx, move |access| {
                let url = competitors::player_url(access, &video, seconds, autoplay)?;
                Ok((url, access.clone(), Preferences::load()))
            }));
        }
        if let Some(player) = &mut self.player {
            if let Err(error) = player.set_bounds(rect, ctx.pixels_per_point()) {
                self.player_error = Some(error);
            }
            player.set_visible(self.loaded.is_some());
            if let Some(command) = self.seek.take() {
                if let Err(error) = player.command(command) {
                    self.player_error = Some(error);
                }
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
            .is_none_or(|(key, _, _)| Some(key) != self.pulls_key().as_ref())
        {
            ui.label(RichText::new("Loading pulls…").color(MUTED));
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
                }
                ui.add_space(8.0);
                ui.hyperlink_to(RichText::new("Raider.IO").small(), "https://raider.io");
                ui.label(RichText::new("Pulls from").small().color(MUTED));
            });
        });
    }

    /// Every stream that has video in the loaded tier, in the order the
    /// server lists them on each pull.
    fn streams(&self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        let Some((_, pulls, _)) = self.pulls.as_ref() else {
            return names;
        };
        for video in pulls
            .bosses
            .iter()
            .flat_map(|boss| &boss.pulls)
            .flat_map(|pull| &pull.videos)
        {
            if !names.contains(&video.pov) {
                names.push(video.pov.clone());
            }
        }
        names
    }

    fn draw_stream_picker(&mut self, ui: &mut egui::Ui) {
        let streams = self.streams();
        let current = self
            .pov
            .clone()
            .filter(|pov| streams.contains(pov))
            .or_else(|| streams.first().cloned());
        let Some(current) = current else {
            ui.add_enabled(
                false,
                egui::Button::new("No videos").min_size(egui::vec2(160.0, 0.0)),
            );
            return;
        };
        let mut picked = None;
        dropdown(ui, "competitor-pov", RichText::new(&current), 160.0, |ui| {
            for name in &streams {
                if ui.selectable_label(*name == current, name).clicked() {
                    picked = Some(name.clone());
                }
            }
        });
        let Some(pov) = picked.filter(|pov| *pov != current) else {
            return;
        };
        // The new stream opens at the same moment of the fight.
        let at = self.fight_ms().unwrap_or(0);
        self.pov = Some(pov);
        self.player_error = None;
        if let Some((_, pull)) = self
            .selected_pull()
            .map(|(index, pull)| (index, pull.clone()))
        {
            self.seek_to(&pull, at, true);
        }
    }

    fn draw_video(&mut self, ui: &mut egui::Ui, height: f32) {
        let width = ui.available_width();
        let video_height = (width * 9.0 / 16.0).min(height - 230.0).max(200.0);
        let (rect, _) =
            ui.allocate_exact_size(egui::vec2(width, video_height), egui::Sense::hover());
        ui.painter()
            .rect_filled(rect, 5.0, Color32::from_rgb(10, 12, 16));
        let selected = self
            .selected_pull()
            .map(|(index, pull)| (index, pull.clone()));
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
        let boss_name = self
            .selection()
            .map(|(_, boss)| boss.name.clone())
            .unwrap_or_default();
        let show = self.show();
        ui.add_space(8.0);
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
                                .color(pull_color(&pull)),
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
                        if ui
                            .add_enabled(next.is_some(), egui::Button::new("Next pull"))
                            .clicked()
                        {
                            self.select(next.unwrap_or(index), true);
                        }
                        if ui
                            .add_enabled(previous.is_some(), egui::Button::new("Previous pull"))
                            .clicked()
                        {
                            self.select(previous.unwrap_or(index), true);
                        }
                    });
                });
            });
        ui.add_space(8.0);
        self.draw_notes(ui, &pull);
    }

    fn draw_notes(&mut self, ui: &mut egui::Ui, pull: &Pull) {
        let Some((_, notes, _)) = self
            .notes
            .as_ref()
            .filter(|(key, _, _)| Some(key) == self.notes_key().as_ref())
        else {
            return;
        };
        let notes: BossNotes = notes.clone();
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
                        let boxed = egui::vec2(0.0, CONTROL_ROW - 2.0);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.note_time)
                                .hint_text("1:20")
                                .desired_width(52.0)
                                .min_size(boxed)
                                .vertical_align(egui::Align::Center),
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
                            egui::TextEdit::singleline(&mut self.note_text)
                                .hint_text("Note")
                                .char_limit(boss_timeline::MAX_NOTE_TEXT)
                                .desired_width(f32::INFINITY)
                                .min_size(boxed)
                                .vertical_align(egui::Align::Center),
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
            *notes = next.clone();
        }
        self.notes_save = Some(next);
        self.notes_error = None;
    }

    fn draw_setup(&mut self, ui: &mut egui::Ui) {
        let saving = self.setup_work.as_ref().is_some_and(|(_, saving)| *saving);
        let Some(setup) = self.setup.as_mut() else {
            match &self.setup_error {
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
        };
        let section = |ui: &mut egui::Ui, title: &str| {
            ui.add_space(6.0);
            ui.label(RichText::new(title).small().strong().color(MUTED));
            ui.add_space(2.0);
        };
        let mut save = false;
        let mut cancel = false;
        egui::ScrollArea::vertical()
            .id_salt("competitor-setup")
            .auto_shrink([false, false])
            .max_height(ui.available_height() - 48.0)
            .show(ui, |ui| {
                section(ui, "GUILDS");
                let mut remove_guild = None;
                for (index, guild) in setup.guilds.iter_mut().enumerate() {
                    egui::Frame::new()
                        .fill(Color32::from_rgb(29, 32, 38))
                        .corner_radius(5.0)
                        .inner_margin(egui::Margin::symmetric(12, 8))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut guild.name)
                                        .hint_text("Name")
                                        .desired_width(140.0)
                                        .char_limit(40),
                                );
                                let region = RichText::new(guild.region.to_uppercase());
                                dropdown(ui, ("competitor-region", index), region, 60.0, |ui| {
                                    for region in competitors::REGIONS {
                                        ui.selectable_value(
                                            &mut guild.region,
                                            region.to_string(),
                                            region.to_uppercase(),
                                        );
                                    }
                                });
                                ui.add(
                                    egui::TextEdit::singleline(&mut guild.realm)
                                        .hint_text("Realm")
                                        .desired_width(140.0)
                                        .char_limit(64),
                                );
                                ui.add(
                                    egui::TextEdit::singleline(&mut guild.guild)
                                        .hint_text("Guild on Raider.IO")
                                        .desired_width(160.0)
                                        .char_limit(40),
                                );
                                ui.checkbox(&mut guild.visible, "Show");
                                if ui.button("Remove").clicked() {
                                    remove_guild = Some(index);
                                }
                            });
                            let mut remove_pov = None;
                            for (number, pov) in guild.povs.iter_mut().enumerate() {
                                ui.horizontal(|ui| {
                                    ui.add_space(16.0);
                                    ui.add(
                                        egui::TextEdit::singleline(&mut pov.name)
                                            .hint_text("Stream name")
                                            .desired_width(124.0)
                                            .char_limit(40),
                                    );
                                    ui.add(
                                        egui::TextEdit::singleline(&mut pov.twitch)
                                            .hint_text("Twitch name")
                                            .desired_width(140.0)
                                            .char_limit(25),
                                    );
                                    ui.add(
                                        egui::TextEdit::singleline(&mut pov.youtube)
                                            .hint_text("YouTube channel id (UC…)")
                                            .desired_width(220.0)
                                            .char_limit(24),
                                    );
                                    if ui.small_button("Remove").clicked() {
                                        remove_pov = Some(number);
                                    }
                                });
                            }
                            if let Some(number) = remove_pov {
                                guild.povs.remove(number);
                            }
                            ui.horizontal(|ui| {
                                ui.add_space(16.0);
                                if ui.small_button("Add stream").clicked() {
                                    guild.povs.push(competitors::Pov::default());
                                }
                            });
                        });
                    ui.add_space(4.0);
                }
                if let Some(index) = remove_guild {
                    setup.guilds.remove(index);
                }
                if setup.guilds.len() < 32 && ui.button("Add guild").clicked() {
                    setup.add_guild();
                }
                if !setup.tiers.is_empty() {
                    section(ui, "TIERS");
                    ui.horizontal_wrapped(|ui| {
                        for tier in &mut setup.tiers {
                            let mut shown = !tier.hidden;
                            if ui.checkbox(&mut shown, &tier.name).changed() {
                                tier.hidden = !shown;
                            }
                        }
                    });
                }
                section(ui, "SHOW");
                ui.horizontal_wrapped(|ui| {
                    for (label, on) in setup.show.switches() {
                        ui.checkbox(on, label);
                    }
                });
            });
        let problem = setup.problem();
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            save = ui
                .add_enabled(!saving && problem.is_none(), egui::Button::new("Save"))
                .clicked();
            cancel = ui
                .add_enabled(!saving, egui::Button::new("Cancel"))
                .clicked();
            if let Some(message) = problem.or_else(|| self.setup_error.clone()) {
                ui.label(RichText::new(message).small().color(ERROR));
            }
        });
        if save {
            let next = setup.clone();
            self.setup_error = None;
            self.setup_work = Some((
                spawn(ui.ctx(), move |access| {
                    competitors::save_setup(access, &next)
                }),
                true,
            ));
        }
        if cancel {
            self.setup_open = false;
            self.setup = None;
            self.setup_error = None;
        }
    }

    fn draw_rail(&mut self, ui: &mut egui::Ui) {
        let Some((_, pulls, _)) = &self.pulls else {
            return;
        };
        let bosses: Vec<(u64, String, usize, Option<String>)> = pulls
            .bosses
            .iter()
            .map(|boss| {
                (
                    boss.encounter,
                    boss.name.clone(),
                    boss.pulls.len(),
                    boss.killed().map(|kill| day(kill.start_ms)),
                )
            })
            .collect();
        ui.label(RichText::new("BOSSES").small().strong().color(MUTED));
        ui.add_space(4.0);
        let mut chosen = None;
        for (encounter, name, count, kill) in &bosses {
            let selected = self.boss == Some(*encounter);
            let response = egui::Frame::new()
                .fill(if selected {
                    Color32::from_rgb(42, 46, 55)
                } else {
                    Color32::TRANSPARENT
                })
                .corner_radius(4.0)
                .inner_margin(egui::Margin::symmetric(8, 3))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.set_min_height(BOSS_ROW - 6.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(name).color(if *count == 0 { MUTED } else { TEXT }));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if let Some(kill) = kill {
                                ui.label(RichText::new(kill).small().color(KILL));
                            }
                            ui.label(RichText::new(format!("{count} pulls")).small().color(MUTED));
                        });
                    });
                })
                .response
                .interact(egui::Sense::click());
            if response.clicked() && *count > 0 {
                chosen = Some(*encounter);
            }
        }
        if let Some(encounter) = chosen {
            if self.boss != Some(encounter) {
                self.boss = Some(encounter);
                self.open_boss_default();
            }
        }
        ui.add_space(10.0);
        let Some((_, boss)) = self.selection() else {
            return;
        };
        let rows: Vec<Pull> = boss.pulls.clone();
        let encounter = boss.encounter;
        let best = boss.best();
        let kill = boss.killed().map(|_| rows.len() - 1);
        let show = self.show();
        let nights = if show.nights {
            nights(&rows)
        } else {
            Vec::new()
        };
        let selected_index = self.selected_pull().map(|(index, _)| index);
        let mut jump = None;
        let mut night_jump = false;
        let both = rows.iter().any(|pull| pull.videos.is_empty())
            && rows.iter().any(|pull| !pull.videos.is_empty());
        if !both {
            self.video_filter = VideoFilter::All;
        }
        let mut filter = self.video_filter;
        // One fixed-height row, every control the same height and centred on it.
        let row = egui::vec2(ui.available_width(), HEADER_ROW);
        ui.allocate_ui_with_layout(
            row,
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_min_size(row);
                ui.spacing_mut().interact_size.y = HEADER_ROW - 2.0;
                ui.spacing_mut().button_padding = egui::vec2(8.0, 2.0);
                ui.label(RichText::new("PULLS").small().strong().color(MUTED));
                if both {
                    dropdown(
                        ui,
                        "competitor-video-filter",
                        RichText::new(filter.label()).small(),
                        96.0,
                        |ui| {
                            for (choice, label) in VideoFilter::ALL {
                                ui.selectable_value(&mut filter, choice, label);
                            }
                        },
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(kill) = kill {
                        if ui.button(RichText::new("Kill").small()).clicked() {
                            jump = Some(kill);
                        }
                    }
                    if let Some(best) = best.filter(|best| Some(*best) != kill && show.progress) {
                        if ui.button(RichText::new("Best").small()).clicked() {
                            jump = Some(best);
                        }
                    }
                    if nights.len() > 1 {
                        let current = selected_index
                            .and_then(|index| {
                                nights.iter().rev().find(|(_, first)| *first <= index)
                            })
                            .map_or_else(|| "Night".to_string(), |(label, _)| label.clone());
                        dropdown(
                            ui,
                            "competitor-night",
                            RichText::new(current).small(),
                            110.0,
                            |ui| {
                                for (label, first) in &nights {
                                    if ui.selectable_label(false, label).clicked() {
                                        jump = Some(*first);
                                        night_jump = true;
                                    }
                                }
                            },
                        );
                    }
                });
            },
        );
        if filter != self.video_filter {
            self.video_filter = filter;
            self.scroll_to = self.selected_pull().map(|(index, _)| index);
        }
        let visible: Vec<usize> = (0..rows.len())
            .filter(|index| self.video_filter.keeps(&rows[*index]))
            .collect();
        ui.add_space(4.0);
        ui.separator();
        let selected = self.selected_pull().map(|(index, _)| index);
        let mut area = egui::ScrollArea::vertical()
            .id_salt(("competitor-pulls", encounter))
            .auto_shrink([false, false])
            .max_height(ui.available_height().max(120.0));
        if let Some(index) = self.scroll_to.take() {
            // Center the chosen pull; rows are fixed height, so 500+ stay cheap.
            let row = visible.partition_point(|shown| *shown < index);
            let above = if std::mem::take(&mut self.scroll_top) {
                0.0
            } else {
                4.0
            };
            let offset = (row as f32 * PULL_ROW - above * PULL_ROW).max(0.0);
            area = area.vertical_scroll_offset(offset);
        }
        let mut clicked = None;
        area.show_rows(ui, PULL_ROW, visible.len(), |ui, range| {
            for index in range.map(|row| visible[row]) {
                let pull = &rows[index];
                let on = selected == Some(index);
                let (rect, response) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width(), PULL_ROW),
                    egui::Sense::click(),
                );
                let painter = ui.painter();
                if on {
                    painter.rect_filled(rect, 3.0, SELECTED);
                    painter.rect_filled(
                        egui::Rect::from_min_size(rect.min, egui::vec2(3.0, rect.height())),
                        1.0,
                        ACCENT,
                    );
                } else if response.hovered() {
                    painter.rect_filled(rect, 3.0, Color32::from_rgb(38, 42, 50));
                }
                let y = rect.center().y;
                let font = egui::FontId::proportional(13.0);
                painter.text(
                    egui::pos2(rect.left() + 10.0, y),
                    egui::Align2::LEFT_CENTER,
                    format!("#{}", index + 1),
                    font.clone(),
                    MUTED,
                );
                if show.progress || pull.kill {
                    painter.text(
                        egui::pos2(rect.left() + 58.0, y),
                        egui::Align2::LEFT_CENTER,
                        pull.progress(),
                        font.clone(),
                        pull_color(pull),
                    );
                }
                if show.duration {
                    painter.text(
                        egui::pos2(rect.right() - 70.0, y),
                        egui::Align2::RIGHT_CENTER,
                        clock(pull.duration_seconds()),
                        font.clone(),
                        TEXT,
                    );
                }
                if show.time {
                    let time = crate::stream_time::pull_start_time(pull.start_ms)
                        .map(|(at, _)| format!("{:02}:{:02}", at.hour(), at.minute()))
                        .unwrap_or_default();
                    painter.text(
                        egui::pos2(rect.right() - 8.0, y),
                        egui::Align2::RIGHT_CENTER,
                        time,
                        font,
                        MUTED,
                    );
                }
                if pull.videos.is_empty() {
                    response.clone().on_hover_text("No video");
                }
                if response.clicked() {
                    clicked = Some(index);
                }
            }
        });
        if jump.is_some_and(|index| !self.video_filter.keeps(&rows[index])) {
            // A jump to a pull the filter hides shows every pull again.
            self.video_filter = VideoFilter::All;
        }
        if let Some(index) = jump.or(clicked) {
            self.select(index, true);
            self.scroll_top = night_jump;
            if clicked.is_some() {
                self.scroll_to = None;
            }
        }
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
                      "videos": [{ "pov": "Team stream", "provider": "youtube", "id": "7GfnGVMNexI", "seconds": 2689 }] } ] }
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
        ui.adopt_pulls(key, pulls());
        ui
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
            ("youtube/7GfnGVMNexI", 2694.0, false)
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
            Some("Team stream")
        );
        ui.pov = Some("Raider".into());
        assert_eq!(
            ui.video_of(&pull).map(|video| video.key()),
            Some("twitch/2617000001".into())
        );
        pull.videos.truncate(1);
        assert_eq!(
            ui.video_of(&pull).map(|video| video.pov.as_str()),
            Some("Team stream")
        );
    }

    #[test]
    fn switched_off_notes_are_never_read() {
        let mut ui = opened();
        assert!(ui.notes_key().is_some());
        ui.overview = Some(Overview {
            show: Show {
                notes: false,
                ..Show::default()
            },
            ..Overview::default()
        });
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
            nights.iter().map(|(_, first)| *first).collect::<Vec<_>>(),
            [0, 2]
        );
        assert_eq!(nights[0].0, "Thu 3 Sep 08:39");
        assert_eq!(nights[1].0, "Thu 3 Sep 19:25");
        assert_eq!(when(1_788_460_943_743), "Thu 3 Sep, 20:42 CEST");
    }
}
