use std::{
    collections::{HashSet, VecDeque},
    rc::Rc,
    sync::mpsc,
    time::{Duration, Instant},
};

use eframe::egui::{self, Color32, RichText};

use crate::{
    discord_auth, presence,
    stream_player::StreamPlayer,
    stream_preferences::Preferences,
    streams::{self, Provider, Snapshot, Status, Stream, Vod},
};

fn record_provider_window_result(result: Result<(), String>) {
    if result.is_err()
        && std::env::var_os("BRICK_PROVIDER_DIAGNOSTICS").is_some_and(|value| value == "1")
    {
        // No provider error, URL, grant, or account value enters diagnostics.
        eprintln!("Brick viewing sign-in: native window unavailable");
    }
}

const REFRESH: Duration = Duration::from_secs(5);
/// How long a player may take to open before Brick tries again.
const PREPARATION_LIMIT: Duration = Duration::from_secs(30);
const MAX_STALE: Duration = Duration::from_secs(90);
const MUTED: Color32 = Color32::from_rgb(159, 169, 184);
const LIVE: Color32 = Color32::from_rgb(69, 211, 127);
const MEMBER_ROW_HEIGHT: f32 = 34.0;

enum Action {
    Refresh,
    RefreshNow,
    Save(Provider, String),
    Remove(Provider),
    Recordings,
    RecordingChecks,
    RemoveRecording(Provider, String),
}
enum ResultData {
    Snapshot(Snapshot),
    Saved,
    Removed,
    Recordings(streams::Recordings),
    RecordingChecks(streams::Recordings),
    RecordingRemoved(Provider, String),
}
type WorkResult = Result<ResultData, streams::Error>;
type PlayerResult = Result<(String, crate::guild::Access, Option<Preferences>), streams::Error>;

pub struct StreamsUi {
    youtube: crate::youtube_account_ui::YoutubeUi,
    twitch: crate::twitch_account_ui::TwitchUi,
    pending_provider_login: VecDeque<Provider>,
    provider_sessions: Rc<crate::stream_player::ProviderSessions>,
    provider_user_id: Option<String>,
    viewing_notice: Option<String>,
    viewing_open: bool,
    snapshot: Option<Rc<Snapshot>>,
    received_at: Option<Instant>,
    last_attempt: Option<Instant>,
    work: Option<mpsc::Receiver<WorkResult>>,
    refreshing_now: bool,
    selected: Option<Stream>,
    focused: Option<(String, String)>,
    recordings_open: bool,
    competitors_open: bool,
    competitors: crate::competitors_ui::CompetitorsUi,
    /// The Bookmarks page, and the signed-in member's own book behind it.
    bookmarks_open: bool,
    bookmarks_page: crate::bookmarks_ui::BookmarksUi,
    bookmarks: crate::bookmarks::Store,
    bookmarks_account: Option<(String, String)>,
    /// A bookmark on a guild VOD, waiting for the VOD list to open it from.
    bookmark_wanted: Option<crate::bookmarks::Bookmark>,
    recordings: Option<Rc<Vec<Vod>>>,
    recordings_library: crate::recordings_ui::Library,
    recordings_attempted: bool,
    recordings_retry_at: Option<Instant>,
    loading_recordings: bool,
    loading_recording_checks: bool,
    recording_checks: crate::recording_filter::Filter,
    recording_peer: crate::review_ui::ReviewUi,
    preparation_peer: crate::review_ui::ReviewUi,
    preparation: crate::recording_preparation::Preparation,
    preparation_catalog: Rc<Vec<Stream>>,
    preparation_candidates: crate::recording_preparation::CandidateList,
    can_delete_recordings: bool,
    confirm_remove_recording: Option<Vod>,
    pov_revision: u64,
    pov_cache_key: Option<(u64, Option<(i64, i64)>, String)>,
    pov_cache: Vec<Stream>,
    player: Option<StreamPlayer>,
    comparison: Option<crate::review_compare_ui::Comparison>,
    player_switch_pending: bool,
    preferences: Option<Preferences>,
    player_work: Option<mpsc::Receiver<PlayerResult>>,
    player_preparing_since: Option<Instant>,
    player_attempted: bool,
    player_retries: u8,
    player_retry_at: Option<Instant>,
    player_rect: Option<egui::Rect>,
    /// Brick's window shows another tab (see `set_away`).
    away: bool,
    player_error: Option<String>,
    notice: Option<String>,
    notice_provider: Option<Provider>,
    edit_open: bool,
    drafts: [String; 2],
    confirm_remove: Option<Provider>,
    review: crate::review_ui::ReviewUi,
    warmup: crate::review_ui::ReviewUi,
}

impl Default for StreamsUi {
    fn default() -> Self {
        let review = crate::review_ui::ReviewUi::default();
        let warmup = review.metadata_peer();
        let recording_peer = review.metadata_peer();
        let preparation_peer = review.preparation_peer();
        Self {
            youtube: Default::default(),
            twitch: Default::default(),
            pending_provider_login: VecDeque::new(),
            provider_sessions: Rc::new(Default::default()),
            provider_user_id: None,
            viewing_notice: None,
            viewing_open: false,
            snapshot: None,
            received_at: None,
            last_attempt: None,
            work: None,
            refreshing_now: false,
            selected: None,
            focused: None,
            recordings_open: false,
            competitors_open: false,
            competitors: Default::default(),
            bookmarks_open: false,
            bookmarks_page: Default::default(),
            bookmarks: Default::default(),
            bookmarks_account: None,
            bookmark_wanted: None,
            recordings: None,
            recordings_library: crate::recordings_ui::Library::default(),
            recordings_attempted: false,
            recordings_retry_at: None,
            loading_recordings: false,
            loading_recording_checks: false,
            recording_checks: Default::default(),
            recording_peer,
            preparation_peer,
            preparation: Default::default(),
            preparation_catalog: Rc::default(),
            preparation_candidates: Default::default(),
            can_delete_recordings: false,
            confirm_remove_recording: None,
            pov_revision: 0,
            pov_cache_key: None,
            pov_cache: Vec::new(),
            player: None,
            comparison: None,
            player_switch_pending: false,
            preferences: None,
            player_work: None,
            player_preparing_since: None,
            player_attempted: false,
            player_retries: 0,
            player_retry_at: None,
            player_rect: None,
            away: false,
            player_error: None,
            notice: None,
            notice_provider: None,
            edit_open: false,
            drafts: [String::new(), String::new()],
            confirm_remove: None,
            review,
            warmup,
        }
    }
}

impl StreamsUi {
    pub fn profiles_changed(&mut self) {
        self.last_attempt = None;
        self.recordings_attempted = false;
    }

    pub fn reviewing(&self) -> bool {
        self.review.active() && !self.recordings_open && !self.competitors_open
    }

    pub fn fullscreen(&self) -> bool {
        (self.competitors_open && self.competitors.fullscreen())
            || self
                .player
                .as_ref()
                .is_some_and(StreamPlayer::is_fullscreen)
            || self
                .comparison
                .as_ref()
                .is_some_and(|comparison| comparison.fullscreen())
    }

    pub fn draw_fullscreen(&mut self, ui: &mut egui::Ui) {
        // Let a fullscreen pull menu consume Escape before closing the video.
        let mut exit = !egui::Popup::is_any_open(ui.ctx())
            && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        if self.competitors_open {
            ui.horizontal(|ui| {
                exit |= ui
                    .add_sized(
                        egui::vec2(128.0, 32.0),
                        egui::Button::new("Exit fullscreen"),
                    )
                    .clicked();
            });
            let rect = ui.available_rect_before_wrap();
            ui.painter().rect_filled(rect, 0.0, Color32::BLACK);
            self.competitors.draw_fullscreen(rect, exit);
            return;
        }
        let mut command = None;
        egui::Frame::new()
            .inner_margin(egui::Margin::symmetric(12, 4))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().interact_size.y = 32.0;
                ui.horizontal(|ui| {
                    exit |= ui
                        .add_sized(
                            egui::vec2(128.0, 32.0),
                            egui::Button::new("Exit fullscreen"),
                        )
                        .clicked();
                    if self.review.active() {
                        let width = ui.available_width().min(420.0);
                        ui.allocate_ui_with_layout(
                            egui::vec2(width, 32.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                command = self.review.draw_fullscreen_navigation(ui);
                            },
                        );
                    }
                    let expanded = self
                        .comparison
                        .as_ref()
                        .and_then(|comparison| comparison.expanded_stream())
                        .or(self.selected.as_ref());
                    if let Some(stream) = expanded {
                        ui.add_sized(
                            egui::vec2(ui.available_width().max(0.0), 32.0),
                            egui::Label::new(format!(
                                "{} · {}",
                                stream.name,
                                stream.provider.label()
                            ))
                            .truncate(),
                        );
                    }
                });
            });
        // Dispatch before either fullscreen branch: comparison maps the primary
        // pull into both recordings, including when its secondary is expanded.
        if let Some(command) = command {
            if let Some(comparison) = &mut self.comparison {
                comparison.command(command, &self.review);
            } else if let Some(player) = &mut self.player {
                if let Err(error) = player.command(command) {
                    self.player_error = Some(error);
                }
            }
        }
        let rect = ui.available_rect_before_wrap();
        ui.painter().rect_filled(rect, 0.0, Color32::BLACK);
        if let Some(comparison) = self
            .comparison
            .as_mut()
            .filter(|comparison| comparison.fullscreen())
        {
            self.player_rect = comparison.fullscreen_rect(rect, exit);
            return;
        }
        self.player_rect = Some(rect);
        if let Some(player) = &mut self.player {
            if exit {
                player.exit_fullscreen();
            }
            if self.review.active() {
                let state = player.playback_state();
                self.review.observe_provider_playback(&state);
                if let Some(command) = self.review.pause_at_pull_end(&state) {
                    if let Some(comparison) = &mut self.comparison {
                        comparison.command(command, &self.review);
                    } else if let Err(error) = player.command(command) {
                        self.player_error = Some(error);
                    }
                }
            }
        }
    }

    pub fn clear(&mut self) {
        self.provider_sessions.close();
        *self = Self::default();
    }

    /// A personal viewing context is reusable only for the same authenticated
    /// Brick account, including when a routine renewal temporarily hides it.
    pub(crate) fn bind_provider_account(&mut self, user_id: &str) {
        if self.provider_user_id.as_deref() != Some(user_id) {
            self.clear();
            self.provider_user_id = Some(user_id.to_owned());
            self.provider_sessions =
                Rc::new(crate::stream_player::ProviderSessions::for_account(user_id));
        }
    }

    /// A member's bookmarks belong to their account in one guild, where
    /// that guild's server keeps them.
    pub(crate) fn bind_bookmarks(&mut self, user_id: &str, guild_id: &str) {
        let account = (user_id.to_owned(), guild_id.to_owned());
        if self.bookmarks_account.as_ref() != Some(&account) {
            self.bookmarks_account = Some(account);
            self.bookmarks = crate::bookmarks::Store::for_account(user_id, guild_id);
            // The page's open list and its copy of the book were the last account's.
            self.bookmarks_page = Default::default();
            self.bookmark_wanted = None;
            self.competitors.set_bookmarks(self.bookmarks.clone());
            self.review.set_bookmarks(self.bookmarks.clone());
        }
    }

    #[cfg(test)]
    pub(crate) fn personal_provider_sessions(&self) -> Rc<crate::stream_player::ProviderSessions> {
        self.provider_sessions.clone()
    }

    /// Clear every guild-specific view/worker while retaining personal viewing
    /// identity only when the caller has confirmed the same Brick account.
    pub(crate) fn clear_for_guild_switch(&mut self) {
        let sessions = self.provider_sessions.clone();
        let user_id = self.provider_user_id.clone();
        // Kept until `bind_bookmarks` names the next account and guild.
        let bookmarks = self.bookmarks.clone();
        let bookmarks_account = self.bookmarks_account.clone();
        self.stop_player();
        *self = Self {
            provider_sessions: sessions,
            provider_user_id: user_id,
            bookmarks: bookmarks.clone(),
            bookmarks_account,
            ..Self::default()
        };
        self.competitors.set_bookmarks(bookmarks.clone());
        self.review.set_bookmarks(bookmarks);
    }

    pub(crate) fn tick_guild_switch(&mut self, ctx: &egui::Context) {
        self.provider_sessions.tick(ctx);
        if let Some(error) = self.provider_sessions.error() {
            self.viewing_notice = Some(error);
        }
        if self.provider_sessions.login_open() {
            crate::stream_player::pump_events();
            #[cfg(target_os = "linux")]
            ctx.request_repaint_after(Duration::from_millis(33));
        }
        #[cfg(not(target_os = "linux"))]
        let _ = ctx;
    }

    /// Whether Brick's window shows another tab. The players then rest
    /// (`rest_player`) and do not close as they do when the window is hidden.
    pub(crate) fn set_away(&mut self, away: bool) {
        self.away = away;
    }

    pub fn stop_player(&mut self) {
        self.comparison = None;
        self.review.set_comparing(false);

        self.player = None;
        self.player_switch_pending = false;
        self.player_work = None;
        self.player_preparing_since = None;
        self.player_attempted = false;
        self.player_retries = 0;
        self.player_retry_at = None;
        self.player_rect = None;
    }

    /// Keep the provider player alive across a stream, POV or tab change.
    /// Building a WebView2 player blocks the UI thread until its browser is
    /// ready, so a reusable player is paused and hidden here, then navigated
    /// to the next stream (see `update_primary_player`) instead of rebuilt.
    /// Microsoft's WebView2 guidance: reuse one environment and its views
    /// rather than creating new ones.
    fn park_player(&mut self) {
        self.comparison = None;
        self.review.set_comparing(false);
        if let Some(player) = self
            .player
            .as_mut()
            .filter(|player| player.can_reuse_for_replay())
        {
            let _ = player.command(crate::stream_player::PlaybackCommand::Pause);
            player.set_visible(false);
            self.player_switch_pending = true;
        } else {
            self.player = None;
            self.player_switch_pending = false;
        }
        self.player_work = None;
        self.player_preparing_since = None;
        self.player_attempted = false;
        self.player_retries = 0;
        self.player_retry_at = None;
        self.player_rect = None;
    }

    /// The member opened another tab of Brick. As inside this tab, a player
    /// that can be reused is paused and hidden and its browser view serves the
    /// stream they come back to (see `park_player`); only the stream itself is
    /// asked for again. The view stays in memory until Brick's window is
    /// hidden, which closes it as before. Called every frame they are away.
    fn rest_player(&mut self) {
        // Kept only while its page is quiet (`may_stay_hidden`). Any other
        // player is closed, as leaving this tab closed every player before.
        let keep = self.player.as_ref().is_some_and(|player| {
            player.can_reuse_for_replay() && player.may_stay_hidden(self.player_switch_pending)
        });
        if !keep {
            self.stop_player();
            return;
        }
        if !self.player_switch_pending {
            self.park_player();
            return;
        }
        // Parked already. Forget what was started for the stream on screen,
        // as `park_player` does, without sending Pause again every frame.
        self.comparison = None;
        self.review.set_comparing(false);
        if let Some(player) = &self.player {
            player.set_visible(false);
        }
        self.player_work = None;
        self.player_preparing_since = None;
        self.player_attempted = false;
        self.player_retries = 0;
        self.player_retry_at = None;
        self.player_rect = None;
    }

    fn leave_unavailable_comparison(&mut self) {
        if self
            .comparison
            .as_ref()
            .is_some_and(|comparison| comparison.unavailable_for_review(&self.review))
        {
            if let Some(comparison) = self.comparison.take() {
                comparison.leave(self.player.as_mut(), &self.review);
            }
            self.review.set_comparing(false);
        }
    }

    fn recover_player(&mut self, error: String) {
        if !self.player_switch_pending {
            if let Some(player) = &self.player {
                self.review
                    .prepare_player_recovery(&player.playback_state());
            }
        }

        self.player = None;
        self.player_work = None;
        self.player_preparing_since = None;
        self.player_switch_pending = false;
        self.player_attempted = true;
        if self.player_retries == 0 {
            self.player_retries = 1;
            self.player_retry_at = Some(Instant::now() + Duration::from_secs(1));
            self.player_error = None;
        } else {
            self.player_retry_at = None;
            self.player_error = Some(error);
        }
    }

    fn preparation_expired(&mut self, now: Instant) -> bool {
        let started = self.player_preparing_since.get_or_insert(now);
        now.saturating_duration_since(*started) >= PREPARATION_LIMIT
    }

    fn finish_recording_review(&mut self) {
        // Review can also end during tick (tab switch or hiding Brick).
        // A saved VOD is never a live-stream selection.
        if !self.review.active()
            && self
                .selected
                .as_ref()
                .is_some_and(|stream| stream.recording_id.is_some())
        {
            self.recordings_open = true;
            self.selected = None;
            self.focused = None;
            self.player_error = None;
            self.stop_player();
        }
    }

    pub fn tick(&mut self, ctx: &egui::Context, authorized: bool, active: bool) -> bool {
        if !authorized {
            self.clear();
            return false;
        }
        if !active {
            if self.away {
                self.rest_player();
            } else {
                self.stop_player();
            }
            if self.away && self.competitors_open {
                self.competitors.rest(ctx);
            } else {
                self.competitors.stop();
            }
        }
        if active && self.competitors_open {
            self.competitors.tick(ctx);
        }
        self.tick_guild_switch(ctx);
        self.twitch.tick(ctx);
        if self.youtube.tick(
            ctx,
            self.snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.own_youtube_channel.as_ref()),
        ) && self.work.is_none()
        {
            self.start(ctx, Action::Refresh);
        }
        if self.received_at.is_some_and(|at| at.elapsed() >= MAX_STALE) {
            self.pov_revision = self.pov_revision.wrapping_add(1);
            self.snapshot = None;
            if !self
                .selected
                .as_ref()
                .is_some_and(|s| s.recording_id.is_some())
            {
                self.selected = None;
                self.stop_player();
            }
            self.received_at = None;
            self.notice = Some("Live status couldn't be verified. Reconnecting…".into());
            self.notice_provider = None;
        }
        if let Some(rx) = &self.work {
            let result = match rx.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some(Err("Stream request stopped. Try again.".to_string().into()))
                }
                Err(mpsc::TryRecvError::Empty) => None,
            };
            if let Some(result) = result {
                self.work = None;
                match result {
                    Ok(ResultData::Snapshot(mut snapshot)) => {
                        snapshot.streams.sort_by_cached_key(|stream| {
                            (
                                crate::profile::role_order(stream.raid_role),
                                stream.name.to_lowercase(),
                                stream.user_id.clone(),
                                stream.provider.key(),
                                stream.channel_id.clone(),
                            )
                        });
                        self.pov_revision = self.pov_revision.wrapping_add(1);
                        if let Some(selected) =
                            self.selected.as_ref().filter(|s| s.recording_id.is_none())
                        {
                            let current = snapshot
                                .streams
                                .iter()
                                .find(|stream| {
                                    stream.user_id == selected.user_id
                                        && stream.channel_id == selected.channel_id
                                        && stream.provider == selected.provider
                                        && (self.review.active() || stream.status == Status::Live)
                                })
                                .cloned();
                            if current.is_none() {
                                self.stop_player();
                            }
                            self.selected = current;
                        }
                        self.snapshot = Some(Rc::new(snapshot));
                        self.received_at = Some(Instant::now());
                    }
                    Ok(ResultData::Saved) => {
                        self.notice = None;
                        self.start(ctx, Action::Refresh);
                    }
                    Ok(ResultData::Removed) => {
                        self.confirm_remove = None;
                        self.start(ctx, Action::Refresh);
                    }
                    Ok(ResultData::Recordings(recordings)) => {
                        self.preparation_catalog =
                            Rc::new(recordings.vods.iter().take(8).map(Vod::as_stream).collect());
                        self.recording_checks
                            .catalog_received(recordings.log_checks);
                        self.recordings_retry_at = None;
                        self.pov_revision = self.pov_revision.wrapping_add(1);
                        self.can_delete_recordings = recordings.can_delete_recordings;
                        if !self.can_delete_recordings {
                            self.confirm_remove_recording = None;
                        }
                        let missing = self.selected.as_ref().is_some_and(|stream| {
                            stream.recording_id.as_ref().is_some_and(|id| {
                                !recordings.vods.iter().any(|vod| {
                                    vod.id == *id
                                        && vod.provider == stream.provider
                                        && vod.user_id == stream.user_id
                                })
                            })
                        });
                        self.recordings = Some(Rc::new(recordings.vods));
                        if missing {
                            self.selected = None;
                            self.recordings_open = true;
                            self.stop_player();
                            self.notice = Some("This VOD is no longer in Brick.".into());
                        }
                    }
                    Ok(ResultData::RecordingChecks(recordings)) => {
                        self.preparation_catalog =
                            Rc::new(recordings.vods.iter().take(8).map(Vod::as_stream).collect());
                        let checks = recordings.log_checks;
                        // Background results only replenish checks. The catalog
                        // already on screen stays stable until the next load.
                        self.recording_checks.catalog_received(checks);
                    }
                    Ok(ResultData::RecordingRemoved(provider, id)) => {
                        self.apply_recording_removal(&provider, &id);
                        self.notice = Some("VOD removed from Brick.".into());
                    }
                    Err(error) => {
                        if error.access_denied {
                            self.clear();
                            return true;
                        }
                        if self.loading_recordings {
                            self.recordings_retry_at =
                                Some(Instant::now() + Duration::from_secs(60));
                        }
                        // Read failures recover on the normal cadence. Keep action errors
                        // for the form that caused them, without calling attention to Refresh.
                        if !self.loading_recording_checks {
                            self.notice = if self.refreshing_now
                                || self.notice_provider.is_some()
                                || self.confirm_remove_recording.is_some()
                            {
                                Some(error.message)
                            } else {
                                None
                            };
                        }
                    }
                }
            }
        }
        if presence::configured() && self.work.is_none() {
            let refresh = if active {
                REFRESH
            } else {
                Duration::from_secs(60)
            };
            if active && (self.recordings_open || self.review.active()) && self.recordings_due() {
                self.start(ctx, Action::Recordings);
            } else if !(active && self.review.active()) && self.recording_checks.needs_catalog() {
                self.start(ctx, Action::RecordingChecks);
            } else if self.last_attempt.is_none_or(|at| at.elapsed() >= refresh) {
                self.start(ctx, Action::Refresh);
            }
        }
        // One metadata-only observer finds new raid pulls while Brick is idle.
        // No background video decoder is created on the client.
        // The selected review takes over while watching.
        self.preparation_candidates
            .update(crate::recording_preparation::CandidateInputs {
                snapshot: self.snapshot.as_ref(),
                recordings: self.recordings.as_ref(),
                catalog: &self.preparation_catalog,
                visible_indices: self.recordings_library.preparation_candidates(),
                active,
                recordings_open: self.recordings_open,
                selected: self.selected.is_some(),
            });
        let warmup_stream = self
            .snapshot
            .as_ref()
            .filter(|_| !active || (!self.recordings_open && self.selected.is_none()))
            .and_then(|snapshot| {
                self.preparation_candidates
                    .warmup_index
                    .and_then(|index| snapshot.streams.get(index))
            });
        self.warmup.tick(ctx, warmup_stream);
        self.preparation.tick(
            ctx,
            &self.preparation_candidates.streams,
            self.preparation_candidates.visible_count,
            self.preparation_candidates.revision,
            self.selected
                .as_ref()
                .filter(|_| active && !self.recordings_open),
            &mut self.preparation_peer,
        );
        self.recording_checks.tick(
            ctx,
            self.snapshot.as_deref(),
            !(active && (self.review.active() || self.recordings_open)),
            &mut self.recording_peer,
        );
        if self.review.tick(
            ctx,
            self.selected
                .as_ref()
                .filter(|_| active && !self.recordings_open),
        ) && (!self.player_switch_pending || !self.review.active())
        {
            if self.review.active() && self.comparison.is_some() {
                self.player = None;
                self.player_work = None;
                self.player_preparing_since = None;
                self.player_attempted = false;
                self.player_switch_pending = false;
                if let Some(comparison) = &mut self.comparison {
                    comparison.primary_changed();
                }
            } else {
                self.park_player();
            }
        }
        self.finish_recording_review();
        if let Some(player) = &mut self.player {
            player.poll_playback(ctx);
            if self.review.active() {
                if !self.player_switch_pending {
                    // Follow native VOD controls before any pull-boundary check,
                    // including fullscreen frames where the timeline is hidden.
                    self.review
                        .observe_provider_playback(&player.playback_state());
                }
            }
            if crate::stream_player::pump_events() {
                // More was waiting than one frame takes: come back at the
                // visible player's pace, also while this one rests.
                ctx.request_repaint_after(Duration::from_millis(33));
            }
        }
        if let Some(error) = self.player.as_ref().and_then(StreamPlayer::failure) {
            self.recover_player(error);
        }

        self.leave_unavailable_comparison();
        if let Some(comparison) = &mut self.comparison {
            comparison.tick(
                ctx,
                self.player.as_mut().filter(|_| !self.player_switch_pending),
                &mut self.review,
            );
        }
        self.leave_unavailable_comparison();
        false
    }

    fn recordings_due(&self) -> bool {
        !self.recordings_attempted
            || self
                .recordings_retry_at
                .is_some_and(|at| Instant::now() >= at)
    }

    pub fn repaint_after(&self, active: bool) -> Duration {
        // On Linux the frame loop is what runs GTK for the player's WebKit
        // view (`pump_events`, at most eight events a frame) and what times
        // `poll_playback`'s queued commands, retries and seek checks. A parked
        // player depends on both until its Pause has reached the page and the
        // page has reported it paused; `resting` says when that is so. From
        // then on it is served at the pace hidden players are polled at on
        // every system (below), and `tick` asks for an earlier frame whenever
        // the pump leaves events waiting.
        #[cfg(target_os = "linux")]
        if self.provider_sessions.login_open()
            || self.player.as_ref().is_some_and(|player| !player.resting())
        {
            return Duration::from_millis(33);
        }
        if self.player.is_some() || self.player_work.is_some() || self.player_retry_at.is_some() {
            return Duration::from_millis(500);
        }
        if active && presence::configured() && self.work.is_none() {
            return self
                .last_attempt
                .map(|at| REFRESH.saturating_sub(at.elapsed()))
                .unwrap_or(Duration::ZERO);
        }
        Duration::from_secs(60)
    }

    fn start(&mut self, ctx: &egui::Context, action: Action) {
        if self.work.is_some() {
            return;
        }
        self.refreshing_now = matches!(action, Action::RefreshNow);
        self.loading_recording_checks = matches!(action, Action::RecordingChecks);
        if !self.loading_recording_checks {
            self.notice = None;
        }
        if matches!(action, Action::Recordings | Action::RecordingChecks) {
            self.recording_checks.catalog_started();
        }
        self.loading_recordings = matches!(action, Action::Recordings);
        if self.loading_recordings {
            self.recordings_attempted = true;
            self.recordings_retry_at = None;
        }
        self.notice_provider = match &action {
            Action::Save(provider, _) | Action::Remove(provider) => Some(provider.clone()),
            _ => None,
        };
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        crate::guild::spawn(move || {
            let result = access_token().and_then(|token| match action {
                Action::Refresh => streams::fetch(&token).map(ResultData::Snapshot),
                Action::RefreshNow => streams::refresh_now(&token).map(ResultData::Snapshot),
                Action::Save(provider, url) => {
                    let parsed = url::Url::parse(&url).ok();
                    let matches =
                        parsed
                            .as_ref()
                            .and_then(url::Url::host_str)
                            .is_some_and(|host| match provider {
                                Provider::Twitch => {
                                    ["twitch.tv", "www.twitch.tv", "m.twitch.tv"].contains(&host)
                                }
                                Provider::Youtube => [
                                    "youtube.com",
                                    "www.youtube.com",
                                    "m.youtube.com",
                                    "youtu.be",
                                ]
                                .contains(&host),
                            });
                    if !matches {
                        return Err(format!(
                            "Use a {} link in the {} field.",
                            provider.label(),
                            provider.label()
                        )
                        .into());
                    }
                    streams::save(&token, &url).map(|()| ResultData::Saved)
                }
                Action::Remove(provider) => {
                    streams::remove(&token, &provider).map(|()| ResultData::Removed)
                }
                Action::Recordings => streams::fetch_recordings(&token).map(ResultData::Recordings),
                Action::RecordingChecks => {
                    streams::fetch_recordings(&token).map(ResultData::RecordingChecks)
                }
                Action::RemoveRecording(provider, id) => {
                    streams::remove_recording(&token, &provider, &id)
                        .map(|()| ResultData::RecordingRemoved(provider, id))
                }
            });
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        self.work = Some(rx);
        self.last_attempt = Some(Instant::now());
    }

    fn draw_viewing_accounts(&mut self, ctx: &egui::Context) {
        if !self.viewing_open {
            return;
        }
        let mut done = false;
        let modal = egui::Modal::new(egui::Id::new("video-player-sign-in"))
            .area(
                egui::Modal::default_area(egui::Id::new("video-player-sign-in"))
                    .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 32.0)),
            )
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(29, 33, 40))
                    .stroke(egui::Stroke::new(1.0_f32, Color32::from_rgb(51, 58, 70)))
                    .corner_radius(10)
                    .inner_margin(18),
            )
            .show(ctx, |ui| {
                ui.set_width(470.0_f32.min((ctx.content_rect().width() - 72.0).max(280.0)));
                crate::stream_widgets::row(ui, |ui| {
                    ui.heading("Player sign-in");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        done |= ui.button("×").on_hover_text("Close").clicked();
                    });
                });
                ui.separator();
                ui.label("Sign in to use your account while watching inside Brick.");
                ui.add_space(8.0);
                for provider in [Provider::Youtube, Provider::Twitch] {
                    ui.horizontal(|ui| self.draw_account_row(ui, provider));
                    ui.add_space(8.0);
                }
                if let Some(error) = &self.viewing_notice {
                    ui.colored_label(Color32::from_rgb(230, 160, 115), error);
                }
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), 32.0),
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| {
                        done |= ui.add(interactive_button("Done")).clicked();
                    },
                );
            });
        if done || modal.should_close() {
            self.viewing_open = false;
        }
    }

    fn draw_account_row(&mut self, ui: &mut egui::Ui, provider: Provider) {
        let signed_in = self.provider_sessions.signed_in(&provider);
        let ready = self.provider_sessions.ready(&provider);
        match viewing_account_control(ui, &provider, signed_in, ready) {
            Some(ViewingAccountAction::Clear) => {
                self.provider_sessions.disconnect(&provider);
                self.pending_provider_login
                    .retain(|queued| queued != &provider);
                self.reload_provider(provider.label());
            }
            Some(ViewingAccountAction::Open) => self.queue_provider_login(provider),
            None => (),
        }
    }

    fn queue_provider_login(&mut self, provider: Provider) {
        self.viewing_notice = None;
        if !self.pending_provider_login.contains(&provider) {
            self.pending_provider_login.push_back(provider);
        }
    }

    pub fn update_account_windows(
        &mut self,
        frame: &eframe::Frame,
        ctx: &egui::Context,
        authorized: bool,
        may_open: bool,
    ) {
        if authorized && may_open {
            self.draw_viewing_accounts(ctx);
        }
        if let Some(provider) = self.take_pending_provider_login(authorized, may_open) {
            let result = self.provider_sessions.open_login(frame, ctx, provider);
            if let Err(error) = &result {
                self.viewing_notice = Some(error.clone());
            }
            record_provider_window_result(result);
            ctx.request_repaint();
        }
    }

    fn take_pending_provider_login(
        &mut self,
        authorized: bool,
        may_open: bool,
    ) -> Option<Provider> {
        if !authorized || self.provider_user_id.is_none() {
            self.pending_provider_login.clear();
            None
        } else if may_open {
            self.pending_provider_login.pop_front()
        } else {
            None
        }
    }

    fn reload_provider(&mut self, name: &str) {
        let primary = self
            .player
            .as_ref()
            .is_some_and(|player| player.provider_name() == name);
        if primary {
            self.player = None;
            self.player_work = None;
            self.player_preparing_since = None;
            self.player_attempted = false;
            self.player_switch_pending = false;
            self.player_error = None;
            self.player_retries = 0;
            self.player_retry_at = None;
        }
        if let Some(comparison) = &mut self.comparison {
            if primary {
                comparison.primary_changed();
            }
            comparison.reload_provider(name);
        }
    }

    pub fn draw(&mut self, ui: &mut egui::Ui) {
        crate::stream_widgets::style(ui);
        if !self.bookmarks.watched() {
            // A change that arrives from the server shows without waiting
            // for the mouse to move.
            let ctx = ui.ctx().clone();
            self.bookmarks.on_change(move || ctx.request_repaint());
        }
        self.finish_recording_review();
        self.player_rect = None;
        if self.review.active() && !self.recordings_open && !self.competitors_open {
            if let Some(stream) = self.selected.clone() {
                let span = self.review.report_span();
                let key = (
                    self.pov_revision,
                    span,
                    format!(
                        "{}:{}:{}:{}",
                        stream.user_id,
                        stream.provider.key(),
                        stream.channel_id,
                        stream.recording_id.as_deref().unwrap_or("")
                    ),
                );
                if self.pov_cache_key.as_ref() != Some(&key) {
                    self.pov_cache = review_povs(
                        self.snapshot
                            .as_ref()
                            .map(|s| s.streams.as_slice())
                            .unwrap_or_default(),
                        self.recordings
                            .as_deref()
                            .map(Vec::as_slice)
                            .unwrap_or_default(),
                        &stream,
                        span,
                    );
                    self.review.set_recording_labels(recording_labels(
                        self.recordings
                            .as_deref()
                            .map(Vec::as_slice)
                            .unwrap_or_default(),
                        &self.pov_cache,
                    ));
                    self.pov_cache_key = Some(key);
                }
                let state = if self.player_switch_pending {
                    // A retained hidden child still belongs to the previous
                    // POV until its new authenticated navigation starts.
                    let mut state = crate::stream_player::PlaybackState::default();
                    state.playback_intent =
                        self.review.playback().map(|playback| playback.autoplay);
                    state
                } else {
                    self.player
                        .as_ref()
                        .map(StreamPlayer::playback_state)
                        .unwrap_or_default()
                };
                let state = self.comparison.as_ref().map_or_else(
                    || state.clone(),
                    |comparison| comparison.state_for_controls(state.clone()),
                );
                let action = self.review.draw_workspace(
                    ui,
                    &stream,
                    &self.pov_cache,
                    &state,
                    self.player.is_some() && !self.player_switch_pending,
                    self.player_error.as_deref(),
                    self.comparison.as_mut(),
                );
                if action.close_comparison {
                    if let Some(comparison) = self.comparison.take() {
                        comparison.leave(self.player.as_mut(), &self.review);
                    }
                    self.review.set_comparing(false);
                }
                self.player_rect = self.comparison.as_mut().map_or(action.rect, |comparison| {
                    comparison.split_video(action.rect)
                });
                if action.compare {
                    if let Some((at_ms, playing)) = self.review.comparison_position(&state) {
                        if let Some(other) = self
                            .pov_cache
                            .iter()
                            .find(|candidate| {
                                (candidate.user_id != stream.user_id
                                    || candidate.provider != stream.provider
                                    || candidate.recording_id != stream.recording_id)
                                    && (candidate.recording_id.is_some()
                                        || candidate.status == Status::Live)
                                    && self.review.pov_selection_context(&state).is_some_and(
                                        |(pull, moment)| {
                                            self.review.pov_covers_moment(candidate, pull, moment)
                                        },
                                    )
                            })
                            .cloned()
                        {
                            self.comparison =
                                Some(crate::review_compare_ui::Comparison::new_with_sessions(
                                    &self.review,
                                    other,
                                    at_ms,
                                    playing,
                                    self.provider_sessions.clone(),
                                ));
                            self.review.set_comparing(true);
                            if let Some(player) = &mut self.player {
                                let _ =
                                    player.command(crate::stream_player::PlaybackCommand::Pause);
                            }
                            self.player_rect = self
                                .comparison
                                .as_mut()
                                .and_then(|comparison| comparison.split_video(action.rect));
                        }
                    }
                }
                if action.reload {
                    self.stop_player();
                    self.player_rect = action.rect;
                    self.player_error = None;
                }
                if let Some(command) = action.command {
                    if let Some(comparison) = &mut self.comparison {
                        comparison.command(command, &self.review);
                    } else if let Some(player) = &mut self.player {
                        if let Err(error) = player.command(command) {
                            self.player_error = Some(error);
                        }
                    }
                }
                if let Some(next_stream) = action.stream {
                    self.player_retries = 0;
                    self.player_retry_at = None;
                    if let Some(comparison) = &mut self.comparison {
                        comparison.avoid_duplicate(ui.ctx(), &next_stream, &stream);
                        comparison.primary_changed();
                    }
                    let stream = next_stream;
                    // Keep one paused, hidden media child while the selected
                    // POV's authenticated replay metadata is checked.
                    let retain = self
                        .player
                        .as_ref()
                        .is_some_and(StreamPlayer::can_reuse_for_replay);
                    if retain {
                        if let Some(player) = &mut self.player {
                            let _ = player.command(crate::stream_player::PlaybackCommand::Pause);
                            player.set_visible(false);
                        }
                        self.player_switch_pending = true;
                        self.player_work = None;
                        self.player_preparing_since = None;
                        self.player_attempted = false;
                    } else {
                        self.player = None;
                        self.player_work = None;
                        self.player_preparing_since = None;
                        self.player_attempted = false;
                        self.player_switch_pending = false;
                    }
                    self.player_error = None;
                    self.focused = Some((stream.user_id.clone(), stream.name.clone()));
                    self.selected = Some(stream);
                }
                self.finish_recording_review();
                return;
            }
        }

        self.draw_toolbar(ui);
        ui.add_space(12.0);
        if self.recordings_open && self.confirm_remove_recording.is_none() {
            if let Some(notice) = &self.notice {
                ui.label(RichText::new(notice).small().color(MUTED));
                ui.add_space(6.0);
            }
        }
        if !presence::configured() {
            ui.label("Streams aren't available in this build yet.");
            return;
        }
        if self.recordings_open {
            self.draw_recordings(ui);
            self.draw_editor(ui.ctx());
            self.draw_recording_removal(ui.ctx());
            return;
        }
        if self.competitors_open {
            self.competitors.draw(ui);
            self.draw_editor(ui.ctx());
            return;
        }
        if self.bookmarks_open {
            let store = self.bookmarks.clone();
            if let Some(bookmark) = self.bookmarks_page.draw(ui, &store) {
                self.watch_bookmark(ui.ctx(), &bookmark);
            }
            self.draw_editor(ui.ctx());
            return;
        }
        let snapshot = self.snapshot.clone();
        let live = snapshot
            .as_ref()
            .map(|s| s.streams.as_slice())
            .unwrap_or_default();
        let empty_message = if (self.notice.is_some() && self.notice_provider.is_none())
            || snapshot.as_ref().is_some_and(|s| s.unverified_count > 0)
        {
            "No streams available"
        } else {
            "No one is live right now."
        };
        let people = live_people(live);
        let height = ui.available_height().max(330.0);
        let sidebar_width = (ui.available_width() * 0.25).clamp(288.0, 360.0);
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(sidebar_width, height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(sidebar_width);
                    ui.label(
                        RichText::new(format!("{}  {}", "LIVE NOW", people.len()))
                            .small()
                            .strong()
                            .color(MUTED),
                    );
                    ui.add_space(10.0);
                    let count = people.len();
                    if count == 0 {
                        let message = if self.snapshot.is_none() {
                            "Checking who's live…"
                        } else {
                            empty_message
                        };
                        ui.label(RichText::new(message).color(MUTED));
                    }
                    ui.spacing_mut().item_spacing = egui::vec2(8.0, 6.0);
                    let mut chosen = None;
                    ui.scope(|ui| {
                        crate::stream_widgets::list_scroll_style(ui);
                        egui::ScrollArea::vertical()
                            .id_salt(("stream-members", self.recordings_open))
                            .scroll_bar_visibility(
                                egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                            )
                            .max_height(
                                3.0 * MEMBER_ROW_HEIGHT + 2.0 * ui.spacing().item_spacing.y + 4.0,
                            )
                            .show_rows(ui, MEMBER_ROW_HEIGHT, count.div_ceil(2), |ui, rows| {
                                let cell_width =
                                    (ui.available_width() - ui.spacing().item_spacing.x) / 2.0;
                                for row in rows {
                                    ui.horizontal(|ui| {
                                        for index in (row * 2)..((row * 2 + 2).min(count)) {
                                            let stream = people[index];
                                            let selected = self
                                                .focused
                                                .as_ref()
                                                .is_some_and(|(id, _)| id == &stream.user_id);
                                            ui.allocate_ui_with_layout(
                                                egui::vec2(cell_width, MEMBER_ROW_HEIGHT),
                                                egui::Layout::top_down(egui::Align::Min),
                                                |ui| {
                                                    ui.set_width(cell_width);
                                                    ui.push_id(
                                                        ("pov-tile", &stream.user_id),
                                                        |ui| {
                                                            if member_row(
                                                                ui,
                                                                &stream.name,
                                                                stream.raid_role,
                                                                None,
                                                                selected,
                                                                true,
                                                            )
                                                            .clicked()
                                                            {
                                                                chosen = Some(stream.clone());
                                                            }
                                                        },
                                                    );
                                                },
                                            );
                                        }
                                    });
                                }
                            });
                    });
                    if count > 6 {
                        ui.label(
                            RichText::new("Scroll for more players")
                                .size(10.0)
                                .color(MUTED),
                        );
                    }
                    if let Some(stream) = chosen {
                        self.park_player();
                        self.player_error = None;
                        self.focused = Some((stream.user_id.clone(), stream.name.clone()));
                        self.selected = Some(stream);
                    }
                    ui.add_space(12.0);
                    ui.separator();
                    ui.add_space(10.0);
                    if self.review.draw_pulls(ui, true).is_some() {
                        self.park_player();
                    }
                },
            );
            ui.separator();
            ui.vertical(|ui| {
                ui.set_width(ui.available_width());
                if let Some(stream) = self.selected.clone() {
                    ui.allocate_ui_with_layout(
                        egui::vec2(ui.available_width(), 32.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            let platforms: Vec<_> = live
                                .iter()
                                .filter(|s| s.user_id == stream.user_id)
                                .collect();
                            let reserved =
                                platforms.len() as f32 * (80.0 + ui.spacing().item_spacing.x);
                            let name_width = (ui.available_width() - reserved).max(40.0);
                            ui.allocate_ui_with_layout(
                                egui::vec2(name_width, 32.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&stream.name)
                                                .strong()
                                                .color(Color32::from_rgb(239, 242, 247)),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(&stream.name);
                                },
                            );
                            for platform in platforms {
                                let selected = platform.provider == stream.provider;
                                if ui
                                    .add(
                                        action_button(platform.provider.label())
                                            .fill(if selected {
                                                Color32::from_rgb(41, 47, 60)
                                            } else {
                                                Color32::from_rgb(36, 41, 50)
                                            })
                                            .stroke(egui::Stroke::new(
                                                1.0_f32,
                                                if selected {
                                                    Color32::from_rgb(84, 99, 122)
                                                } else {
                                                    Color32::from_rgb(51, 58, 70)
                                                },
                                            )),
                                    )
                                    .clicked()
                                {
                                    self.park_player();
                                    self.player_error = None;
                                    self.selected = Some(platform.clone());
                                }
                            }
                        },
                    );
                    ui.add_space(8.0);
                    // The viewer fills its column at every window aspect ratio.
                    // The native provider player preserves the footage's aspect ratio.
                    // Footer: 30-point controls + 16 padding + 2 border, and an 8-point gap.
                    let supplemental_height = if self.review.playback().is_some() {
                        24.0
                    } else {
                        0.0
                    } + if self.player_error.is_some() {
                        24.0
                    } else {
                        0.0
                    };
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let size = egui::vec2(
                        ui.available_width(),
                        (ui.available_height() - 48.0 - 8.0 - supplemental_height).max(1.0),
                    );
                    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
                    ui.painter()
                        .rect_filled(rect, 8.0, Color32::from_rgb(12, 14, 19));
                    if self.player.is_none() {
                        ui.painter().text(
                            rect.center(),
                            egui::Align2::CENTER_CENTER,
                            if self.player_error.is_some() {
                                "Player unavailable"
                            } else {
                                "Opening stream…"
                            },
                            egui::FontId::proportional(16.0),
                            MUTED,
                        );
                    }
                    self.player_rect = Some(rect);
                    ui.add_space(8.0);
                    let mut caption = egui::text::LayoutJob::default();
                    caption.append(
                        if self.review.playback().is_some() {
                            "REPLAY  ·  "
                        } else {
                            "LIVE  ·  "
                        },
                        0.0,
                        egui::TextFormat {
                            font_id: egui::FontId::proportional(11.0),
                            color: LIVE,
                            ..Default::default()
                        },
                    );
                    caption.append(
                        &stream.name,
                        0.0,
                        egui::TextFormat {
                            font_id: egui::FontId::proportional(14.0),
                            color: Color32::from_rgb(239, 242, 247),
                            ..Default::default()
                        },
                    );
                    caption.append(
                        &format!("  ·  {}", stream.provider.label()),
                        0.0,
                        egui::TextFormat {
                            font_id: egui::FontId::proportional(11.0),
                            color: MUTED,
                            ..Default::default()
                        },
                    );
                    let mut review_changed = false;
                    egui::Frame::new()
                        .fill(Color32::from_rgb(26, 30, 38))
                        .stroke(egui::Stroke::new(1.0_f32, crate::stream_widgets::BORDER))
                        .corner_radius(6)
                        .inner_margin(8)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            let controls_width = (ui.available_width() * 0.55).clamp(215.0, 330.0);
                            ui.horizontal(|ui| {
                                ui.allocate_ui_with_layout(
                                    egui::vec2(controls_width, 30.0),
                                    egui::Layout::top_down(egui::Align::Min),
                                    |ui| {
                                        review_changed = self.review.draw(ui, &stream);
                                    },
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.add(egui::Label::new(caption).truncate());
                                    },
                                );
                            });
                        });
                    if review_changed {
                        self.park_player();
                        self.player_rect = Some(rect);
                        self.player_error = None;
                    }
                    if let Some(playback) = self.review.playback() {
                        ui.hyperlink_to("Open replay in browser", &playback.public_url);
                    }
                    if let Some(error) = &self.player_error {
                        ui.label(RichText::new(error).small().color(MUTED));
                    }
                } else {
                    empty_view(
                        ui,
                        if live.is_empty() {
                            empty_message
                        } else {
                            "Select a player"
                        },
                    );
                }
            });
        });
        self.draw_editor(ui.ctx());
        self.draw_recording_removal(ui.ctx());
    }

    /// Opens a bookmark where it was taken.
    fn watch_bookmark(&mut self, ctx: &egui::Context, bookmark: &crate::bookmarks::Bookmark) {
        match &bookmark.source {
            crate::bookmarks::Source::Rwf { .. } => {
                self.bookmarks_open = false;
                self.recordings_open = false;
                self.competitors_open = true;
                self.confirm_remove_recording = None;
                self.focused = None;
                self.selected = None;
                self.notice = None;
                // One video view at a time: the competitor player replaces this one.
                self.stop_player();
                self.competitors.open_bookmark(bookmark);
            }
            crate::bookmarks::Source::Guild { .. } => {
                // The VOD opens from the VOD list, once that is read.
                self.bookmarks_open = false;
                self.competitors_open = false;
                self.competitors.stop();
                self.recordings_open = true;
                self.confirm_remove_recording = None;
                self.focused = None;
                self.selected = None;
                self.notice = None;
                self.player_error = None;
                self.stop_player();
                self.bookmark_wanted = Some(bookmark.clone());
                if self.recordings.is_none() {
                    self.start(ctx, Action::Recordings);
                }
            }
        }
    }

    /// Opens the wanted bookmark's VOD on its pull, once the VODs are listed.
    fn open_wanted_bookmark(&mut self, recordings: &[Vod]) {
        let Some(bookmark) = self.bookmark_wanted.take() else {
            return;
        };
        let crate::bookmarks::Source::Guild {
            provider,
            recording_id,
            ..
        } = &bookmark.source
        else {
            return;
        };
        match recordings
            .iter()
            .find(|vod| vod.provider.key() == provider && &vod.id == recording_id)
        {
            Some(vod) => {
                self.open_recording(vod);
                self.review.focus_bookmark(&bookmark);
            }
            None => self.notice = Some("This VOD is no longer in Brick.".into()),
        }
    }

    fn draw_toolbar(&mut self, ui: &mut egui::Ui) {
        // The four tabs with their gaps.
        const TABS: f32 = 116.0 + 88.0 + 112.0 + 124.0 + 3.0 * 8.0;
        if ui.available_width() < TABS {
            self.draw_mode_tabs(ui, true);
            self.draw_toolbar_actions(ui);
        } else if ui.available_width() < 640.0 + 124.0 + 8.0 {
            ui.horizontal(|ui| self.draw_mode_tabs(ui, false));
            self.draw_toolbar_actions(ui);
        } else {
            ui.horizontal(|ui| {
                self.draw_mode_tabs(ui, false);
                self.draw_toolbar_actions(ui);
            });
        }
    }

    /// `split` puts Bookmarks on a second row, for a window too narrow for
    /// all four tabs.
    fn draw_mode_tabs(&mut self, ui: &mut egui::Ui, split: bool) {
        let current = (
            self.recordings_open,
            self.competitors_open,
            self.bookmarks_open,
        );
        let mut next = current;
        let first = |ui: &mut egui::Ui, next: &mut (bool, bool, bool)| {
            use crate::stream_widgets::tab;
            if tab(ui, "Live streams", current == (false, false, false), 116.0).clicked() {
                *next = (false, false, false);
            }
            if tab(ui, "VODs", current.0, 88.0).clicked() {
                *next = (true, false, false);
            }
            if tab(ui, "RWF Guilds", current.1, 112.0).clicked() {
                *next = (false, true, false);
            }
        };
        let last = |ui: &mut egui::Ui, next: &mut (bool, bool, bool)| {
            if crate::stream_widgets::tab(ui, "Bookmarks", current.2, 124.0).clicked() {
                *next = (false, false, true);
            }
        };
        if split {
            ui.horizontal(|ui| first(ui, &mut next));
            ui.horizontal(|ui| last(ui, &mut next));
        } else {
            first(ui, &mut next);
            last(ui, &mut next);
        }
        if next != current {
            (
                self.recordings_open,
                self.competitors_open,
                self.bookmarks_open,
            ) = next;
            self.confirm_remove_recording = None;
            self.focused = None;
            self.selected = None;
            self.notice = None;
            // A bookmark still waiting for the VOD list is not opened later,
            // when the member comes back to that tab on their own.
            self.bookmark_wanted = None;
            if self.competitors_open {
                // One video view at a time: the competitor player replaces this one.
                self.stop_player();
            } else {
                self.competitors.stop();
                self.park_player();
            }
            if self.recordings_open {
                self.start(ui.ctx(), Action::Recordings);
            }
            if self.bookmarks_open {
                // Picks up what the member's other computers changed.
                self.bookmarks.sync();
            }
        }
    }

    fn draw_toolbar_actions(&mut self, ui: &mut egui::Ui) {
        ui.with_layout(
            egui::Layout::right_to_left(egui::Align::Center).with_main_wrap(true),
            |ui| {
                if ui
                    .add_enabled(
                        presence::configured() && self.work.is_none(),
                        interactive_button("Your streams"),
                    )
                    .clicked()
                {
                    for (i, provider) in [Provider::Twitch, Provider::Youtube].iter().enumerate() {
                        self.drafts[i] = self
                            .snapshot
                            .as_ref()
                            .and_then(|s| {
                                s.own_streams
                                    .iter()
                                    .find(|stream| &stream.provider == provider)
                            })
                            .map(|s| s.url.clone())
                            .unwrap_or_default();
                    }
                    self.confirm_remove = None;
                    self.edit_open = true;
                    self.viewing_open = false;
                }
                if ui
                    .add_enabled(
                        self.work.is_none() && presence::configured(),
                        interactive_button("Refresh"),
                    )
                    .clicked()
                {
                    self.notice = None;
                    self.start(
                        ui.ctx(),
                        if self.recordings_open {
                            Action::Recordings
                        } else {
                            Action::RefreshNow
                        },
                    );
                }
                if ui.add(interactive_button("Player sign-in")).clicked() {
                    self.viewing_open = true;
                    self.edit_open = false;
                }
            },
        );
    }

    fn draw_recordings(&mut self, ui: &mut egui::Ui) {
        let Some(recordings) = self.recordings.clone() else {
            ui.label(RichText::new("Loading VODs…").color(MUTED));
            return;
        };
        if self.bookmark_wanted.is_some() {
            self.open_wanted_bookmark(&recordings);
            if self.review.active() {
                return;
            }
        }
        // The server owns the catalog. Viewer-specific report access must not
        // silently remove rows after this list has already been displayed.
        let action = self.recordings_library.draw(
            ui,
            &recordings,
            self.work.is_some(),
            self.can_delete_recordings,
            self.work.is_some(),
        );
        match action {
            Some(crate::recordings_ui::Action::Review(index)) => {
                self.open_recording(&recordings[index]);
            }
            Some(crate::recordings_ui::Action::OpenBrowser(index)) => {
                if let Err(error) = crate::browser::open(&recordings[index].url) {
                    self.notice = Some(error);
                }
            }
            Some(crate::recordings_ui::Action::Remove(index)) => {
                self.notice = None;
                self.confirm_remove_recording = Some(recordings[index].clone());
            }
            None => {}
        }
    }

    fn open_recording(&mut self, vod: &Vod) {
        self.park_player();
        self.selected = Some(vod.as_stream());
        self.focused = Some((vod.user_id.clone(), vod.name.clone()));
        self.recordings_open = false;
        self.confirm_remove_recording = None;
        self.player_error = None;
        self.notice = None;
        self.review.open_recording();
    }

    fn apply_recording_removal(&mut self, provider: &Provider, id: &str) {
        self.pov_revision = self.pov_revision.wrapping_add(1);
        if let Some(recordings) = &mut self.recordings {
            Rc::make_mut(recordings).retain(|vod| &vod.provider != provider || vod.id != id);
        }
        if self.selected.as_ref().is_some_and(|stream| {
            &stream.provider == provider && stream.recording_id.as_deref() == Some(id)
        }) {
            self.selected = None;
            self.recordings_open = true;
            self.stop_player();
        }
        self.confirm_remove_recording = None;
    }

    fn draw_recording_removal(&mut self, ctx: &egui::Context) {
        let Some(vod) = self.confirm_remove_recording.clone() else {
            return;
        };
        let mut cancel = false;
        let mut remove = false;
        let modal = egui::Modal::new(egui::Id::new("remove-recording")).show(ctx, |ui| {
            ui.set_width(400.0_f32.min((ctx.content_rect().width() - 64.0).max(240.0)));
            ui.heading("Remove VOD from Brick?");
            ui.add_space(8.0);
            ui.label(RichText::new(recording_title(&vod)).strong());
            ui.label(format!(
                "{} · {} · {}",
                vod.name,
                vod.provider.label(),
                recording_day_label(&recording_day(&vod))
            ));
            ui.add_space(8.0);
            ui.label(format!(
                "This removes the saved link from Brick. The video stays on {}.",
                vod.provider.label()
            ));
            if let Some(notice) = &self.notice {
                ui.add_space(8.0);
                ui.label(RichText::new(notice).color(Color32::from_rgb(244, 144, 144)));
            }
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                cancel = ui
                    .add_enabled(self.work.is_none(), egui::Button::new("Cancel"))
                    .clicked();
                remove = ui
                    .add_enabled(
                        self.work.is_none() && self.can_delete_recordings,
                        egui::Button::new(if self.work.is_some() {
                            "Removing…"
                        } else {
                            "Remove from Brick"
                        }),
                    )
                    .clicked();
            });
        });
        cancel |= self.work.is_none() && modal.should_close();
        if cancel {
            self.confirm_remove_recording = None;
            self.notice = None;
        } else if remove {
            self.start(ctx, Action::RemoveRecording(vod.provider, vod.id));
        }
    }

    fn draw_editor(&mut self, ctx: &egui::Context) {
        if !self.edit_open {
            return;
        }
        let mut action = None;
        let mut done = false;
        let snapshot = self.snapshot.clone();
        // The modal stays above native stream placeholders and blocks clicks behind it.
        let modal = egui::Modal::new(egui::Id::new("stream-editor"))
            .area(egui::Modal::default_area(egui::Id::new("stream-editor"))
                .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 32.0)))
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(29, 33, 41))
                    .stroke(egui::Stroke::new(1.0_f32, Color32::from_rgb(51, 58, 70)))
                    .corner_radius(10)
                    .inner_margin(18),
            )
            .show(ctx, |ui| {
                ui.set_width(470.0_f32.min((ctx.content_rect().width() - 72.0).max(280.0)));
                crate::stream_widgets::row(ui, |ui| {
                    ui.heading("Your streams");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        done |= ui.button("×").on_hover_text("Close").clicked();
                    });
                });
                ui.separator();
                egui::ScrollArea::vertical()
                    .id_salt("stream-setup-help")
                    .auto_shrink([false, true])
                    .max_height((ctx.content_rect().height() - 180.0).max(100.0))
                    .show(ui, |ui| {
                        for (index, provider) in [Provider::Twitch, Provider::Youtube]
                            .into_iter()
                            .enumerate()
                        {
                            let twitch = provider == Provider::Twitch;
                            let own = snapshot.as_ref().and_then(|snapshot| {
                                snapshot
                                    .own_streams
                                    .iter()
                                    .find(|stream| stream.provider == provider)
                            });
                            let shared_channel = (!twitch)
                                .then(|| {
                                    snapshot
                                        .as_ref()
                                        .and_then(|snapshot| snapshot.own_youtube_channel.as_ref())
                                })
                                .flatten();
                            let card_width = ui.available_width();
                            egui::Frame::new()
                                .fill(Color32::from_rgb(22, 25, 32))
                                .corner_radius(8)
                                .inner_margin(16)
                                .show(ui, |ui| {
                                    ui.set_min_width((card_width - 32.0).max(0.0));
                                    ui.spacing_mut().item_spacing.y = 10.0;
                                    if twitch {
                                        ui.label(
                                            RichText::new("Twitch channel").strong().size(15.0),
                                        );
                                        self.twitch.draw_connection_control(ui);
                                        if let Some(channel) = self.twitch.channel() {
                                            let shared = own.is_some_and(|stream| {
                                                stream.channel_id == channel.login
                                            });
                                            if !shared
                                                && ui
                                                    .add_enabled(
                                                        self.work.is_none()
                                                            && !self.twitch.busy()
                                                            && !shared,
                                                        action_button(
                                                            "Share channel with this guild",
                                                        ),
                                                    )
                                                    .clicked()
                                            {
                                                action = Some(Action::Save(
                                                    Provider::Twitch,
                                                    channel.url.clone(),
                                                ));
                                            }
                                        }
                                    } else {
                                        self.youtube.draw_channel(
                                            ui,
                                            shared_channel,
                                            self.work.is_none(),
                                        );
                                    }
                                    let enabled = self.work.is_none()
                                        && if twitch {
                                            !self.twitch.busy()
                                        } else {
                                            !self.youtube.busy()
                                        };
                                    if let Some(own) = own {
                                        if twitch
                                            && self.twitch.channel().is_none_or(|channel| {
                                                channel.login != own.channel_id
                                            })
                                        {
                                            ui.label(
                                                RichText::new(format!(
                                                    "Shared here: {}",
                                                    own.channel_id
                                                ))
                                                .strong(),
                                            );
                                        } else if !twitch && shared_channel.is_none() {
                                            ui.hyperlink_to("Shared broadcast", &own.url);
                                        }
                                    }
                                    if shared_channel.is_some() || own.is_some() {
                                        ui.horizontal(|ui| {
                                            ui.set_height(32.0);
                                            ui.label(
                                                RichText::new("Shared with this guild")
                                                    .size(12.0)
                                                    .color(MUTED),
                                            );
                                            if let Some(own) = own {
                                                let state = match own.status {
                                                    Status::Live => "Live",
                                                    Status::Checking => "Checking…",
                                                    Status::Unknown => "Unavailable",
                                                    Status::Offline if own.broadcast_state.as_deref() == Some("ended") => "Ended",
                                                    Status::Offline if own.broadcast_state.as_deref() == Some("upcoming") => "Scheduled",
                                                    Status::Offline => "Offline",
                                                };
                                                ui.label(RichText::new(state).size(12.0).color(
                                                    if own.status == Status::Live {
                                                        LIVE
                                                    } else {
                                                        MUTED
                                                    },
                                                ))
                                                .on_hover_text(submission_status(own));
                                            }
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    let confirming = self.confirm_remove.as_ref()
                                                        == Some(&provider);
                                                    if ui
                                                        .add_enabled(
                                                            enabled,
                                                            action_button(if confirming {
                                                                "Confirm removal"
                                                            } else {
                                                                "Stop sharing"
                                                            }),
                                                        )
                                                        .clicked()
                                                    {
                                                        if shared_channel.is_some() || confirming {
                                                            action = Some(Action::Remove(
                                                                provider.clone(),
                                                            ));
                                                            self.drafts[index].clear();
                                                        } else {
                                                            self.confirm_remove =
                                                                Some(provider.clone());
                                                        }
                                                    }
                                                },
                                            );
                                        });
                                    }
                                    let channel_first = if twitch {
                                        self.twitch.channel().is_some() || own.is_some()
                                    } else {
                                        shared_channel.is_some()
                                    };
                                    let access_url = if twitch {
                                        "https://www.twitch.tv/settings/connections"
                                    } else {
                                        "https://myaccount.google.com/permissions"
                                    };
                                    if channel_first {
                                        ui.push_id(("manual-stream-link", index), |ui| {
                                            let mut toggle = false;
                                            let state = egui::collapsing_header::CollapsingState::load_with_default_open(
                                                ui.ctx(), ui.make_persistent_id("links"), false,
                                            );
                                            let mut header = state.show_header(ui, |ui| {
                                                toggle = ui.add(egui::Label::new("Use a link instead").sense(egui::Sense::click())).clicked();
                                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                                    ui.hyperlink_to(RichText::new("Manage access").size(12.0), access_url);
                                                });
                                            });
                                            if toggle {
                                                header.toggle();
                                            }
                                            header.body(|ui| {
                                                action = self
                                                    .draw_manual_stream_link(
                                                        ui,
                                                        &provider,
                                                        index,
                                                        own,
                                                        enabled,
                                                        shared_channel.is_some(),
                                                    )
                                                    .or(action.take());
                                            });
                                        });
                                    } else {
                                        action = self
                                            .draw_manual_stream_link(
                                                ui, &provider, index, own, enabled, false,
                                            )
                                            .or(action.take());
                                        ui.hyperlink_to(
                                            RichText::new("Manage account access").size(12.0),
                                            access_url,
                                        );
                                    }
                                    if self.notice_provider.as_ref() == Some(&provider) {
                                        if let Some(error) = &self.notice {
                                            ui.label(
                                                RichText::new(error)
                                                    .small()
                                                    .color(Color32::from_rgb(244, 144, 144)),
                                            );
                                        }
                                    }
                                });
                            ui.add_space(4.0);
                        }
                    });
                ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), 32.0),
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| done |= ui.add(action_button("Done")).clicked(),
                );
            });
        if let Some(action) = action {
            self.notice = None;
            self.start(ctx, action);
        }
        if done || modal.should_close() {
            self.edit_open = false;
            self.drafts = [String::new(), String::new()];
            self.confirm_remove = None;
            if self.notice_provider.take().is_some() {
                self.notice = None;
            }
        }
    }

    fn draw_manual_stream_link(
        &mut self,
        ui: &mut egui::Ui,
        provider: &Provider,
        index: usize,
        own: Option<&Stream>,
        enabled: bool,
        replaces_channel: bool,
    ) -> Option<Action> {
        let twitch = provider == &Provider::Twitch;
        if replaces_channel {
            ui.label(
                RichText::new("A broadcast link replaces channel sharing for this guild.").small(),
            );
        }
        let hint = if twitch {
            "https://twitch.tv/yourchannel"
        } else {
            "https://youtube.com/live/your-video-id"
        };
        let edit = egui::TextEdit::singleline(&mut self.drafts[index])
            .hint_text(hint)
            .desired_width(f32::INFINITY)
            .char_limit(512);
        ui.add_enabled(enabled, crate::stream_widgets::field(ui, edit));
        let ended = own.is_some_and(|stream| stream.broadcast_state.as_deref() == Some("ended"));
        let label = if twitch {
            "Save channel"
        } else if ended {
            "Add next broadcast"
        } else if own.is_some() || replaces_channel {
            "Replace broadcast"
        } else {
            "Add broadcast"
        };
        let changed =
            replaces_channel || own.is_none_or(|stream| stream.url != self.drafts[index].trim());
        ui.add_enabled(
            enabled && changed && !self.drafts[index].trim().is_empty(),
            action_button(label),
        )
        .clicked()
        .then(|| Action::Save(provider.clone(), self.drafts[index].trim().to_owned()))
    }

    pub fn update_player(
        &mut self,
        frame: &eframe::Frame,
        ctx: &egui::Context,
        allowed: bool,
    ) -> bool {
        let secondary_fullscreen = self
            .comparison
            .as_ref()
            .is_some_and(|comparison| comparison.fullscreen());
        let denied = if secondary_fullscreen && allowed {
            if let Some(player) = &self.player {
                // Keep only the selected POV expanded if provider requests race.
                player.exit_fullscreen();
                // Keep the comparison decoder mapped beneath its expanded peer.
                // Unmapping can make providers pause or buffer on fullscreen.
                player.set_visible(!self.player_switch_pending);
            }
            false
        } else {
            self.update_primary_player(frame, ctx, allowed)
        };
        self.competitors.update_player(
            frame,
            ctx,
            allowed && !denied && self.competitors_open,
            self.away && self.competitors_open,
            &self.provider_sessions,
        );
        let primary_fullscreen = self
            .player
            .as_ref()
            .is_some_and(StreamPlayer::is_fullscreen);
        if let Some(comparison) = &mut self.comparison {
            comparison.update_player(
                frame,
                ctx,
                &self.review,
                self.preferences.clone(),
                allowed && !denied,
            );
            comparison.cover_for_fullscreen(allowed && !denied && primary_fullscreen);
        }
        if let Some(player) = &self.player {
            player.cover_for_fullscreen(allowed && !denied && secondary_fullscreen);
            player.update_overlays(ctx);
        }
        if let Some(comparison) = &self.comparison {
            comparison.update_overlays(ctx);
        }
        if allowed && !denied {
            for player in self.player.iter().chain(
                self.comparison
                    .as_ref()
                    .and_then(|comparison| comparison.provider_player()),
            ) {
                if player.take_provider_login_request() {
                    record_provider_window_result(player.open_provider_login(ctx));
                }
            }
        }
        denied
    }

    fn update_primary_player(
        &mut self,
        frame: &eframe::Frame,
        ctx: &egui::Context,
        allowed: bool,
    ) -> bool {
        if !allowed {
            if self.away {
                self.rest_player();
            } else {
                self.stop_player();
            }
            return false;
        }
        if self.competitors_open {
            if self.player.is_some() {
                self.stop_player();
            }
            return false;
        }
        if self.recordings_open {
            if self.player_switch_pending {
                if let Some(player) = &self.player {
                    player.set_visible(false);
                }
            } else if self.player.is_some() {
                self.park_player();
            }
            return false;
        }
        if self.review.active() && self.review.playback().is_none() {
            if self.player_switch_pending {
                if let Some(player) = &self.player {
                    player.set_visible(false);
                }
            } else if self.comparison.is_some() {
                self.player = None;
                self.player_attempted = false;
                self.player_work = None;
                self.player_preparing_since = None;
            } else {
                self.stop_player();
            }
            return false;
        }
        if let Some(player) = &self.player {
            player.set_visible(!self.player_switch_pending);
        }
        let Some(rect) = self.player_rect else {
            // Nothing selected: a parked player stays hidden for the next stream.
            if self.player_switch_pending {
                if let Some(player) = &self.player {
                    player.set_visible(false);
                }
            } else {
                self.stop_player();
            }
            return false;
        };
        if let Some(at) = self.player_retry_at {
            if let Some(wait) = at.checked_duration_since(Instant::now()) {
                ctx.request_repaint_after(wait);
                return false;
            }
            self.player_retry_at = None;
            self.player_attempted = false;
        }
        if let Some(player) = &mut self.player {
            if let Err(error) = player.set_bounds(rect, ctx.pixels_per_point()) {
                self.recover_player(error);
            }
            if !self.player_switch_pending {
                return false;
            }
        }
        if (self.player_work.is_some() || !self.player_attempted)
            && self.preparation_expired(Instant::now())
        {
            self.recover_player(
                "The stream player took too long to open. Please try again.".into(),
            );
            return false;
        }
        if self
            .selected
            .as_ref()
            .is_some_and(|stream| !self.provider_sessions.ready(&stream.provider))
        {
            // The sign-in store asks for a frame when it has been read. Come
            // back at the latest for the time limit checked above.
            if let Some(since) = self.player_preparing_since {
                ctx.request_repaint_after(PREPARATION_LIMIT.saturating_sub(since.elapsed()));
            }
            return false;
        }
        if let Some(rx) = &self.player_work {
            let result = match rx.try_recv() {
                Ok(result) => Some(result),
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some(Err("The player stopped loading. Try again."
                        .to_string()
                        .into()))
                }
                Err(mpsc::TryRecvError::Empty) => None,
            };
            if let Some(result) = result {
                self.player_work = None;
                self.player_preparing_since = None;
                match result {
                    Ok((url, token, preferences)) => {
                        // Preparation may finish after another pull was selected.
                        // Only its credentials/preferences are reusable; read the
                        // latest playback intent before constructing the player.
                        let url = player_url_for_playback(&url, self.review.playback());
                        self.preferences = preferences;
                        let _replaced = if self.player_switch_pending
                            && self
                                .player
                                .as_ref()
                                .is_some_and(|player| !player.can_reuse_for_url(&url))
                        {
                            self.player_switch_pending = false;
                            self.player.take().map(StreamPlayer::standby)
                        } else {
                            None
                        };
                        if let Some(player) = &mut self.player {
                            if self.player_switch_pending {
                                match player.load_replay(ctx, &url, &token) {
                                    Ok(()) => {
                                        player.set_visible(true);
                                    }
                                    Err(error) => {
                                        self.recover_player(error);
                                    }
                                }
                                self.player_switch_pending = false;
                                return false;
                            }
                        }
                        match StreamPlayer::new_with_sessions(
                            frame,
                            ctx,
                            &url,
                            &token,
                            rect,
                            ctx.pixels_per_point(),
                            self.preferences.clone(),
                            self.provider_sessions.clone(),
                        ) {
                            Ok(mut player) => {
                                player.follow_sound(crate::stream_sound::shared());
                                self.player = Some(player);
                                self.player_switch_pending = false;
                            }
                            Err(error) => self.recover_player(error),
                        }
                    }
                    Err(error) => {
                        if error.access_denied {
                            self.clear();
                            return true;
                        }
                        self.recover_player(error.message);
                    }
                }
            }
        } else if !self.player_attempted {
            let Some(stream) = &self.selected else {
                return false;
            };
            let stream = stream.clone();
            let preferences = self.preferences.clone();
            let playback = self.review.playback().cloned();
            let (tx, rx) = mpsc::channel();
            let ctx = ctx.clone();
            crate::guild::spawn(move || {
                let result = access_token().and_then(|token| {
                    let preferences = Some(preferences.unwrap_or_else(Preferences::load));
                    // Read the remembered sound here, off the GUI thread.
                    let _ = crate::stream_sound::shared();
                    streams::player_url_for_stream(&stream, &token).map(|url| {
                        let url = player_url_for_playback(&url, playback.as_ref());
                        (url, token, preferences)
                    })
                });
                let _ = tx.send(result);
                ctx.request_repaint();
            });
            self.player_work = Some(rx);
            self.player_attempted = true;
        }
        false
    }
}

fn empty_view(ui: &mut egui::Ui, message: &str) {
    let size = egui::vec2(ui.available_width(), ui.available_height().max(240.0));
    egui::Frame::new()
        .fill(Color32::from_rgb(25, 28, 36))
        .corner_radius(10)
        .show(ui, |ui| {
            ui.allocate_ui_with_layout(
                size,
                egui::Layout::centered_and_justified(egui::Direction::TopDown),
                |ui| {
                    ui.label(
                        RichText::new(message)
                            .size(20.0)
                            .strong()
                            .color(Color32::from_rgb(239, 242, 247)),
                    );
                },
            );
        });
}

fn member_row(
    ui: &mut egui::Ui,
    name: &str,
    role: Option<crate::profile::RaidRole>,
    recordings: Option<usize>,
    selected: bool,
    live: bool,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), MEMBER_ROW_HEIGHT),
        egui::Sense::click(),
    );
    response.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            ui.is_enabled(),
            selected,
            name,
        )
    });
    if ui.is_rect_visible(rect) {
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, 6.0, Color32::from_rgb(28, 33, 41));
        crate::stream_widgets::member_background(ui, rect, &response, selected);
        painter.rect_stroke(
            rect,
            6.0,
            egui::Stroke::new(
                1.0_f32,
                if selected {
                    crate::stream_widgets::ACCENT
                } else {
                    crate::stream_widgets::BORDER
                },
            ),
            egui::StrokeKind::Inside,
        );
        if response.has_focus() {
            painter.rect_stroke(
                rect,
                4.0,
                egui::Stroke::new(1.0_f32, MUTED),
                egui::StrokeKind::Inside,
            );
        }
        if live {
            painter.circle_filled(egui::pos2(rect.left() + 10.0, rect.center().y), 3.0, LIVE);
        }
        let count_width = recordings
            .map(|count| {
                painter
                    .text(
                        egui::pos2(rect.right() - 8.0, rect.center().y),
                        egui::Align2::RIGHT_CENTER,
                        count.to_string(),
                        egui::FontId::proportional(11.0),
                        MUTED,
                    )
                    .width()
                    + 12.0
            })
            .unwrap_or(0.0);
        let mut inset = if live { 22.0 } else { 10.0 };
        if role.is_some() {
            crate::profile::paint_role_icon(
                ui,
                role,
                egui::Rect::from_min_size(
                    egui::pos2(rect.left() + inset, rect.center().y - 9.0),
                    egui::vec2(18.0, 18.0),
                ),
            );
            inset += 23.0;
        }
        let color = if selected {
            Color32::from_rgb(239, 242, 247)
        } else {
            Color32::from_rgb(209, 217, 229)
        };
        let mut text = egui::text::LayoutJob::simple_singleline(
            name.to_owned(),
            egui::FontId::proportional(13.0),
            color,
        );
        text.wrap.max_width = (rect.width() - inset - count_width - 8.0).max(1.0);
        text.wrap.max_rows = 1;
        let galley = ui.fonts_mut(|fonts| fonts.layout_job(text));
        painter.galley(
            egui::pos2(rect.left() + inset, rect.center().y - galley.size().y / 2.0),
            galley,
            color,
        );
    }
    response
        .on_hover_text(name)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn recording_title(vod: &Vod) -> &str {
    if vod.title.trim().is_empty() {
        "VOD"
    } else {
        &vod.title
    }
}

fn recording_overlaps(vod: &Vod, (start, end): (i64, i64)) -> bool {
    let parse = |text: &str| {
        time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339)
            .ok()
            .and_then(|time| i64::try_from(time.unix_timestamp_nanos() / 1_000_000).ok())
    };
    let Some(recording_start) = vod.started_at.as_deref().and_then(parse) else {
        return false;
    };
    if start >= end || recording_start >= end {
        return false;
    }
    match vod.ended_at.as_deref() {
        Some(text) => parse(text)
            .is_some_and(|recording_end| recording_end > start && recording_end > recording_start),
        // An archive still being finalized can have no end yet. The authenticated
        // replay metadata decides whether the selected pull is actually available.
        None => true,
    }
}

fn review_povs(
    live: &[Stream],
    vods: &[Vod],
    selected: &Stream,
    span: Option<(i64, i64)>,
) -> Vec<Stream> {
    // A saved raid's menu should not list unrelated broadcasts live today.
    let mut povs = if selected.recording_id.is_some() {
        Vec::new()
    } else {
        live.to_vec()
    };
    if let Some(span) = span {
        povs.extend(
            vods.iter()
                .filter(|vod| recording_overlaps(vod, span))
                .map(Vod::as_stream),
        );
    }
    // Refreshes of live status must never remove the selected saved recording.
    let same = |stream: &Stream| {
        stream.user_id == selected.user_id
            && stream.provider == selected.provider
            && stream.channel_id == selected.channel_id
            && stream.recording_id == selected.recording_id
    };
    if !povs.iter().any(same) {
        povs.push(selected.clone());
    }
    let selected_identity = pov_recording_identity(selected);
    // A live YouTube registration and its saved video are exact aliases. Keep
    // the active transport, but retain known archive bounds when deduplicating.
    let archive_ranges: std::collections::HashMap<_, _> = vods
        .iter()
        .filter_map(|vod| {
            let stream = vod.as_stream();
            Some((pov_recording_identity(&stream), stream.replay_range()?))
        })
        .collect();
    for stream in &mut povs {
        if stream.replay_range().is_none() {
            if let Some(&(start, end)) = archive_ranges.get(&pov_recording_identity(stream)) {
                stream.replay_start_ms = Some(start);
                stream.replay_end_ms = Some(end);
            }
        }
    }
    let mut seen = HashSet::new();
    povs.retain(|stream| {
        let identity = pov_recording_identity(stream);
        // Preserve the selected transport identity even if it was appended
        // after a saved/live alias. Never interrupt the current player to dedup.
        (identity != selected_identity || same(stream)) && seen.insert(identity)
    });
    povs
}

fn pov_recording_identity(stream: &Stream) -> (String, &'static str, String, Option<String>) {
    // YouTube registrations contain a video ID, so matching live/saved IDs are
    // exact aliases. Twitch registrations contain only a channel name; do not
    // infer an archive match from member/provider or raid-date proximity.
    let exact_youtube = stream.provider == Provider::Youtube
        && stream.channel_id.len() == 11
        && stream
            .channel_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        && stream
            .recording_id
            .as_deref()
            .is_none_or(|id| id == stream.channel_id);
    (
        stream.user_id.clone(),
        stream.provider.key(),
        stream.channel_id.clone(),
        if exact_youtube {
            None
        } else {
            stream.recording_id.clone()
        },
    )
}

fn recording_labels(vods: &[Vod], povs: &[Stream]) -> crate::review_ui::RecordingLabels {
    let wanted: HashSet<_> = povs
        .iter()
        .filter_map(|stream| {
            stream
                .recording_id
                .as_deref()
                .or_else(|| {
                    (stream.provider == Provider::Youtube).then_some(stream.channel_id.as_str())
                })
                .map(|id| format!("{}:{id}", stream.provider.key()))
        })
        .collect();
    vods.iter()
        .filter_map(|vod| {
            let key = format!("{}:{}", vod.provider.key(), vod.id);
            if !wanted.contains(&key) {
                return None;
            }
            let when = crate::stream_time::recording_local_time(vod)
                .map(|(at, zone)| {
                    format!(
                        "{} {} · {:02}:{:02} {zone}",
                        at.day(),
                        &at.month().to_string()[..3],
                        at.hour(),
                        at.minute()
                    )
                })
                .unwrap_or_else(|| "VOD date unavailable".into());
            Some((
                key,
                crate::review_ui::RecordingLabel {
                    when,
                    title: recording_title(vod).to_owned(),
                },
            ))
        })
        .collect()
}

fn recording_day(vod: &Vod) -> String {
    crate::stream_time::recording_local_time(vod)
        .map(|(at, _)| at.date().to_string())
        .unwrap_or_default()
}

fn recording_day_label(day: &str) -> String {
    let parts: Vec<_> = day.split('-').collect();
    if parts.len() == 3 {
        if let (Ok(year), Ok(month), Ok(day)) = (
            parts[0].parse::<i32>(),
            parts[1].parse::<u8>(),
            parts[2].parse::<u8>(),
        ) {
            if let Ok(month) = time::Month::try_from(month) {
                if time::Date::from_calendar_date(year, month, day).is_ok() {
                    return format!("{day} {month} {year}");
                }
            }
        }
    }
    "Date unavailable".into()
}

#[derive(Debug, PartialEq)]
enum ViewingAccountAction {
    Open,
    Clear,
}

fn viewing_account_control(
    ui: &mut egui::Ui,
    provider: &Provider,
    signed_in: bool,
    ready: bool,
) -> Option<ViewingAccountAction> {
    let mut action = None;
    ui.push_id(("viewing-account", provider.key()), |ui| {
        ui.add_sized(
            [56.0, 32.0],
            egui::Label::new(RichText::new(provider.label()).strong()),
        );
        let label = if signed_in { "Sign out" } else { "Sign in" };
        if ui.add_enabled(ready, interactive_button(label)).clicked() {
            action = Some(if signed_in {
                ViewingAccountAction::Clear
            } else {
                ViewingAccountAction::Open
            });
        }
    });
    action
}

fn interactive_button(label: &str) -> egui::Button<'_> {
    // Use the theme's interactive fill/stroke so hover, keyboard focus and
    // pressed feedback remain visible instead of fixing one color in all states.
    egui::Button::new(label)
        .corner_radius(8)
        .min_size(egui::vec2(80.0, 32.0))
}

pub(crate) fn action_button(label: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(label).color(Color32::from_rgb(239, 242, 247)))
        .fill(Color32::from_rgb(36, 41, 50))
        .stroke(egui::Stroke::new(1.0_f32, Color32::from_rgb(51, 58, 70)))
        .corner_radius(8)
        .min_size(egui::vec2(80.0, 32.0))
}

fn submission_status(stream: &Stream) -> &'static str {
    match stream.status {
        Status::Checking => "Link saved. Checking live status…",
        Status::Unknown => "Link saved. Live status couldn't be checked. Brick will retry.",
        Status::Live => "Live now.",
        Status::Offline => match stream.broadcast_state.as_deref() {
            Some("ended") => {
                "This broadcast has ended. Add your next broadcast's link to go live here again."
            }
            Some("upcoming") => "Scheduled. Brick will show you when this broadcast starts.",
            _ if stream.provider == Provider::Twitch => {
                "Channel saved. You'll appear automatically when you go live."
            }
            _ => "Broadcast saved. Brick will check when it goes live.",
        },
    }
}

fn live_people(streams: &[Stream]) -> Vec<&Stream> {
    let mut seen = HashSet::new();
    let mut people = Vec::new();
    for stream in streams {
        if seen.insert(&stream.user_id) {
            people.push(stream);
        }
    }
    people
}

pub(crate) fn access_token() -> Result<crate::guild::Access, streams::Error> {
    refreshed_token_result(discord_auth::refreshed_access_token())
}

fn refreshed_token_result(
    result: Result<Option<crate::guild::Access>, discord_auth::RefreshError>,
) -> Result<crate::guild::Access, streams::Error> {
    result
        .map_err(|error| streams::Error {
            retryable: false,
            message: error.message,
            access_denied: !error.retryable,
        })?
        .ok_or_else(|| streams::Error {
            retryable: false,
            message: "Please sign in with Discord.".to_string(),
            access_denied: true,
        })
}

pub(crate) fn player_url_for_playback(
    url: &str,
    playback: Option<&crate::review_ui::Playback>,
) -> String {
    let mut url = url::Url::parse(url).expect("Validated player URL");
    let recording = url
        .query_pairs()
        .find(|(key, _)| key == "recording")
        .map(|(_, id)| id.into_owned());
    url.set_query(None);
    if let Some(recording) = recording {
        url.query_pairs_mut().append_pair("recording", &recording);
    }
    if let Some(playback) = playback {
        url.query_pairs_mut()
            .append_pair("at", &format!("{:.3}", playback.seconds))
            .append_pair("broadcast", &playback.broadcast_id);
        if !playback.autoplay {
            url.query_pairs_mut().append_pair("paused", "1");
        }
        if playback.content_timing {
            url.query_pairs_mut().append_pair("timing", "content");
        }
    }
    url.into()
}

#[cfg(test)]
mod tests {
    #[test]
    fn background_log_checks_preserve_visible_vods() {
        let mut ui = super::StreamsUi::default();
        let visible = std::rc::Rc::new(vec![recording("987", "1")]);
        ui.recordings = Some(visible.clone());
        ui.recordings_attempted = true;
        ui.pov_revision = 42;
        ui.loading_recording_checks = true;
        let (tx, rx) = std::sync::mpsc::channel();
        ui.work = Some(rx);
        tx.send(Ok(super::ResultData::RecordingChecks(
            streams::Recordings {
                vods: vec![],
                can_delete_recordings: false,
                log_checks: vec![],
            },
        )))
        .unwrap();
        ui.tick(&eframe::egui::Context::default(), true, false);
        assert!(std::rc::Rc::ptr_eq(
            ui.recordings.as_ref().unwrap(),
            &visible
        ));
        assert_eq!(ui.pov_revision, 42);
    }

    #[test]
    fn guild_switch_drops_private_panel_but_keeps_personal_viewing_session() {
        let mut host = super::StreamsUi::default();
        host.bind_provider_account("fixture-account");
        let sessions = host.personal_provider_sessions();
        host.selected = Some(recording("987", "1").as_stream());
        host.notice = Some("Previous guild notice".into());
        host.review.open_recording();
        assert!(host.review.active());
        host.queue_provider_login(super::Provider::Youtube);
        let (tx, rx) = std::sync::mpsc::channel();
        host.work = Some(rx);
        host.clear_for_guild_switch();
        assert!(std::rc::Rc::ptr_eq(
            &sessions,
            &host.personal_provider_sessions()
        ));
        assert!(!sessions.ended_for_test());
        assert_eq!(host.provider_user_id.as_deref(), Some("fixture-account"));
        assert!(host.selected.is_none());
        assert!(!host.review.active());
        assert!(host.review.comparison_metadata().is_none());
        assert!(host.notice.is_none());
        assert!(host.pending_provider_login.is_empty());
        assert!(host.work.is_none());
        assert!(tx
            .send(Err("Stale guild result".to_string().into()))
            .is_err());
        host.stop_player();
        assert!(!sessions.ended_for_test());
        host.clear();
        assert!(sessions.ended_for_test());
        assert!(!std::rc::Rc::ptr_eq(
            &sessions,
            &host.personal_provider_sessions()
        ));
    }

    #[test]
    fn replay_selection_survives_same_account_renewal_and_clears_for_another_account() {
        let mut host = StreamsUi::default();
        host.bind_provider_account("first-account");
        let sessions = host.personal_provider_sessions();
        host.selected = Some(recording("987", "1").as_stream());
        host.review.open_recording();
        let (tx, rx) = std::sync::mpsc::channel();
        host.work = Some(rx);
        host.bind_provider_account("first-account");
        assert!(host.selected.is_some());
        assert!(host.review.active());
        assert!(host.work.is_some());
        host.bind_provider_account("second-account");
        assert!(host.selected.is_none());
        assert!(!host.review.active());
        assert!(host.review.comparison_metadata().is_none());
        assert!(host.work.is_none());
        assert!(sessions.ended_for_test());
        assert!(tx
            .send(Err("Stale account result".to_string().into()))
            .is_err());
    }

    #[test]
    fn viewing_sign_in_queue_is_bounded_and_needs_a_verified_account() {
        let mut ui = StreamsUi::default();
        for _ in 0..100 {
            ui.queue_provider_login(Provider::Youtube);
            ui.queue_provider_login(Provider::Twitch);
        }
        assert_eq!(ui.pending_provider_login.len(), 2);
        assert!(ui.take_pending_provider_login(true, true).is_none());
        assert!(ui.pending_provider_login.is_empty());
        ui.bind_provider_account("fixture-account");
        ui.queue_provider_login(Provider::Youtube);
        ui.queue_provider_login(Provider::Twitch);
        assert!(ui.take_pending_provider_login(false, true).is_none());
        assert!(ui.pending_provider_login.is_empty());
        ui.queue_provider_login(Provider::Youtube);
        ui.queue_provider_login(Provider::Twitch);
        assert!(ui.take_pending_provider_login(true, false).is_none());
        assert_eq!(ui.pending_provider_login.len(), 2);
        assert_eq!(
            ui.take_pending_provider_login(true, true),
            Some(Provider::Youtube)
        );
        assert_eq!(
            ui.take_pending_provider_login(true, true),
            Some(Provider::Twitch)
        );
        assert!(ui.take_pending_provider_login(true, true).is_none());
        ui.queue_provider_login(Provider::Youtube);
        assert!(ui.take_pending_provider_login(false, false).is_none());
        assert!(ui.pending_provider_login.is_empty());
    }

    #[test]
    fn stream_actions_keep_painted_geometry_on_hover() {
        crate::ui::tests::assert_static_button_hover(
            &["Twitch", "VODs", "Refresh", "Your streams"],
            |ui| {
                ui.horizontal(|ui| {
                    for label in ["Twitch", "VODs", "Refresh", "Your streams"] {
                        ui.add(super::action_button(label));
                    }
                });
            },
        );
    }
    #[test]
    fn fullscreen_toolbar_keeps_video_bounds_stable_with_long_pov_name() {
        for width in [720.0, 980.0, 1920.0] {
            let mut host = super::StreamsUi::default();
            let mut stream = recording("987", "1").as_stream();
            stream.name =
                "A player with a very long display name that must fit the fullscreen toolbar"
                    .into();
            host.selected = Some(stream);
            host.review.open_recording();
            let ctx = egui::Context::default();
            let mut previous = None;
            for _ in 0..3 {
                let output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(width, 560.0),
                        )),
                        ..Default::default()
                    },
                    |ui| host.draw_fullscreen(ui),
                );
                let video = host.player_rect.unwrap();
                assert!(video.top() <= 56.0 && video.left() >= 0.0 && video.right() <= width);
                if let Some(previous) = previous {
                    assert_eq!(video, previous);
                }
                previous = Some(video);
                assert!(output.shapes.iter().any(|shape| matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text() == "Choose a pull")));
            }
        }
    }

    #[test]
    fn native_wrapper_recovery_is_automatic_bounded_and_resets_on_new_selection() {
        let mut streams = super::StreamsUi::default();
        streams.recover_player("Temporary loading failure".into());
        assert!(streams.player_error.is_none());
        assert!(streams.player_attempted);
        assert!(streams.player_retry_at.is_some());
        assert_eq!(streams.player_retries, 1);
        streams.recover_player("Recording unavailable".into());
        assert!(streams.player_retry_at.is_none());
        assert_eq!(
            streams.player_error.as_deref(),
            Some("Recording unavailable")
        );
        assert_eq!(streams.player_retries, 1);
        streams.stop_player();
        streams.recover_player("A different recording".into());
        assert!(streams.player_error.is_none());
        assert!(streams.player_retry_at.is_some());
    }

    #[test]
    fn comparison_is_disposed_on_exit_inactive_view_and_authorization_loss() {
        let selected = crate::streams::Stream {
            user_id: "101".into(),
            raid_role: None,
            characters: Vec::new(),
            name: "Example player".into(),
            provider: crate::streams::Provider::Youtube,
            channel_id: "test-channel".into(),
            url: "https://www.youtube.com/watch?v=abcDEF_12-3".into(),
            status: crate::streams::Status::Offline,
            broadcast_state: None,
            recording_id: Some("abcDEF_12-3".into()),
            replay_start_ms: None,
            replay_end_ms: None,
        };
        for exit in 0..3 {
            let mut host = super::StreamsUi::default();
            host.comparison = Some(crate::review_compare_ui::Comparison::new(
                &host.review,
                selected.clone(),
                1000,
                false,
            ));
            match exit {
                0 => host.stop_player(),
                1 => {
                    host.tick(&eframe::egui::Context::default(), false, true);
                }
                _ => {
                    host.tick(&eframe::egui::Context::default(), true, false);
                }
            }
            assert!(host.comparison.is_none());
            assert!(host.player.is_none());
        }
    }

    use super::*;

    fn snapshot() -> Snapshot {
        serde_json::from_value(serde_json::json!({"streams":[{"userId":"1","name":"Guildmate","provider":"twitch","channelId":"guildmate","url":"https://www.twitch.tv/guildmate","status":"live"}],"ownStream":null,"providers":{"twitch":true,"youtube":true}})).unwrap()
    }

    fn recording(id: &str, member: &str) -> Vod {
        serde_json::from_value(serde_json::json!({
            "id":id,"userId":member,"name":"Guildmate","provider":"twitch",
            "url":format!("https://www.twitch.tv/videos/{id}"),"title":"Raid recording",
            "startedAt":"2026-09-08T08:00:00Z","endedAt":"2026-09-08T22:00:00Z"
        }))
        .unwrap()
    }

    #[test]
    fn a_guild_bookmark_opens_its_vod_from_the_list() {
        let mut bookmark = crate::bookmarks::sample("", 5_000);
        bookmark.source = crate::bookmarks::Source::Guild {
            pull: Box::new(
                serde_json::from_value(serde_json::json!({
                    "report": "abc", "id": 4, "encounter": 1, "difficulty": 5,
                    "report_start_ms": 0, "remaining": 12.5, "name": "Boss",
                    "kill": false, "last_phase": null,
                    "last_phase_is_intermission": false,
                    "start_ms": 1000, "end_ms": 301000
                }))
                .unwrap(),
            ),
            user_id: "1".into(),
            provider: "twitch".into(),
            recording_id: "987".into(),
        };
        let mut ui = StreamsUi::default();
        ui.bookmarks_open = true;
        ui.bookmark_wanted = Some(bookmark.clone());
        ui.open_wanted_bookmark(&[recording("111", "2"), recording("987", "1")]);
        assert_eq!(
            ui.selected.as_ref().unwrap().recording_id.as_deref(),
            Some("987")
        );
        assert!(ui.review.active() && ui.bookmark_wanted.is_none());
        // A removed VOD says so in place of opening another one.
        let mut ui = StreamsUi::default();
        ui.bookmark_wanted = Some(bookmark);
        ui.open_wanted_bookmark(&[recording("111", "2")]);
        assert!(ui.selected.is_none());
        assert_eq!(
            ui.notice.as_deref(),
            Some("This VOD is no longer in Brick.")
        );
    }

    #[test]
    fn offline_recording_selection_survives_live_refresh_and_expiry() {
        let ctx = egui::Context::default();
        let mut ui = StreamsUi::default();
        ui.open_recording(&recording("987", "1"));
        ui.snapshot = Some(Rc::new(snapshot()));
        ui.received_at = Some(Instant::now() - MAX_STALE);
        let mut live = snapshot();
        live.streams.clear();
        let (tx, rx) = mpsc::channel();
        ui.work = Some(rx);
        tx.send(Ok(ResultData::Snapshot(live))).unwrap();
        ui.tick(&ctx, true, true);
        assert_eq!(
            ui.selected.as_ref().unwrap().recording_id.as_deref(),
            Some("987")
        );
    }

    #[test]
    fn failed_preparation_retries_once_then_leaves_a_dismissible_error() {
        let mut ui = StreamsUi::default();
        let (tx, rx) = mpsc::channel();
        ui.player_work = Some(rx);
        ui.player_switch_pending = true;
        let now = Instant::now();
        assert!(!ui.preparation_expired(now));
        assert!(ui.preparation_expired(now + Duration::from_secs(30)));
        ui.recover_player("Failed to start".into());
        assert!(tx.send(Err("stale completion".to_string().into())).is_err());
        assert!(!ui.player_switch_pending);
        assert!(ui.player_retry_at.is_some());
        assert!(ui.player_preparing_since.is_none());
        assert!(ui.player_error.is_none());
        ui.recover_player("Failed again".into());
        assert!(ui.player_retry_at.is_none());
        assert_eq!(ui.player_error.as_deref(), Some("Failed again"));
        ui.stop_player();
        assert_eq!(ui.player_retries, 0);
        assert!(ui.player_work.is_none());
    }

    #[test]
    fn rapid_recording_switches_discard_every_previous_preparation() {
        let mut ui = StreamsUi::default();
        for id in 1..33 {
            let (tx, rx) = mpsc::channel();
            ui.player_work = Some(rx);
            ui.player_switch_pending = true;
            ui.player_preparing_since = Some(Instant::now());
            ui.open_recording(&recording(&id.to_string(), "2"));
            assert!(tx.send(Err("old recording".to_string().into())).is_err());
            assert!(ui.player_preparing_since.is_none());
            assert!(!ui.player_switch_pending);
            assert_eq!(
                ui.selected.as_ref().unwrap().recording_id.as_deref(),
                Some(id.to_string().as_str())
            );
        }
        ui.stop_player();
        assert!(ui.player_rect.is_none());
    }

    #[test]
    fn leaving_streams_during_a_vod_returns_to_the_library_and_discards_player_work() {
        let ctx = egui::Context::default();
        let mut ui = StreamsUi::default();
        ui.snapshot = Some(Rc::new(snapshot()));
        ui.received_at = Some(Instant::now());
        let (_tx, rx) = mpsc::channel();
        ui.work = Some(rx);
        // The recording's owner need not appear in the current live directory.
        ui.open_recording(&recording("987", "2"));
        ui.tick(&ctx, true, true);
        assert!(ui.review.active());
        let (prepare, rx) = mpsc::channel();
        ui.player_work = Some(rx);
        ui.player_switch_pending = true;

        ui.tick(&ctx, true, false);
        assert!(!ui.review.active());
        assert!(ui.recordings_open);
        assert!(ui.selected.is_none());
        assert!(ui.focused.is_none());
        assert!(ui.player_work.is_none());
        assert!(!ui.player_switch_pending);
        assert!(prepare
            .send(Err("Late preparation".to_string().into()))
            .is_err());

        ui.tick(&ctx, true, true);
        assert!(ui.recordings_open);
        assert!(ui.selected.is_none());
        assert!(ui.player_error.is_none());
        assert_eq!(live_people(&ui.snapshot.as_ref().unwrap().streams).len(), 1);
    }

    #[test]
    fn an_ended_review_cannot_draw_a_saved_recording_as_a_live_stream() {
        let ctx = egui::Context::default();
        let mut ui = StreamsUi::default();
        ui.snapshot = Some(Rc::new(snapshot()));
        // Explicitly leaving review must return a saved recording to the list.
        ui.selected = Some(recording("987", "2").as_stream());
        assert!(!ui.review.active());
        let _ = ctx.run_ui(egui::RawInput::default(), |root| ui.draw(root));
        assert!(ui.recordings_open);
        assert!(ui.selected.is_none());
        assert!(ui.player_rect.is_none());
    }

    #[test]
    fn removal_clears_matching_associations_and_player_preparation_only() {
        let removed = recording("987", "1");
        let other = recording("654", "1");
        let mut ui = StreamsUi::default();
        ui.recordings = Some(Rc::new(vec![removed.clone(), recording("987", "2"), other]));
        ui.open_recording(&removed);
        ui.confirm_remove_recording = Some(removed);
        let (tx, rx) = mpsc::channel();
        ui.player_work = Some(rx);
        ui.apply_recording_removal(&Provider::Twitch, "987");
        assert!(ui.selected.is_none());
        assert!(ui.recordings_open);
        assert!(ui.confirm_remove_recording.is_none());
        assert_eq!(ui.recordings.as_ref().unwrap()[0].id, "654");
        assert_eq!(ui.recordings.as_ref().unwrap().len(), 1);
        assert!(tx
            .send(Err("Obsolete player preparation".to_owned().into()))
            .is_err());
    }

    #[test]
    fn library_permission_and_confirmation_are_cleared_with_authorization() {
        let mut ui = StreamsUi::default();
        ui.can_delete_recordings = true;
        ui.recordings = Some(Rc::new(vec![recording("987", "1")]));
        ui.confirm_remove_recording = Some(recording("987", "1"));
        ui.tick(&egui::Context::default(), false, false);
        assert!(!ui.can_delete_recordings);
        assert!(ui.recordings.is_none());
        assert!(ui.confirm_remove_recording.is_none());
    }

    #[test]
    fn a_failed_vod_read_retries_quietly_without_clearing_confirmed_recordings() {
        let mut ui = StreamsUi::default();
        let recordings = Rc::new(vec![recording("987", "1")]);
        ui.recordings = Some(recordings.clone());
        ui.recordings_attempted = true;
        ui.loading_recordings = true;
        ui.last_attempt = Some(Instant::now());
        let (tx, rx) = mpsc::channel();
        ui.work = Some(rx);
        tx.send(Err("Discord is busy".to_owned().into())).unwrap();
        assert!(!ui.tick(&egui::Context::default(), true, false));
        assert!(Rc::ptr_eq(ui.recordings.as_ref().unwrap(), &recordings));
        assert!(ui.notice.is_none());
        assert!(!ui.recordings_due());
        ui.recordings_retry_at = Some(Instant::now() - Duration::from_secs(1));
        assert!(ui.recordings_due());
        ui.clear();
        assert!(ui.recordings.is_none());
        assert!(ui.recordings_retry_at.is_none());
    }

    #[test]
    fn temporary_token_refresh_failures_do_not_discard_stream_authorization() {
        let mut ui = StreamsUi::default();
        ui.recordings = Some(Rc::new(vec![recording("987", "1")]));
        let (tx, rx) = mpsc::channel();
        ui.work = Some(rx);
        let error = refreshed_token_result(Err(discord_auth::RefreshError {
            message: "Discord unavailable".into(),
            retryable: true,
        }))
        .unwrap_err();
        assert!(!error.access_denied);
        tx.send(Err(error)).unwrap();
        assert!(!ui.tick(&egui::Context::default(), true, false));
        assert_eq!(ui.recordings.as_ref().unwrap().len(), 1);
        assert!(refreshed_token_result(Ok(None)).unwrap_err().access_denied);
        assert!(
            refreshed_token_result(Err(discord_auth::RefreshError::rejected("Revoked".into(),)))
                .unwrap_err()
                .access_denied
        );
    }

    #[test]
    fn recorded_povs_include_long_preraid_and_unknown_end_without_other_nights() {
        let at = |s| {
            time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
                .unwrap()
                .unix_timestamp()
                * 1000
        };
        let span = (at("2026-09-08T18:00:00Z"), at("2026-09-08T21:00:00Z"));
        let first = recording("987", "1");
        let mut unknown_end = recording("654", "2");
        unknown_end.ended_at = None;
        let mut previous = recording("321", "3");
        previous.started_at = Some("2026-09-07T18:00:00Z".into());
        previous.ended_at = Some("2026-09-07T22:00:00Z".into());
        let mut future = recording("111", "4");
        future.started_at = Some("2026-09-09T18:00:00Z".into());
        let mut malformed = recording("222", "5");
        malformed.ended_at = Some("invalid".into());
        let vods = vec![first.clone(), unknown_end, previous, future, malformed];
        let result = review_povs(&[], &vods, &first.as_stream(), Some(span));
        assert_eq!(
            result
                .iter()
                .map(|s| s.recording_id.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["987", "654"]
        );
        assert_eq!(review_povs(&[], &[], &first.as_stream(), None).len(), 1);
    }

    #[test]
    fn youtube_aliases_deduplicate_but_distinct_archives_and_twitch_do_not() {
        let mut vod = recording("abcDEF_12-3", "1");
        vod.provider = Provider::Youtube;
        vod.url = "https://www.youtube.com/watch?v=abcDEF_12-3".into();
        let saved = vod.as_stream();
        let mut live = saved.clone();
        live.recording_id = None;
        live.status = Status::Live;
        live.replay_start_ms = None;
        live.replay_end_ms = None;
        assert_eq!(
            pov_recording_identity(&saved),
            pov_recording_identity(&live)
        );
        let start = time::OffsetDateTime::parse(
            "2026-09-08T18:00:00Z",
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap()
        .unix_timestamp()
            * 1000;
        let span = (start, start + 10_800_000);
        let mut other = vod.clone();
        other.id = "xyzDEF_12-3".into();
        let result = review_povs(&[live.clone()], &[vod.clone(), other], &live, Some(span));
        assert_eq!(
            result
                .iter()
                .filter(|stream| stream.channel_id == live.channel_id)
                .count(),
            1
        );
        assert_eq!(result.len(), 2, "Distinct archives must remain available");
        assert_eq!(
            result
                .iter()
                .find(|stream| stream.channel_id == live.channel_id)
                .unwrap()
                .replay_range(),
            saved.replay_range()
        );
        assert!(saved.replay_range().is_some());
        assert!(result
            .iter()
            .any(|stream| stream.channel_id == live.channel_id && stream.recording_id.is_none()));
        let result = review_povs(&[live], &[vod], &saved, Some(span));
        assert!(result
            .iter()
            .any(|stream| stream.recording_id == saved.recording_id));
        let twitch_saved = recording("987", "1").as_stream();
        let mut twitch_live = twitch_saved.clone();
        twitch_live.recording_id = None;
        assert_ne!(
            pov_recording_identity(&twitch_live),
            pov_recording_identity(&twitch_saved)
        );
        let mut different = saved.clone();
        different.recording_id = Some("xyzDEF_12-3".into());
        different.channel_id = "xyzDEF_12-3".into();
        assert_ne!(
            pov_recording_identity(&saved),
            pov_recording_identity(&different)
        );
    }

    #[test]
    fn archive_labels_use_cached_date_time_and_title_without_changing_member_name() {
        let first = recording("987", "1");
        let mut second = recording("654", "1");
        second.started_at = Some("2026-09-08T16:15:00Z".into());
        second.title = "Second recording".into();
        let povs = [first.as_stream(), second.as_stream()];
        let labels = recording_labels(&[first, second], &povs);
        let a = crate::review_ui::recording_label(&labels, &povs[0]).unwrap();
        let b = crate::review_ui::recording_label(&labels, &povs[1]).unwrap();
        assert_ne!(a.when, b.when);
        assert_eq!(b.title, "Second recording");
        assert!(b.when.contains("18:15 CEST"));
        assert_eq!(povs[0].name, povs[1].name);
    }

    #[test]
    fn pov_labels_and_review_heading_use_the_same_local_day_as_pull_cards() {
        for (stamp, expected_day, expected_when) in [
            ("2026-09-30T22:06:00Z", "2026-10-01", "1 Oct · 00:06 CEST"),
            ("2026-12-31T23:06:00Z", "2027-01-01", "1 Jan · 00:06 CET"),
            ("2026-10-25T01:30:00Z", "2026-10-25", "25 Oct · 02:30 CET"),
        ] {
            let mut vod = recording("987", "1");
            vod.started_at = Some(stamp.into());
            let stream = vod.as_stream();
            let original_start = stream.replay_start_ms;
            let labels =
                recording_labels(std::slice::from_ref(&vod), std::slice::from_ref(&stream));
            assert_eq!(
                crate::review_ui::recording_label(&labels, &stream)
                    .unwrap()
                    .when,
                expected_when
            );
            assert_eq!(recording_day(&vod), expected_day);
            assert_eq!(
                crate::stream_time::pull_start_time(original_start.unwrap())
                    .unwrap()
                    .0
                    .date()
                    .to_string(),
                expected_day
            );
            assert_eq!(vod.as_stream().replay_start_ms, original_start);
        }
    }

    #[test]
    fn preparing_saved_replay_keeps_its_recording_identity_for_latest_seek() {
        let url =
            "https://brick.example/v1/streams/player/1/twitch?recording=987&at=1&broadcast=old";
        let playback = crate::review_ui::Playback {
            seconds: 125.25,
            autoplay: false,
            broadcast_id: "321".into(),
            public_url: String::new(),
            content_timing: false,
        };
        let parsed = url::Url::parse(&player_url_for_playback(url, Some(&playback))).unwrap();
        let query: std::collections::HashMap<_, _> = parsed.query_pairs().collect();
        assert_eq!(query["recording"], "987");
        assert_eq!(query["at"], "125.250");
        assert_eq!(query["broadcast"], "321");
        assert_eq!(query["paused"], "1");
        let plain = url::Url::parse(&player_url_for_playback(url, None)).unwrap();
        assert_eq!(plain.query(), Some("recording=987"));
    }

    #[test]
    fn content_player_timing_is_explicit_and_removed_when_playback_changes() {
        let base = "https://brick.example/v1/streams/player/1/youtube?recording=abcDEF_12-3";
        let mut playback = crate::review_ui::Playback {
            seconds: 12.25,
            autoplay: false,
            broadcast_id: "abcDEF_12-3".into(),
            public_url: String::new(),
            content_timing: true,
        };
        let content = player_url_for_playback(base, Some(&playback));
        let parsed = url::Url::parse(&content).unwrap();
        assert_eq!(
            parsed
                .query_pairs()
                .filter(|(key, _)| key == "timing")
                .count(),
            1
        );
        assert_eq!(
            parsed
                .query_pairs()
                .find(|(key, _)| key == "timing")
                .unwrap()
                .1,
            "content"
        );
        playback.content_timing = false;
        let legacy = url::Url::parse(&player_url_for_playback(&content, Some(&playback))).unwrap();
        assert!(!legacy.query_pairs().any(|(key, _)| key == "timing"));
        let plain = url::Url::parse(&player_url_for_playback(&content, None)).unwrap();
        assert_eq!(plain.query(), Some("recording=abcDEF_12-3"));
    }

    #[test]
    fn player_preparation_uses_the_latest_pull_position_and_pause_intent() {
        let earlier =
            "https://brick.example/v1/streams/player/101/youtube?at=30&broadcast=abcDEF_12-3";
        let latest = crate::review_ui::Playback {
            seconds: 151.375,
            autoplay: false,
            broadcast_id: "abcDEF_12-3".into(),
            public_url: String::new(),
            content_timing: false,
        };
        let url = url::Url::parse(&player_url_for_playback(earlier, Some(&latest))).unwrap();
        assert_eq!(
            url.query_pairs().find(|(key, _)| key == "at").unwrap().1,
            "151.375"
        );
        assert_eq!(
            url.query_pairs()
                .find(|(key, _)| key == "paused")
                .unwrap()
                .1,
            "1"
        );
        assert_eq!(url.query_pairs().count(), 3);
        assert!(url::Url::parse(&player_url_for_playback(earlier, None))
            .unwrap()
            .query()
            .is_none());
    }

    #[test]
    fn another_tab_keeps_the_selection_and_drops_only_what_was_being_prepared() {
        let ctx = egui::Context::default();
        let mut ui = StreamsUi::default();
        let live = snapshot();
        ui.selected = live.streams.first().cloned();
        ui.snapshot = Some(Rc::new(live));
        ui.received_at = Some(Instant::now());
        let (tx, rx) = mpsc::channel();
        ui.player_work = Some(rx);
        ui.player_attempted = true;
        ui.player_preparing_since = Some(Instant::now());
        ui.set_away(true);
        ui.tick(&ctx, true, false);
        // The stream is asked for again on return, by the usual first attempt.
        assert!(ui.selected.is_some());
        assert!(tx.send(Err("stale".to_string().into())).is_err());
        assert!(!ui.player_attempted && ui.player_preparing_since.is_none());
        assert!(ui.player.is_none() && !ui.player_switch_pending);
        // With no player there is nothing to serve, so Brick does not keep waking.
        assert!(ui.repaint_after(false) > Duration::from_secs(1));
    }

    #[test]
    fn a_player_rests_on_another_tab_only_while_its_page_is_quiet() {
        let ctx = egui::Context::default();
        let away = |player: StreamPlayer, parked: bool| {
            let mut ui = StreamsUi::default();
            let live = snapshot();
            ui.selected = live.streams.first().cloned();
            ui.snapshot = Some(Rc::new(live));
            ui.received_at = Some(Instant::now());
            ui.player = Some(player);
            ui.player_switch_pending = parked;
            ui.set_away(true);
            ui
        };
        let reports = |visible: bool, ready: bool, playing: bool| {
            let mut player = StreamPlayer::reusable();
            player.report(visible, ready, playing);
            player
        };
        let asked = |ui: &StreamsUi| ui.player.as_ref().unwrap().asked();

        // Watching a stream: paused and parked for the stream they come back to.
        let mut ui = away(reports(true, true, true), false);
        ui.tick(&ctx, true, false);
        assert!(ui.player.is_some() && ui.player_switch_pending);
        assert!(ui.selected.is_some());
        let paused = asked(&ui);
        assert!(paused > 0, "Its Pause went out as they left");
        // Paused and hidden, it stays, and is asked nothing more: a Pause
        // sent again every frame could never be found unconfirmed.
        ui.player.as_mut().unwrap().report(false, true, false);
        ui.tick(&ctx, true, false);
        ui.tick(&ctx, true, false);
        assert!(ui.player.is_some() && ui.player_switch_pending);
        assert_eq!(asked(&ui), paused);
        assert_eq!(ui.repaint_after(false), Duration::from_millis(500));
        // Its page plays although it is hidden: closed, as leaving the tab
        // closed every player before. The stream stays selected.
        ui.player.as_mut().unwrap().report(false, true, true);
        ui.tick(&ctx, true, false);
        assert!(ui.player.is_none() && !ui.player_switch_pending);
        assert!(ui.selected.is_some());

        // The page plays on and never confirms the Pause: kept for the time
        // every command gets, then closed.
        let mut ui = away(reports(false, true, true), true);
        let player = ui.player.as_mut().unwrap();
        player.pause_unconfirmed_for(StreamPlayer::PAUSE_GRACE / 2);
        ui.tick(&ctx, true, false);
        assert!(ui.player.is_some());
        let player = ui.player.as_mut().unwrap();
        player.pause_unconfirmed_for(StreamPlayer::PAUSE_GRACE);
        ui.tick(&ctx, true, false);
        assert!(ui.player.is_none());

        // Something is still asked of the page as they leave: closed as before.
        let mut player = reports(true, true, true);
        player.pause_unconfirmed_for(Duration::ZERO);
        let mut ui = away(player, false);
        ui.tick(&ctx, true, false);
        assert!(ui.player.is_none());
        // Still opening: closed as before.
        let mut ui = away(reports(true, false, false), false);
        ui.tick(&ctx, true, false);
        assert!(ui.player.is_none());
        // One that cannot take the next stream: closed as before.
        let mut player = StreamPlayer::detached();
        player.report(true, true, true);
        let mut ui = away(player, false);
        ui.tick(&ctx, true, false);
        assert!(ui.player.is_none());

        // Hidden to the tray, the kept player closes like any other.
        let mut ui = away(reports(false, true, false), true);
        ui.tick(&ctx, true, false);
        assert!(ui.player.is_some());
        ui.set_away(false);
        ui.tick(&ctx, true, false);
        assert!(ui.player.is_none());
    }

    #[test]
    fn losing_authorization_discards_private_data_and_late_results() {
        let mut ui = StreamsUi::default();
        ui.snapshot = Some(Rc::new(snapshot()));
        ui.drafts[0] = "https://twitch.tv/privateguildmate".into();
        let (tx, rx) = mpsc::channel();
        ui.work = Some(rx);
        ui.tick(&egui::Context::default(), false, false);
        assert!(ui.snapshot.is_none());
        assert!(ui.drafts.iter().all(String::is_empty));
        assert!(tx.send(Ok(ResultData::Snapshot(snapshot()))).is_err());
    }

    #[test]
    fn saved_submission_waits_for_verification_without_reporting_failure() {
        let mut ui = StreamsUi::default();
        let ctx = egui::Context::default();
        for (status, unverified, expected) in [
            ("checking", 0, "Checking live status"),
            ("offline", 0, "automatically when you go live"),
            ("live", 0, "Live now"),
            ("unknown", 1, "couldn't be checked"),
        ] {
            let snapshot: Snapshot = serde_json::from_value(serde_json::json!({
                "streams": [],
                "ownStreams": [{"userId":"1","name":"Me","provider":"twitch",
                    "channelId":"mychannel","url":"https://www.twitch.tv/mychannel","status":status}],
                "providers": {"twitch":true,"youtube":true},
                "unverifiedCount": unverified
            })).unwrap();
            let (tx, rx) = mpsc::channel();
            ui.work = Some(rx);
            tx.send(Ok(ResultData::Snapshot(snapshot))).unwrap();
            ui.tick(&ctx, true, false);
            assert!(ui.notice.is_none());
            let current = ui.snapshot.as_ref().unwrap();
            assert!(submission_status(&current.own_streams[0]).contains(expected));
            assert_eq!(current.unverified_count, unverified);
            assert!(ui.selected.is_none());
        }
    }

    #[test]
    fn viewing_buttons_follow_the_session_and_wait_for_protected_storage() {
        for provider in [Provider::Youtube, Provider::Twitch] {
            for (signed_in, ready, label) in [
                (false, true, "Sign in"),
                (true, true, "Sign out"),
                (false, false, "Sign in"),
            ] {
                let ctx = egui::Context::default();
                let frame = |events| {
                    let mut action = None;
                    let output = ctx.run_ui(
                        egui::RawInput {
                            events,
                            ..Default::default()
                        },
                        |ui| {
                            ui.horizontal(|ui| {
                                action = viewing_account_control(ui, &provider, signed_in, ready);
                            });
                        },
                    );
                    (action, output)
                };
                frame(vec![]);
                let (action, output) = frame(vec![]);
                assert_eq!(action, None);
                let mut button = None;
                for shape in output.shapes {
                    if let egui::epaint::Shape::Text(text) = shape.shape {
                        assert!(![
                            "Continue sign-in",
                            "Manage sign-in",
                            "Clear viewing session"
                        ]
                        .contains(&text.galley.text()));
                        if text.galley.text() == label {
                            button = Some(text.pos + text.galley.size() * 0.5);
                        }
                    }
                }
                let pos = button.expect("The sign-in action remains available");
                frame(vec![egui::Event::PointerMoved(pos)]);
                frame(vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                }]);
                let (action, _) = frame(vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                }]);
                assert_eq!(
                    action,
                    if !ready {
                        None
                    } else if signed_in {
                        Some(ViewingAccountAction::Clear)
                    } else {
                        Some(ViewingAccountAction::Open)
                    }
                );
            }
        }
    }

    #[test]
    fn viewing_dialog_buttons_click_and_toolbar_stays_in_bounds_when_it_wraps() {
        fn labels(output: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
            output
                .shapes
                .iter()
                .filter_map(|shape| {
                    if let egui::epaint::Shape::Text(text) = &shape.shape {
                        Some((
                            text.galley.text().into(),
                            egui::Rect::from_min_size(text.pos, text.galley.size()),
                        ))
                    } else {
                        None
                    }
                })
                .collect()
        }
        for width in [360.0, 480.0, 720.0, 980.0, 1440.0] {
            let ctx = egui::Context::default();
            crate::ui::tests::apply_style(&ctx);
            let mut streams = StreamsUi::default();
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(width, 560.0));
            let frame = |streams: &mut StreamsUi, events| {
                ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        streams.draw_toolbar(ui);
                        streams.draw_viewing_accounts(ui.ctx());
                    },
                )
            };
            let mut position = None;
            for vods in [false, true, false] {
                streams.recordings_open = vods;
                frame(&mut streams, vec![]);
                let output = frame(&mut streams, vec![]);
                let labels = labels(&output);
                let (_, viewing) = labels
                    .iter()
                    .find(|(label, _)| label == "Player sign-in")
                    .unwrap();
                assert!(screen.contains_rect(*viewing), "{width}: {viewing:?}");
                let (_, mode) = labels
                    .iter()
                    .find(|(label, _)| label == if vods { "Live streams" } else { "VODs" })
                    .unwrap();
                // The fourth tab, Bookmarks, moved the one-row toolbar up from 640.
                if width >= 980.0 {
                    assert!(mode.right() < viewing.left());
                    assert!((viewing.center().y - mode.center().y).abs() < 1.0);
                    if let Some(previous) = position {
                        assert_eq!(previous, viewing.center());
                    }
                }
                position = Some(viewing.center());
                for (_, rect) in labels {
                    assert!(screen.contains_rect(rect), "{width}: {rect:?}");
                }
            }
            let click = |streams: &mut StreamsUi, pos| {
                frame(streams, vec![egui::Event::PointerMoved(pos)]);
                for pressed in [true, false] {
                    frame(
                        streams,
                        vec![egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        }],
                    );
                }
            };
            click(&mut streams, position.unwrap());
            assert!(streams.viewing_open);
            for _ in 0..3 {
                frame(&mut streams, vec![]);
            }
            let output = frame(&mut streams, vec![]);
            let labels = labels(&output);
            let buttons = labels
                .iter()
                .filter(|(label, _)| label == "Sign in")
                .map(|(_, rect)| rect.center())
                .collect::<Vec<_>>();
            assert_eq!(buttons.len(), 2);
            for provider in ["YouTube", "Twitch", "Done"] {
                assert!(labels
                    .iter()
                    .any(|(label, rect)| label == provider && screen.contains_rect(*rect)));
            }
            for (pos, provider) in buttons
                .into_iter()
                .zip([Provider::Youtube, Provider::Twitch])
            {
                click(&mut streams, pos);
                assert_eq!(streams.pending_provider_login.pop_front(), Some(provider));
            }
            let done = labels
                .iter()
                .find(|(label, _)| label == "Done")
                .unwrap()
                .1
                .center();
            click(&mut streams, done);
            assert!(!streams.viewing_open);
        }
    }

    #[test]
    fn streams_toolbar_and_sign_in_controls_show_hover_and_pressed_feedback() {
        for label in [
            "Player sign-in",
            "VODs",
            "Live streams",
            "Refresh",
            "Your streams",
            "Sign in",
            "Sign out",
        ] {
            let ctx = egui::Context::default();
            crate::ui::tests::apply_style(&ctx);
            ctx.global_style_mut(|style| style.animation_time = 0.0);
            let mut streams = StreamsUi {
                recordings_open: label == "Live streams",
                ..Default::default()
            };
            let mut frame = |events| {
                ctx.run_ui(
                    egui::RawInput {
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        if matches!(label, "Sign in" | "Sign out") {
                            ui.add(interactive_button(label));
                        } else {
                            streams.draw_toolbar(ui);
                        }
                    },
                )
            };
            frame(vec![]);
            let idle = frame(vec![]);
            let position = idle
                .shapes
                .iter()
                .find_map(|shape| {
                    if let egui::epaint::Shape::Text(text) = &shape.shape {
                        (text.galley.text() == label).then_some(text.pos + text.galley.size() * 0.5)
                    } else {
                        None
                    }
                })
                .unwrap();
            let fills = |output: egui::FullOutput| {
                output
                    .shapes
                    .into_iter()
                    .filter_map(|shape| {
                        if let egui::epaint::Shape::Rect(rect) = shape.shape {
                            rect.rect.contains(position).then_some(rect.fill)
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>()
            };
            let hovered = frame(vec![egui::Event::PointerMoved(position)]);
            let pressed = frame(vec![egui::Event::PointerButton {
                pos: position,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }]);
            let hovered = fills(hovered);
            if matches!(label, "Refresh" | "Your streams") && !presence::configured() {
                assert_eq!(fills(idle), hovered, "disabled {label}");
                assert_eq!(fills(pressed), hovered, "disabled {label}");
            } else {
                assert_ne!(fills(idle), hovered, "hover {label}");
                assert_ne!(fills(pressed), hovered, "press {label}");
            }
        }
    }

    #[test]
    fn stream_editor_shrinks_after_expanding_links_and_keeps_its_header_in_place() {
        let mut streams = StreamsUi::default();
        let mut current = snapshot();
        current.own_streams.push(current.streams[0].clone());
        current.own_youtube_channel = Some(crate::youtube_account::Channel {
            channel_id: "UC1234567890123456789012".into(),
            title: "Fixture YouTube channel".into(),
            url: "https://www.youtube.com/channel/UC1234567890123456789012".into(),
        });
        streams.snapshot = Some(Rc::new(current));
        streams.edit_open = true;
        let ctx = egui::Context::default();
        let mut time = 0.0;
        let mut frame = |size: egui::Vec2, events| {
            time += 0.1;
            let output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ui| streams.draw_editor(ui.ctx()),
            );
            let rect = ctx
                .memory(|memory| memory.area_rect(egui::Id::new("stream-editor")))
                .unwrap();
            let labels: Vec<_> = output
                .shapes
                .into_iter()
                .filter_map(|shape| {
                    if let egui::epaint::Shape::Text(text) = shape.shape {
                        Some((
                            text.galley.text().to_owned(),
                            egui::Rect::from_min_size(text.pos, text.galley.size()),
                        ))
                    } else {
                        None
                    }
                })
                .collect();
            (rect, labels)
        };
        let size = egui::vec2(980.0, 1000.0);
        for _ in 0..8 {
            frame(size, vec![]);
        }
        let baseline = frame(size, vec![]).0;
        let mut expanded = [false, false];
        for index in [0, 1, 0, 1, 1, 0, 1, 0] {
            let (_, labels) = frame(size, vec![]);
            let pos = labels
                .iter()
                .filter(|(label, _)| label == "Use a link instead")
                .nth(index)
                .unwrap()
                .1
                .center();
            frame(size, vec![egui::Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                frame(
                    size,
                    vec![egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    }],
                );
            }
            for _ in 0..8 {
                frame(size, vec![]);
            }
            expanded[index] = !expanded[index];
            let (rect, labels) = frame(size, vec![]);
            assert_eq!(rect.height() > baseline.height(), expanded.contains(&true));
            assert_eq!(
                rect.top(),
                baseline.top(),
                "Opening a section must not move its header"
            );
            assert_eq!(rect.width(), baseline.width());
            let done = labels.iter().find(|(label, _)| label == "Done").unwrap().1;
            assert!(
                rect.bottom() - done.bottom() < 32.0,
                "Footer must not consume spare height: {rect:?} {done:?}"
            );
        }
        assert_eq!(
            frame(size, vec![]).0,
            baseline,
            "Collapsing both sections restores the compact size"
        );
        for size in [
            egui::vec2(720.0, 560.0),
            egui::vec2(980.0, 720.0),
            egui::vec2(1440.0, 900.0),
        ] {
            for _ in 0..8 {
                frame(size, vec![]);
            }
            let (rect, labels) = frame(size, vec![]);
            assert!(
                egui::Rect::from_min_size(egui::Pos2::ZERO, size).contains_rect(rect),
                "{size:?}: {rect:?}"
            );
            assert!((rect.center().x - size.x / 2.0).abs() < 1.0);
            assert!(labels
                .iter()
                .any(|(label, bounds)| label == "Done" && rect.contains_rect(*bounds)));
        }
    }

    #[test]
    fn stream_editor_tucks_links_behind_shared_channels_without_hiding_removal() {
        for shared in [false, true] {
            let mut streams = StreamsUi::default();
            let mut current = snapshot();
            if shared {
                current.own_streams.push(current.streams[0].clone());
                current.own_youtube_channel = Some(crate::youtube_account::Channel {
                    channel_id: "UC1234567890123456789012".into(),
                    title: "Fixture YouTube channel".into(),
                    url: "https://www.youtube.com/channel/UC1234567890123456789012".into(),
                });
            }
            streams.snapshot = Some(Rc::new(current));
            streams.edit_open = true;
            streams.drafts = [
                "twitch-draft-fixture".into(),
                "youtube-draft-fixture".into(),
            ];
            let ctx = egui::Context::default();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(980.0, 1000.0),
                )),
                ..Default::default()
            };
            let mut labels = Vec::new();
            for _ in 0..3 {
                let output = ctx.run_ui(input.clone(), |ui| streams.draw_editor(ui.ctx()));
                labels = output
                    .shapes
                    .iter()
                    .filter_map(|shape| match &shape.shape {
                        egui::epaint::Shape::Text(text) => Some(text.galley.text().to_owned()),
                        _ => None,
                    })
                    .collect();
            }
            for draft in &streams.drafts {
                assert_eq!(labels.contains(draft), !shared);
            }
            if shared {
                for label in [
                    "Shared here: guildmate",
                    "Shared here: Fixture YouTube channel",
                    "Stop sharing",
                ] {
                    assert!(labels.iter().any(|value| value == label), "{label}");
                }
                assert_eq!(
                    labels
                        .iter()
                        .filter(|value| *value == "Stop sharing")
                        .count(),
                    2
                );
                assert_eq!(
                    labels
                        .iter()
                        .filter(|value| *value == "Use a link instead")
                        .count(),
                    2
                );
            }
            assert!(!labels
                .iter()
                .any(|label| label == "SET UP ONCE" || label == "OPTIONAL"));
            assert!(streams.work.is_none());
            assert!(!streams.youtube.busy());
            assert!(!streams.twitch.busy());
        }
    }

    #[test]
    fn stream_editor_stays_above_the_player_placeholder_and_closes_with_escape() {
        let mut streams = StreamsUi::default();
        let current = snapshot();
        streams.selected = current.streams.first().cloned();
        streams.snapshot = Some(Rc::new(current));
        streams.edit_open = true;
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(980.0, 720.0),
            )),
            ..Default::default()
        };
        let covered = egui::pos2(490.0, 400.0);
        // Exercise the real editor above a root-layer video surface even in
        // development builds with no presence API configured.
        for _ in 0..3 {
            let _ = ctx.run_ui(input.clone(), |ui| {
                ui.painter().rect_filled(ui.max_rect(), 0.0, Color32::BLACK);
                streams.draw_editor(ui.ctx());
            });
        }
        let modal_layer = ctx
            .memory(|memory| memory.top_modal_layer())
            .expect("Editor blocks background input");
        assert_eq!(
            ctx.layer_id_at(covered),
            Some(modal_layer),
            "The stream must not cover the registration fields"
        );
        let mut escape = input;
        escape.events.push(egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run_ui(escape, |ui| streams.draw_editor(ui.ctx()));
        assert!(!streams.edit_open);
        assert!(
            streams.selected.is_some(),
            "Closing setup preserves the stream selection"
        );
    }

    #[test]
    fn waiting_for_stream_requests_does_not_animate_the_native_window() {
        let mut streams = StreamsUi::default();
        let (_tx, rx) = mpsc::channel();
        streams.work = Some(rx);
        streams.snapshot = Some(Rc::new(snapshot()));
        let ctx = egui::Context::default();
        for _ in 0..5 {
            let _ = ctx.run_ui(egui::RawInput::default(), |ui| streams.draw(ui));
        }
        let output = ctx.run_ui(egui::RawInput::default(), |ui| streams.draw(ui));
        assert!(
            output.viewport_output[&egui::ViewportId::ROOT].repaint_delay > Duration::from_secs(1)
        );
    }

    #[test]
    fn ended_or_changed_stream_clears_selection_and_player_work() {
        let mut ui = StreamsUi::default();
        ui.selected = Some(snapshot().streams.remove(0));
        let mut ended = snapshot();
        ended.streams.clear();
        let (tx, rx) = mpsc::channel();
        ui.work = Some(rx);
        tx.send(Ok(ResultData::Snapshot(ended))).unwrap();
        ui.tick(&egui::Context::default(), true, false);
        assert!(ui.selected.is_none());
        assert!(ui.notice.is_none());
    }

    #[test]
    fn unverified_live_data_expires_even_when_hidden() {
        let mut ui = StreamsUi::default();
        ui.snapshot = Some(Rc::new(snapshot()));
        ui.selected = Some(snapshot().streams.remove(0));
        ui.received_at = Some(Instant::now() - MAX_STALE);
        ui.tick(&egui::Context::default(), true, false);
        assert!(ui.snapshot.is_none());
        assert!(ui.selected.is_none());
    }

    #[test]
    fn dual_platform_streams_share_one_player_sidebar_entry() {
        let mut snapshot = snapshot();
        let mut youtube = snapshot.streams[0].clone();
        youtube.provider = Provider::Youtube;
        youtube.channel_id = "abcDEF_12-3".into();
        snapshot.streams.push(youtube);
        assert_eq!(live_people(&snapshot.streams).len(), 1);
    }

    #[test]
    fn recording_dates_remain_readable_and_auth_loss_clears_history() {
        let vods: Vec<Vod> = serde_json::from_value(serde_json::json!([
            {"userId":"2", "name":"Zed", "provider":"youtube", "url":"https://www.youtube.com/watch?v=abcDEF_12-3", "title":"Raid", "startedAt":"2026-09-08T18:00:00Z"},
            {"userId":"1", "name":"Andy", "provider":"twitch", "url":"https://www.twitch.tv/videos/1", "title":"Raid", "startedAt":"2026-09-07T18:00:00Z"},
            {"userId":"1", "name":"Andy", "provider":"youtube", "url":"https://www.youtube.com/watch?v=abcDEF_12-3", "title":"Raid", "startedAt":"2026-09-07T18:00:00Z"}
        ])).unwrap();
        assert_eq!(recording_day(&vods[1]), recording_day(&vods[2]));
        assert_eq!(
            recording_day_label(&recording_day(&vods[0])),
            "8 September 2026"
        );
        assert_eq!(recording_day_label("2026-02-30"), "Date unavailable");
        let mut ui = StreamsUi::default();
        ui.recordings = Some(Rc::new(vods));
        ui.recordings_open = true;
        ui.tick(&egui::Context::default(), false, true);
        assert!(ui.recordings.is_none());
        assert!(!ui.recordings_open);
    }

    // Explicitly opt in with the local fixture and its isolated Secret Service
    // profile. This renders the actual native media child without starting the
    // add-on watcher or changing the production application/session.
    #[cfg(target_os = "linux")]
    mod native_smoke {
        use super::*;
        use raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
        use std::{
            collections::HashSet,
            sync::{Arc, Mutex},
        };
        use x11rb::{
            connection::Connection as _,
            protocol::xproto::{ConnectionExt as _, ImageFormat, ImageOrder, MapState},
        };

        #[derive(Default)]
        struct Outcome {
            complete: bool,
            failure: Option<String>,
            captures: Vec<String>,
        }

        struct Driver {
            streams: StreamsUi,
            outcome: Arc<Mutex<Outcome>>,
            started: Instant,
            phase_started: Instant,
            phase: u8,
            baseline: Option<HashSet<u32>>,
            media_children: Vec<u32>,
            sampled_media: bool,
            clicked_media: bool,
            cycles: u8,
            drop_probe: Option<Box<dyn Fn() -> bool>>,
        }

        fn resource_sample(label: &str) -> (usize, usize) {
            let mut processes = Vec::new();
            for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
                let Some(pid) = entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.parse::<u32>().ok())
                else {
                    continue;
                };
                let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                    continue;
                };
                let Some(end) = stat.rfind(')') else {
                    continue;
                };
                let fields: Vec<_> = stat[end + 2..].split_whitespace().collect();
                if fields.len() < 13 {
                    continue;
                }
                let Some(parent) = fields[1].parse::<u32>().ok() else {
                    continue;
                };
                let ticks =
                    fields[11].parse::<u64>().unwrap_or(0) + fields[12].parse::<u64>().unwrap_or(0);
                let rss = std::fs::read_to_string(entry.path().join("status"))
                    .ok()
                    .and_then(|text| {
                        text.lines()
                            .find(|line| line.starts_with("VmRSS:"))
                            .and_then(|line| line.split_whitespace().nth(1))
                            .and_then(|value| value.parse::<u64>().ok())
                    })
                    .unwrap_or(0);
                let name = stat[stat.find('(').unwrap_or(0) + 1..end].to_owned();
                processes.push((pid, parent, ticks, rss, name));
            }
            let mut selected = HashSet::from([std::process::id()]);
            loop {
                let before = selected.len();
                for (pid, parent, ..) in &processes {
                    if selected.contains(parent) {
                        selected.insert(*pid);
                    }
                }
                if before == selected.len() {
                    break;
                }
            }
            let mut rows: Vec<_> = processes.into_iter().filter(|(pid, ..)| selected.contains(pid)).map(|(pid, parent, ticks, rss, name)| {
                let pss = std::fs::read_to_string(format!("/proc/{pid}/smaps_rollup"))
                    .ok()
                    .and_then(|text| {
                        text.lines()
                            .find(|line| line.starts_with("Pss:"))
                            .and_then(|line| line.split_whitespace().nth(1))
                            .and_then(|value| value.parse::<u64>().ok())
                    });
                serde_json::json!({"pid":pid,"parent":parent,"cpuTicks":ticks,"rssKiB":rss,"pssKiB":pss,"name":name})
            }).collect();
            rows.sort_by_key(|row| row["pid"].as_u64());
            let total: u64 = rows.iter().filter_map(|row| row["rssKiB"].as_u64()).sum();
            let total_pss = rows
                .iter()
                .map(|row| row["pssKiB"].as_u64())
                .collect::<Option<Vec<_>>>()
                .map(|values| values.into_iter().sum::<u64>());
            let network_processes = rows
                .iter()
                .filter(|row| row["name"] == "WebKitNetworkPr")
                .count();
            let renderer_processes = rows
                .iter()
                .filter(|row| row["name"] == "WebKitWebProces")
                .count();
            eprintln!(
                "Native resource sample {}",
                serde_json::json!({"label":label,"atMillis":std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64,"totalRssKiB":total,"totalPssKiB":total_pss,"processes":rows})
            );
            (network_processes, renderer_processes)
        }

        fn window_id(frame: &eframe::Frame) -> Result<u32, String> {
            match frame
                .window_handle()
                .map_err(|error| error.to_string())?
                .as_raw()
            {
                RawWindowHandle::Xlib(handle) => handle
                    .window
                    .try_into()
                    .map_err(|_| "Invalid X11 window".into()),
                RawWindowHandle::Xcb(handle) => Ok(handle.window.get()),
                _ => Err("The native smoke test requires X11/XWayland.".into()),
            }
        }

        fn mapped_children(window: u32) -> Result<HashSet<u32>, String> {
            let operation = || -> Result<HashSet<u32>, Box<dyn std::error::Error>> {
                let (connection, _) = x11rb::connect(None)?;
                let mut children = HashSet::new();
                let mut parents = vec![window];
                for _ in 0..8 {
                    let mut next = Vec::new();
                    for parent in parents {
                        if let Ok(tree) = connection.query_tree(parent)?.reply() {
                            for child in tree.children {
                                if connection.get_window_attributes(child)?.reply().is_ok_and(
                                    |attributes| attributes.map_state == MapState::VIEWABLE,
                                ) {
                                    children.insert(child);
                                    next.push(child);
                                }
                            }
                        }
                    }
                    if next.is_empty() {
                        break;
                    }
                    parents = next;
                }
                Ok(children)
            };
            operation().map_err(|error| error.to_string())
        }

        fn capture(window: u32, name: &str) -> Result<String, String> {
            let operation = || -> Result<String, Box<dyn std::error::Error>> {
                let (connection, screen) = x11rb::connect(None)?;
                let setup = connection.setup();
                let root = &setup.roots[screen];
                let geometry = connection.get_geometry(window)?.reply()?;
                let shot = connection
                    .get_image(
                        ImageFormat::Z_PIXMAP,
                        window,
                        0,
                        0,
                        geometry.width,
                        geometry.height,
                        u32::MAX,
                    )?
                    .reply()?;
                let format = setup
                    .pixmap_formats
                    .iter()
                    .find(|format| format.depth == shot.depth)
                    .ok_or("Missing image format")?;
                if format.bits_per_pixel != 32 {
                    return Err("Expected a 32-bit X11 screenshot".into());
                }
                let visual = root
                    .allowed_depths
                    .iter()
                    .flat_map(|depth| &depth.visuals)
                    .find(|visual| visual.visual_id == shot.visual)
                    .ok_or("Missing root visual")?;
                let stride = (geometry.width as usize * 32).div_ceil(format.scanline_pad as usize)
                    * format.scanline_pad as usize
                    / 8;
                let channel = |pixel: u32, mask: u32| -> u8 {
                    if mask == 0 {
                        return 0;
                    }
                    let shift = mask.trailing_zeros();
                    (((pixel & mask) >> shift) * 255 / (mask >> shift)) as u8
                };
                let mut image =
                    image::RgbaImage::new(geometry.width as u32, geometry.height as u32);
                for y in 0..geometry.height as usize {
                    for x in 0..geometry.width as usize {
                        let bytes: [u8; 4] =
                            shot.data[y * stride + x * 4..y * stride + x * 4 + 4].try_into()?;
                        let pixel = if setup.image_byte_order == ImageOrder::LSB_FIRST {
                            u32::from_le_bytes(bytes)
                        } else {
                            u32::from_be_bytes(bytes)
                        };
                        image.put_pixel(
                            x as u32,
                            y as u32,
                            image::Rgba([
                                channel(pixel, visual.red_mask),
                                channel(pixel, visual.green_mask),
                                channel(pixel, visual.blue_mask),
                                255,
                            ]),
                        );
                    }
                }
                let directory = std::path::Path::new("/tmp/brick-streams-smoke/results");
                std::fs::create_dir_all(directory)?;
                let path = directory.join(format!("native-{name}.png"));
                image.save(&path)?;
                Ok(path.to_string_lossy().into_owned())
            };
            operation().map_err(|error| error.to_string())
        }

        impl Driver {
            fn select(&mut self, provider: Provider) -> Result<(), String> {
                let member = if provider == Provider::Twitch {
                    "103"
                } else {
                    "102"
                };
                let stream =
                    self.streams
                        .snapshot
                        .as_ref()
                        .and_then(|snapshot| {
                            snapshot.streams.iter().find(|stream| {
                                stream.user_id == member && stream.provider == provider
                            })
                        })
                        .cloned()
                        .ok_or_else(|| {
                            format!(
                                "Fixture member {member} has no live {} stream",
                                provider.label()
                            )
                        })?;
                self.streams.stop_player();
                self.streams.player_error = None;
                self.streams.focused = Some((stream.user_id.clone(), stream.name.clone()));
                self.streams.selected = Some(stream);
                Ok(())
            }

            fn next(&mut self, phase: u8) {
                self.phase = phase;
                self.phase_started = Instant::now();
                self.sampled_media = false;
                self.clicked_media = false;
                eprintln!("Native stream smoke phase {phase}");
            }

            fn save_capture(&self, window: u32, name: &str) -> Result<(), String> {
                let path = capture(window, name)?;
                eprintln!("Native stream smoke screenshot: {path}");
                self.outcome.lock().unwrap().captures.push(path);
                Ok(())
            }

            fn assert_media_gone(&self, window: u32) -> Result<(), String> {
                if self.streams.player.is_some() {
                    return Err("Player still exists after closing its view".into());
                }
                let mapped = mapped_children(window)?;
                if self
                    .media_children
                    .iter()
                    .any(|child| mapped.contains(child))
                {
                    return Err("A native media child remains mapped after player shutdown".into());
                }
                if self.drop_probe.as_ref().is_some_and(|probe| !probe()) {
                    return Err(
                        "The native WebKit widget remains alive after player shutdown".into(),
                    );
                }
                Ok(())
            }

            fn track_media(&mut self, window: u32) -> Result<(), String> {
                self.media_children = mapped_children(window)?
                    .difference(self.baseline.as_ref().unwrap())
                    .copied()
                    .collect();
                self.drop_probe = self
                    .streams
                    .player
                    .as_ref()
                    .and_then(|player| player.diagnostic_drop_probe());
                if self.media_children.is_empty() {
                    return Err("The real media player created no mapped native child".into());
                }
                Ok(())
            }

            fn advance(
                &mut self,
                ctx: &egui::Context,
                frame: &eframe::Frame,
            ) -> Result<(), String> {
                if self.started.elapsed() > Duration::from_secs(105) {
                    return Err("Native stream smoke timed out".into());
                }
                let window = window_id(frame)?;
                if self.baseline.is_none() {
                    self.baseline = Some(mapped_children(window)?);
                    resource_sample("idle-before-streams");
                }
                let elapsed = self.phase_started.elapsed();
                match self.phase {
                    0 if self.streams.snapshot.is_some() => {
                        self.select(Provider::Youtube)?;
                        self.next(1);
                    }
                    1 | 3 => {
                        let expected = if self.phase == 1 {
                            Provider::Youtube
                        } else {
                            Provider::Twitch
                        };
                        if self
                            .streams
                            .selected
                            .as_ref()
                            .is_none_or(|stream| stream.provider != expected)
                        {
                            return Err("The selected platform changed during the automated capture sequence".into());
                        }
                        if let Some(error) = &self.streams.player_error {
                            return Err(error.clone());
                        }
                        if self.streams.player.is_some()
                            && elapsed > Duration::from_secs(5)
                            && !self.clicked_media
                        {
                            let rect = self.streams.player_rect.ok_or("Player has no bounds")?;
                            let scale = ctx.pixels_per_point() as f64;
                            let (x, y) = if self.phase == 1 {
                                (
                                    rect.width() as f64 * scale / 2.0,
                                    rect.height() as f64 * scale / 2.0,
                                )
                            } else {
                                (24.0, rect.height() as f64 * scale - 24.0)
                            };
                            self.streams
                                .player
                                .as_ref()
                                .unwrap()
                                .diagnostic_click(x, y)?;
                            self.clicked_media = true;
                        }
                        if self.streams.player.is_some()
                            && elapsed > Duration::from_secs(10)
                            && !self.sampled_media
                        {
                            self.streams.player.as_ref().unwrap().diagnostic_details();
                            for child in
                                mapped_children(window)?.difference(self.baseline.as_ref().unwrap())
                            {
                                let provider = if self.phase == 1 { "youtube" } else { "twitch" };
                                match capture(*child, &format!("{provider}-early-child-{child}")) {
                                    Ok(path) => eprintln!("Native media child screenshot: {path}"),
                                    Err(error) => eprintln!(
                                        "Native child {child} has no readable drawable: {error}"
                                    ),
                                }
                            }
                            if std::env::var_os("BRICK_STREAM_DIAGNOSTIC").is_some() {
                                self.streams.player.as_ref().unwrap().diagnostic_html();
                            }
                            self.sampled_media = true;
                        }
                        let capture_after = if self.phase == 1 { 30 } else { 15 };
                        if self.streams.player.is_some()
                            && elapsed > Duration::from_secs(capture_after)
                        {
                            self.track_media(window)?;
                            resource_sample(if self.phase == 1 {
                                "youtube-open"
                            } else {
                                "twitch-open"
                            });
                            self.media_children = mapped_children(window)?
                                .difference(self.baseline.as_ref().unwrap())
                                .copied()
                                .collect();
                            if self.media_children.is_empty() {
                                return Err(
                                    "The real media player created no mapped native child".into()
                                );
                            }
                            for child in &self.media_children {
                                let provider = if self.phase == 1 { "youtube" } else { "twitch" };
                                if let Ok(path) =
                                    capture(*child, &format!("{provider}-late-child-{child}"))
                                {
                                    eprintln!("Native media child screenshot: {path}");
                                }
                            }
                            self.save_capture(
                                window,
                                if self.phase == 1 { "youtube" } else { "twitch" },
                            )?;
                            if self.phase == 1 {
                                // Not `set_away`: this is the tab taken away as
                                // by hiding the window, which closes the player.
                                // A tab switch keeps it (`rest_player`).
                                self.streams.tick(ctx, true, false);
                                self.next(2);
                            } else {
                                self.streams.edit_open = true;
                                self.next(4);
                            }
                        }
                    }
                    2 if elapsed > Duration::from_secs(2) => {
                        self.assert_media_gone(window)?;
                        self.save_capture(window, "updates-cleanup")?;
                        resource_sample("after-switch-to-updates");
                        if std::env::var_os("BRICK_STREAM_YOUTUBE_ONLY").is_some() {
                            self.outcome.lock().unwrap().complete = true;
                            self.next(10);
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            return Ok(());
                        }
                        self.select(Provider::Twitch)?;
                        self.next(3);
                    }
                    4 if elapsed > Duration::from_secs(2) => {
                        let children = mapped_children(window)?;
                        if self.streams.player.is_none()
                            || !self
                                .media_children
                                .iter()
                                .all(|child| children.contains(child))
                        {
                            return Err("Opening settings replaced or hid the media child".into());
                        }
                        self.save_capture(window, "dialog-over-player")?;
                        resource_sample("after-dialog-open");
                        self.streams.tick(ctx, false, false);
                        if self.streams.snapshot.is_some()
                            || self.streams.selected.is_some()
                            || self.streams.player_work.is_some()
                            || self.streams.recordings.is_some()
                        {
                            return Err("Logout retained stream data or work".into());
                        }
                        self.next(5);
                    }
                    5 if elapsed > Duration::from_secs(2) => {
                        self.assert_media_gone(window)?;
                        self.save_capture(window, "logout-cleanup")?;
                        resource_sample("after-logout");
                        self.next(6);
                    }
                    6 if self.streams.snapshot.is_some() => {
                        self.select(Provider::Twitch)?;
                        self.next(7);
                    }
                    7 if self.streams.player.is_some() && elapsed > Duration::from_secs(3) => {
                        self.track_media(window)?;
                        resource_sample(&format!("repeat-{}-open", self.cycles + 1));
                        self.streams.stop_player();
                        self.next(8);
                    }
                    8 if elapsed > Duration::from_secs(1) => {
                        self.assert_media_gone(window)?;
                        self.cycles += 1;
                        resource_sample(&format!("repeat-{}-closed", self.cycles));
                        if self.cycles < 5 {
                            self.select(Provider::Twitch)?;
                            self.next(7);
                        } else {
                            self.streams.clear();
                            resource_sample("final-idle-start");
                            self.next(9);
                        }
                    }
                    9 if elapsed > Duration::from_secs(5) => {
                        self.assert_media_gone(window)?;
                        let (network_processes, renderer_processes) =
                            resource_sample("final-idle-end");
                        if network_processes > 1 || renderer_processes != 0 {
                            return Err(format!(
                                "Player shutdown retained {network_processes} network processes and {renderer_processes} renderer processes"
                            ));
                        }
                        self.outcome.lock().unwrap().complete = true;
                        self.next(10);
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    _ => {}
                }
                Ok(())
            }
        }

        impl eframe::App for Driver {
            fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
                if self.phase >= 10 {
                    return;
                }
                let authorized = self.phase != 5 && self.phase < 9;
                let active = !matches!(self.phase, 2 | 8) && authorized;
                if self.streams.tick(ctx, authorized, active) {
                    self.outcome.lock().unwrap().failure =
                        Some("The fixture rejected the secure test session".into());
                    self.phase = 10;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    return;
                }
                if let Err(error) = self.advance(ctx, frame) {
                    let _ =
                        window_id(frame).and_then(|window| self.save_capture(window, "failure"));
                    self.outcome.lock().unwrap().failure = Some(error);
                    self.streams.clear();
                    self.phase = 10;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                ctx.request_repaint_after(Duration::from_millis(if self.phase == 9 {
                    250
                } else {
                    33
                }));
            }

            fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
                let ctx = ui.ctx().clone();
                egui::Frame::central_panel(ui.style())
                    .fill(Color32::from_rgb(18, 21, 27))
                    .inner_margin(20)
                    .show(ui, |ui| {
                        ui.set_min_size(ui.available_size());
                        ui.label(RichText::new("Brick · Native stream lifecycle test").strong());
                        ui.add_space(16.0);
                        if matches!(self.phase, 2 | 8) {
                            ui.heading("Updates");
                            ui.label(
                                "The stream player has closed. This native view remains usable.",
                            );
                        } else if self.phase == 5 || self.phase >= 9 {
                            ui.heading("Sign in to Discord");
                            ui.label(
                                "Private stream data and the native player have been cleared.",
                            );
                        } else {
                            ui.add_enabled_ui(false, |ui| self.streams.draw(ui));
                        }
                    });
                if self.streams.update_player(
                    frame,
                    &ctx,
                    !matches!(self.phase, 2 | 5 | 8) && self.phase < 9,
                ) {
                    self.outcome.lock().unwrap().failure =
                        Some("Player authorization failed".into());
                    self.phase = 10;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }

        #[test]
        #[ignore = "requires an isolated secure test session, localhost fixture and an X11 desktop"]
        fn player_lifecycle() {
            use winit::platform::x11::EventLoopBuilderExtX11 as _;
            assert_eq!(
                option_env!("BRICK_PRESENCE_API_URL"),
                Some("http://127.0.0.1:18080")
            );
            assert_eq!(option_env!("BRICK_DISCORD_CLIENT_ID"), Some("brick-test"));
            assert!(
                discord_auth::current_access_token().is_ok(),
                "Unlock the isolated test profile's Secret Service first"
            );
            let outcome = Arc::new(Mutex::new(Outcome::default()));
            let app_outcome = outcome.clone();
            let options = eframe::NativeOptions {
                viewport: egui::ViewportBuilder::default()
                    .with_title("Brick · Native stream smoke")
                    .with_inner_size([1080.0, 820.0])
                    .with_position([120.0, 80.0]),
                event_loop_builder: Some(Box::new(|builder| {
                    builder.with_x11().with_any_thread(true);
                })),
                ..Default::default()
            };
            eframe::run_native(
                "Brick native stream smoke",
                options,
                Box::new(move |cc| {
                    cc.egui_ctx.set_visuals(egui::Visuals::dark());
                    Ok(Box::new(Driver {
                        streams: StreamsUi::default(),
                        outcome: app_outcome,
                        started: Instant::now(),
                        phase_started: Instant::now(),
                        phase: 0,
                        baseline: None,
                        media_children: Vec::new(),
                        sampled_media: false,
                        clicked_media: false,
                        cycles: 0,
                        drop_probe: None,
                    }))
                }),
            )
            .expect("Native lifecycle test window failed");
            let outcome = outcome.lock().unwrap();
            assert!(
                outcome.failure.is_none(),
                "{}",
                outcome.failure.as_deref().unwrap_or_default()
            );
            assert!(outcome.complete, "The lifecycle sequence did not complete");
            assert_eq!(
                outcome.captures.len(),
                if std::env::var_os("BRICK_STREAM_YOUTUBE_ONLY").is_some() {
                    2
                } else {
                    5
                }
            );
        }
    }
}

#[cfg(all(test, target_os = "windows"))]
#[path = "streams_ui/windows_smoke.rs"]
mod windows_smoke;
