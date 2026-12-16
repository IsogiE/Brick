use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    path::PathBuf,
    sync::{mpsc, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use eframe::egui::{self, Color32, RichText, Stroke, TextureHandle};

use crate::{
    addon::{self, AppView, LogLevel, SyncSummary, WowClient},
    app_update::{self, AvailableAppUpdate},
    attendance_ui::AttendanceUi,
    discord_auth::{self, AuthorizedUser, RefreshError, SessionStatus},
    guild_ui::GuildUi,
    planner_ui::PlannerUi,
    presence::{self, Roster, RosterMember},
    profile::{ProfileUi, RaidRole},
    single_instance,
    streams_ui::StreamsUi,
    tray,
    view_work::{Request as ViewRequest, ViewWork},
};

const ICON_BYTES: &[u8] = include_bytes!("assets/brick.png");
const APP_UPDATE_CHECK_INTERVAL_SECS: u64 = 60;
const ROSTER_REFRESH_INTERVAL_SECS: u64 = 30;
const AUTH_REFRESH_CHECK_INTERVAL_SECS: u64 = 60;
const VIEW_REFRESH_INTERVAL_SECS: u64 = 60;
#[cfg(not(target_os = "windows"))]
const SHOW_REQUEST_POLL_INTERVAL_SECS: u64 = 5;
const IDLE_REPAINT_MAX_SECS: u64 = 60;

pub struct BrickApp {
    view: AppView,
    view_initialized: bool,
    status: String,
    view_error: Option<String>,
    view_work: ViewWork,
    egui_ctx: egui::Context,
    sync_lock: Arc<Mutex<()>>,
    auth_state: AuthUiState,
    presence_state: PresenceUiState,
    streams: StreamsUi,
    profile: ProfileUi,
    guild: GuildUi,
    attendance: AttendanceUi,
    planner: PlannerUi,
    active_tab: MainTab,
    sync_rx: Option<mpsc::Receiver<Result<SyncSummary, String>>>,
    auth_rx: Option<mpsc::Receiver<Result<AuthorizedUser, RefreshError>>>,
    guild_rx: Option<mpsc::Receiver<Result<AuthorizedUser, RefreshError>>>,
    guild_switching: bool,
    guild_access_lost: bool,
    last_guild_check: Instant,
    app_update_rx: Option<mpsc::Receiver<Result<Option<AvailableAppUpdate>, String>>>,
    app_update_install_rx: Option<mpsc::Receiver<Result<Option<String>, String>>>,
    roster_rx: Option<mpsc::Receiver<Result<Roster, String>>>,
    app_update_state: AppUpdateUiState,
    brick_texture: Option<TextureHandle>,
    tray: Option<tray::TrayState>,
    tray_attempted: bool,
    window_visible: bool,
    initial_visibility_applied: bool,
    #[cfg(target_os = "linux")]
    native_wayland: bool,
    quit_requested: bool,
    confirm_logout: bool,
    show_request_rx: mpsc::Receiver<String>,
    last_show_request: Option<String>,
    last_auth_check: Instant,
    last_view_refresh: Instant,
    last_app_update_check: Instant,
    last_roster_refresh: Instant,
    roster_notice: Option<String>,
    erasure: crate::account_erasure_ui::ErasureUi,
    /// Linux keeps the saved sign-in in the desktop keyring, and a keyring
    /// that is slow or waiting to be unlocked would hold up the first frame.
    /// A worker reads it and the window shows "Checking Discord" until it has.
    #[cfg(target_os = "linux")]
    saved_session_rx: Option<mpsc::Receiver<Result<SessionStatus, String>>>,
}

#[derive(Debug, Clone)]
enum AuthUiState {
    ConfigMissing(String),
    SignedOut,
    Checking,
    Refreshing,
    Retrying,
    Authorized(AuthorizedUser),
    Denied(String),
}

impl AuthUiState {
    fn is_authorized(&self) -> bool {
        matches!(self, Self::Authorized(_))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MainTab {
    Home,
    Guild,
    Raids,
    Attendance,
    Streams,
}

#[derive(Debug, Clone)]
enum PresenceUiState {
    Unavailable(String),
    Idle,
    Loading,
    Ready(Roster),
    Error(String),
}

#[derive(Debug, Clone)]
enum AppUpdateUiState {
    Idle,
    Checking,
    UpToDate,
    Available(String),
    Installing,
    Error(String),
}

struct DisplayStatus {
    title: String,
    detail: String,
    accent: Color32,
    accent_soft: Color32,
    version: Option<String>,
}

impl BrickApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        sync_lock: Arc<Mutex<()>>,
        start_hidden: bool,
    ) -> Self {
        configure_style(&cc.egui_ctx);
        let brick_texture = load_texture(&cc.egui_ctx);
        let show_request_rx = spawn_show_request_wake(&cc.egui_ctx);

        let erasure = crate::account_erasure_ui::ErasureUi::new();
        #[cfg(target_os = "linux")]
        let mut saved_session_rx = None;
        let auth_state = if erasure.blocks_normal_use() {
            AuthUiState::SignedOut
        } else {
            #[cfg(target_os = "linux")]
            let saved = {
                let (tx, rx) = mpsc::channel();
                let ctx = cc.egui_ctx.clone();
                thread::spawn(move || {
                    let _ = tx.send(discord_auth::saved_session_status());
                    ctx.request_repaint();
                });
                saved_session_rx = Some(rx);
                AuthUiState::Refreshing
            };
            #[cfg(not(target_os = "linux"))]
            let saved = saved_auth_state(discord_auth::saved_session_status());
            saved
        };
        let now = Instant::now();
        if let AuthUiState::Authorized(user) = &auth_state {
            crate::guild::activate(&user.guild_id, &user.user_id);
        }

        let window_visible = !start_hidden;
        let mut app = Self {
            view: AppView::default(),
            view_initialized: false,
            status: "Ready".into(),
            view_error: None,
            view_work: ViewWork::default(),
            egui_ctx: cc.egui_ctx.clone(),
            sync_lock,
            auth_state,
            presence_state: initial_presence_state(),
            streams: StreamsUi::default(),
            profile: ProfileUi::default(),
            guild: GuildUi::default(),
            attendance: AttendanceUi::default(),
            planner: PlannerUi::default(),
            active_tab: MainTab::Home,
            sync_rx: None,
            auth_rx: None,
            guild_rx: None,
            guild_switching: false,
            guild_access_lost: false,
            last_guild_check: now.checked_sub(Duration::from_secs(300)).unwrap_or(now),
            app_update_rx: None,
            app_update_install_rx: None,
            roster_rx: None,
            app_update_state: AppUpdateUiState::Idle,
            brick_texture,
            tray: None,
            tray_attempted: false,
            window_visible,
            initial_visibility_applied: false,
            #[cfg(target_os = "linux")]
            native_wayland: false,
            quit_requested: false,
            confirm_logout: false,
            show_request_rx,
            last_show_request: single_instance::read_show_request().ok().flatten(),
            last_auth_check: now,
            last_view_refresh: now,
            last_app_update_check: now,
            last_roster_refresh: now
                .checked_sub(Duration::from_secs(ROSTER_REFRESH_INTERVAL_SECS))
                .unwrap_or(now),
            roster_notice: None,
            erasure,
            #[cfg(target_os = "linux")]
            saved_session_rx,
        };

        if let AuthUiState::Authorized(user) = &app.auth_state {
            app.streams.bind_provider_account(&user.user_id);
            app.streams.bind_bookmarks(&user.user_id, &user.guild_id);
        }
        if matches!(app.auth_state, AuthUiState::Refreshing) && !app.reading_saved_session() {
            app.start_auth_refresh();
        }
        app.start_app_update_check();
        if !app.erasure.blocks_normal_use() {
            if app.auth_state.is_authorized() {
                app.refresh_view_and_sync(true);
            } else {
                app.refresh_view();
            }
        }
        app
    }

    /// Whether the saved sign-in is still being read (Linux only).
    fn reading_saved_session(&self) -> bool {
        #[cfg(target_os = "linux")]
        let reading = self.saved_session_rx.is_some();
        #[cfg(not(target_os = "linux"))]
        let reading = false;
        reading
    }

    #[cfg(target_os = "linux")]
    fn poll_saved_session(&mut self) {
        let Some(rx) = &self.saved_session_rx else {
            return;
        };
        let status = match rx.try_recv() {
            Ok(status) => status,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("Discord login stopped unexpectedly.".to_string())
            }
        };
        self.saved_session_rx = None;
        // From here on as `new` does on the other systems, where the saved
        // sign-in is read before the first frame.
        self.auth_state = saved_auth_state(status);
        match &self.auth_state {
            AuthUiState::Authorized(user) => {
                let (user_id, guild_id) = (user.user_id.clone(), user.guild_id.clone());
                crate::guild::activate(&guild_id, &user_id);
                self.streams.bind_provider_account(&user_id);
                self.streams.bind_bookmarks(&user_id, &guild_id);
                self.refresh_view_and_sync(true);
            }
            AuthUiState::Refreshing => self.start_auth_refresh(),
            _ => (),
        }
    }

    fn refresh_view(&mut self) {
        self.view_work.request(
            ViewRequest::Refresh {
                reconcile_startup: false,
                sync: false,
            },
            &self.egui_ctx,
        );
    }

    fn refresh_view_and_sync(&mut self, reconcile_startup: bool) {
        self.view_work.request(
            ViewRequest::Refresh {
                reconcile_startup,
                sync: true,
            },
            &self.egui_ctx,
        );
    }

    fn poll_view(&mut self) {
        let Some(completion) = self.view_work.poll(&self.egui_ctx) else {
            return;
        };
        let sync = completion.sync;
        let mut operation_error = None;
        let result = completion.result.map(|snapshot| {
            if !snapshot.operation_succeeded {
                operation_error = snapshot.message.clone();
            }
            if let Some(message) = snapshot.message {
                self.status = message;
            }
            snapshot.view
        });
        let successful = result.is_ok();
        self.apply_view_refresh(result);
        if let Some(error) = operation_error {
            self.view_error = Some(error);
        }
        if successful && sync && self.auth_state.is_authorized() && !self.view.setup_required {
            self.start_sync();
        }
    }

    fn apply_view_refresh(&mut self, result: Result<AppView, String>) {
        self.view_initialized = true;
        // Failed reads must wait for the next interval too.
        self.last_view_refresh = Instant::now();
        match result {
            Ok(view) => {
                if self.view_error.as_deref() == Some(self.status.as_str()) {
                    self.status = "Ready".to_string();
                }
                self.view_error = None;
                self.view = view;
            }
            Err(error) => {
                self.view_error = Some(error.clone());
                self.status = error;
            }
        }
    }

    fn refresh_view_if_stale(&mut self) {
        if !self.window_visible
            || self.sync_rx.is_some()
            || self.view_work.busy()
            || self.last_view_refresh.elapsed() < Duration::from_secs(VIEW_REFRESH_INTERVAL_SECS)
        {
            return;
        }

        self.refresh_view();
    }

    fn hide_window(&mut self, ctx: &egui::Context) {
        self.window_visible = false;
        // Native Wayland cannot hide windows, but can minimize them. Keep a
        // taskbar entry there so the user can restore Brick without the tray.
        #[cfg(target_os = "linux")]
        if self.native_wayland {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
    }

    fn update_window_visibility(
        &mut self,
        visible: Option<bool>,
        minimized: Option<bool>,
        focused: bool,
    ) {
        if visible == Some(false) || minimized == Some(true) {
            self.window_visible = false;
        } else if (visible == Some(true) && minimized == Some(false)) || focused {
            self.window_visible = true;
        }
        // Wayland returns None for both queries. Preserve our requested state
        // until focus confirms that the user restored the window.
    }

    fn show_window(&mut self, ctx: &egui::Context) {
        self.window_visible = true;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        self.refresh_view_and_sync(false);
    }

    fn add_wow_folders(&mut self, paths: Vec<PathBuf>) {
        self.view_work
            .request(ViewRequest::AddFolders(paths), &self.egui_ctx);
    }

    fn remove_client(&mut self, id: &str) {
        self.view_work
            .request(ViewRequest::RemoveFolder(id.into()), &self.egui_ctx);
    }

    fn set_startup_enabled(&mut self, enabled: bool) {
        self.view_work
            .request(ViewRequest::StartupEnabled(enabled), &self.egui_ctx);
    }

    fn set_startup_minimized(&mut self, enabled: bool) {
        self.view_work
            .request(ViewRequest::StartupMinimized(enabled), &self.egui_ctx);
    }

    fn start_discord_login(&mut self) {
        if self.auth_rx.is_some() {
            return;
        }

        self.auth_state = AuthUiState::Checking;
        let (tx, rx) = mpsc::channel();
        let ctx = self.egui_ctx.clone();
        thread::spawn(move || {
            let result = discord_auth::login_with_browser().map_err(RefreshError::rejected);
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        self.auth_rx = Some(rx);
        self.status = "Waiting for Discord.".to_string();
    }

    fn start_auth_refresh(&mut self) {
        if self.auth_rx.is_some() {
            return;
        }

        self.prepare_auth_refresh();
        let (tx, rx) = mpsc::channel();
        let ctx = self.egui_ctx.clone();
        thread::spawn(move || {
            let result = discord_auth::refresh_saved_session();
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        self.auth_rx = Some(rx);
        self.status = "Checking Discord session.".to_string();
    }

    fn prepare_auth_refresh(&mut self) {
        // Retain personal provider state only for the known account. No guild
        // player, worker or discovery result remains authorized during renewal.
        crate::guild::invalidate();
        self.guild_rx = None;
        self.guild_switching = false;
        if let AuthUiState::Authorized(user) = &self.auth_state {
            self.streams.bind_provider_account(&user.user_id);
            self.reset_guild_panel_for_switch();
        } else if matches!(self.auth_state, AuthUiState::Retrying) {
            self.reset_guild_panel_for_switch();
        } else {
            self.reset_guild_panel();
        }
        self.auth_state = AuthUiState::Refreshing;
    }

    fn tick_streams(&mut self, ctx: &egui::Context) -> bool {
        let renewing = (matches!(self.auth_state, AuthUiState::Refreshing)
            && self.auth_rx.is_some())
            || matches!(self.auth_state, AuthUiState::Retrying);
        self.streams.set_away(self.away_from_streams());
        if renewing || (self.auth_state.is_authorized() && self.guild_switching) {
            self.streams.tick_guild_switch(ctx);
            false
        } else {
            self.streams.tick(
                ctx,
                self.auth_state.is_authorized() && !self.guild_access_lost,
                self.window_visible && self.active_tab == MainTab::Streams,
            )
        }
    }

    /// The member is using Brick on another tab. A player on the Streams tab
    /// rests then; anything else that takes the tab away (the window hidden
    /// to the tray, a guild switch, lost access, sign-out) closes it.
    fn away_from_streams(&self) -> bool {
        self.auth_state.is_authorized()
            && !self.guild_switching
            && !self.guild_access_lost
            && self.window_visible
            && self.active_tab != MainTab::Streams
    }

    fn poll_auth(&mut self) {
        let Some(rx) = self.auth_rx.as_ref() else {
            return;
        };

        match rx.try_recv() {
            Ok(Ok(user)) => {
                self.reset_changed_guild(&user);
                self.guild_access_lost = false;
                self.auth_state = AuthUiState::Authorized(user);
                self.auth_rx = None;
                self.status = "Discord access verified.".to_string();
                self.refresh_view_and_sync(true);
            }
            Ok(Err(error)) => {
                crate::guild::invalidate();
                if error.retryable {
                    self.reset_guild_panel_for_switch();
                } else {
                    self.reset_guild_panel();
                }
                self.auth_state = if error.retryable {
                    AuthUiState::Retrying
                } else {
                    AuthUiState::Denied(error.message.clone())
                };
                self.auth_rx = None;
                self.last_auth_check = Instant::now();
                self.status = error.message;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                let error = "Discord login stopped unexpectedly.".to_string();
                crate::guild::invalidate();
                self.reset_guild_panel();
                self.auth_state = AuthUiState::Denied(error.clone());
                self.auth_rx = None;
                self.status = error;
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    fn refresh_auth_if_expired(&mut self) {
        if self.auth_rx.is_some()
            || self.last_auth_check.elapsed()
                < Duration::from_secs(AUTH_REFRESH_CHECK_INTERVAL_SECS)
        {
            return;
        }
        self.last_auth_check = Instant::now();

        let should_refresh = match &self.auth_state {
            AuthUiState::Authorized(user) => {
                discord_auth::session_expired(user.expires_at_unix)
                    || discord_auth::session_renewal_due(user.created_at_unix)
            }
            AuthUiState::Retrying => true,
            _ => false,
        };

        if should_refresh {
            self.start_auth_refresh();
        }
    }

    fn reset_guild_panel(&mut self) {
        self.streams.clear();
        self.reset_guild_panel_fields();
    }

    fn reset_guild_panel_for_switch(&mut self) {
        self.streams.clear_for_guild_switch();
        self.reset_guild_panel_fields();
    }

    fn reset_guild_panel_fields(&mut self) {
        self.profile = ProfileUi::default();
        self.guild = GuildUi::default();
        self.attendance = AttendanceUi::default();
        self.planner = PlannerUi::default();
        self.roster_rx = None;
        self.presence_state = initial_presence_state();
        self.roster_notice = None;
        self.last_roster_refresh = Instant::now()
            .checked_sub(Duration::from_secs(ROSTER_REFRESH_INTERVAL_SECS))
            .unwrap_or_else(Instant::now);
    }

    fn reset_changed_guild(&mut self, next: &AuthorizedUser) {
        if matches!(&self.auth_state, AuthUiState::Authorized(previous)
            if previous.guild_id != next.guild_id || previous.user_id != next.user_id)
        {
            crate::guild::invalidate();
            if matches!(&self.auth_state, AuthUiState::Authorized(previous) if previous.user_id == next.user_id)
            {
                self.reset_guild_panel_for_switch();
            } else {
                self.reset_guild_panel();
            }
        }
        self.streams.bind_provider_account(&next.user_id);
        self.streams.bind_bookmarks(&next.user_id, &next.guild_id);
        crate::guild::activate(&next.guild_id, &next.user_id);
    }

    fn handle_guild_access_loss(&mut self) {
        // A denied player or panel request removes this workspace while the
        // account's other memberships are checked through the same discovery.
        crate::guild::invalidate();
        self.reset_guild_panel();
        self.guild_access_lost = true;
        self.start_guild_lookup(None);
    }

    fn start_guild_lookup(&mut self, selected: Option<String>) {
        if self.guild_rx.is_some() || self.auth_rx.is_some() || !self.auth_state.is_authorized() {
            return;
        }
        self.guild_switching = selected.is_some();
        if self.guild_switching {
            crate::guild::invalidate();
            self.reset_guild_panel_for_switch();
        }
        self.last_guild_check = Instant::now();
        let (tx, rx) = mpsc::channel();
        let ctx = self.egui_ctx.clone();
        thread::spawn(move || {
            let result = match selected {
                Some(guild) => discord_auth::select_guild(&guild),
                None => discord_auth::discover_guilds(),
            };
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        self.guild_rx = Some(rx);
    }

    fn poll_guilds(&mut self) {
        let Some(rx) = &self.guild_rx else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("Guild lookup stopped. Brick will retry.".to_string().into())
            }
        };
        let switching = self.guild_switching;
        self.guild_rx = None;
        self.guild_switching = false;
        match result {
            Ok(user) => {
                self.guild_access_lost = false;
                self.reset_changed_guild(&user);
                self.auth_state = AuthUiState::Authorized(user);
            }
            Err(error) => {
                if switching {
                    self.status = error.message.clone();
                }
                if !error.retryable && (!switching || self.guild_access_lost) {
                    crate::guild::invalidate();
                    self.reset_guild_panel();
                    self.guild_access_lost = false;
                    self.auth_state = AuthUiState::Denied(error.message);
                }
                if error.retryable {
                    self.last_guild_check = Instant::now()
                        .checked_sub(Duration::from_secs(240))
                        .unwrap_or_else(Instant::now);
                }
            }
        }
    }

    fn draw_guild_selector(&mut self, ui: &mut egui::Ui, width: f32) {
        let AuthUiState::Authorized(user) = &self.auth_state else {
            return;
        };
        if user.guilds.len() <= 1 {
            return;
        }
        let mut selected = user.guild_id.clone();
        ui.add_enabled_ui(self.guild_rx.is_none() && self.auth_rx.is_none(), |ui| {
            ui.set_max_width(width);
            ui.spacing_mut().button_padding.y = 4.0;
            egui::ComboBox::from_id_salt("guild-selector")
                .selected_text(&user.guild_name)
                .width(width)
                .truncate()
                .show_ui(ui, |ui| {
                    for guild in &user.guilds {
                        ui.selectable_value(
                            &mut selected,
                            guild.guild_id.clone(),
                            &guild.guild_name,
                        );
                    }
                })
                .response
                .on_hover_text(&user.guild_name);
        });
        if selected != user.guild_id {
            self.start_guild_lookup(Some(selected));
        }
    }

    fn sign_out(&mut self) {
        match discord_auth::clear_session() {
            Ok(()) => {
                self.confirm_logout = false;
                self.auth_state = AuthUiState::SignedOut;
                self.auth_rx = None;
                self.guild_rx = None;
                self.guild_switching = false;
                self.guild_access_lost = false;
                self.streams.clear();
                self.sync_rx = None;
                self.roster_rx = None;
                self.presence_state = initial_presence_state();
                self.roster_notice = None;
                self.profile = ProfileUi::default();
                self.guild = GuildUi::default();
                self.status = "Signed out of Discord.".to_string();
            }
            Err(error) => {
                self.auth_state = AuthUiState::Denied(error.clone());
                self.status = error;
            }
        }
    }

    fn request_sign_out(&mut self) {
        self.confirm_logout = true;
    }

    fn apply_roster_role(&mut self, id: &str, role: Option<RaidRole>) {
        // An older in-flight roster response must not undo the confirmed write.
        self.roster_rx = None;
        if let PresenceUiState::Ready(roster) = &mut self.presence_state {
            if let Some(member) = roster
                .officers
                .iter_mut()
                .chain(&mut roster.raiders)
                .find(|member| member.user_id == id)
            {
                member.raid_role = role;
                roster.sort_members();
            }
        }
        self.last_roster_refresh = Instant::now();
        self.streams.profiles_changed();
    }

    fn start_roster_refresh(&mut self) {
        if self.roster_rx.is_some() || !self.auth_state.is_authorized() {
            return;
        }
        if !presence::configured() {
            self.presence_state = PresenceUiState::Unavailable(presence::configuration_error());
            return;
        }

        if !matches!(self.presence_state, PresenceUiState::Ready(_)) {
            self.presence_state = PresenceUiState::Loading;
        }

        let (tx, rx) = mpsc::channel();
        let ctx = self.egui_ctx.clone();
        crate::guild::spawn(move || {
            let result = discord_auth::current_access_token()
                .and_then(|access_token| presence::fetch_roster(&access_token));
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        self.roster_rx = Some(rx);
        self.last_roster_refresh = Instant::now();
        self.guild.refresh(&self.egui_ctx, false);
        self.attendance.refresh(&self.egui_ctx, false);
        self.planner.refresh(&self.egui_ctx, false);
    }

    fn roster_refresh_enabled(&self) -> bool {
        self.window_visible
            && self.auth_state.is_authorized()
            && matches!(
                self.active_tab,
                MainTab::Guild | MainTab::Raids | MainTab::Attendance
            )
            && self.roster_rx.is_none()
            && !matches!(self.presence_state, PresenceUiState::Unavailable(_))
    }

    fn start_roster_refresh_if_stale(&mut self) {
        if !self.roster_refresh_enabled() {
            return;
        }
        if matches!(self.presence_state, PresenceUiState::Idle) {
            self.start_roster_refresh();
            return;
        }
        if self.last_roster_refresh.elapsed() >= Duration::from_secs(ROSTER_REFRESH_INTERVAL_SECS) {
            self.start_roster_refresh();
        }
    }

    fn poll_roster(&mut self) {
        let Some(rx) = self.roster_rx.as_ref() else {
            return;
        };

        match rx.try_recv() {
            Ok(Ok(roster)) => {
                self.presence_state = PresenceUiState::Ready(roster);
                self.roster_notice = None;
                self.roster_rx = None;
            }
            Ok(Err(error)) => {
                let _ = addon::record_log(LogLevel::Warn, error.clone());
                let message = friendly_roster_problem(&error);
                if matches!(self.presence_state, PresenceUiState::Ready(_)) {
                    self.roster_notice = Some(message);
                } else {
                    self.presence_state = PresenceUiState::Error(message);
                    self.roster_notice = None;
                }
                self.roster_rx = None;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                let message = "Roster refresh stopped unexpectedly.".to_string();
                if matches!(self.presence_state, PresenceUiState::Ready(_)) {
                    self.roster_notice = Some(message);
                } else {
                    self.presence_state = PresenceUiState::Error(message);
                    self.roster_notice = None;
                }
                self.roster_rx = None;
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    fn start_sync(&mut self) {
        if !self.auth_state.is_authorized() {
            return;
        }

        if self.sync_rx.is_some() {
            return;
        }

        self.status = "Checking for updates.".to_string();
        let lock = self.sync_lock.clone();
        let (tx, rx) = mpsc::channel();
        let ctx = self.egui_ctx.clone();
        thread::spawn(move || {
            let result = addon::run_sync_with_lock(&lock);
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        self.sync_rx = Some(rx);
    }

    fn start_app_update_check(&mut self) {
        if self.app_update_rx.is_some() || self.app_update_install_rx.is_some() {
            return;
        }

        let (tx, rx) = mpsc::channel();
        let ctx = self.egui_ctx.clone();
        thread::spawn(move || {
            let result = app_update::check_available_update();
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        self.app_update_rx = Some(rx);
        self.app_update_state = AppUpdateUiState::Checking;
        self.last_app_update_check = Instant::now();
    }

    fn start_app_update_install(&mut self) {
        if self.app_update_rx.is_some() || self.app_update_install_rx.is_some() {
            return;
        }

        let version = match &self.app_update_state {
            AppUpdateUiState::Available(version) => version.clone(),
            _ => return,
        };

        let (tx, rx) = mpsc::channel();
        let ctx = self.egui_ctx.clone();
        thread::spawn(move || {
            // Rechecking the installer hash and replacing an AppImage can read
            // hundreds of MiB. Keep that work off the native UI thread too.
            // launch_installer still verifies the saved package before launch.
            let result = app_update::prepare_available_update().and_then(|update| {
                update
                    .map(|update| {
                        app_update::launch_installer(&update)?;
                        Ok(update.version)
                    })
                    .transpose()
            });
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        self.app_update_install_rx = Some(rx);
        self.app_update_state = AppUpdateUiState::Installing;
        self.status = format!("Preparing Brick {version}.");
    }

    fn periodic_app_update_enabled(&self) -> bool {
        self.app_update_rx.is_none()
            && self.app_update_install_rx.is_none()
            && !matches!(
                self.app_update_state,
                AppUpdateUiState::Available(_) | AppUpdateUiState::Installing
            )
    }

    fn start_periodic_app_update_check(&mut self) {
        if !self.periodic_app_update_enabled() {
            return;
        }

        if self.last_app_update_check.elapsed()
            >= Duration::from_secs(APP_UPDATE_CHECK_INTERVAL_SECS)
        {
            self.start_app_update_check();
        }
    }

    fn poll_sync(&mut self) {
        let Some(rx) = self.sync_rx.as_ref() else {
            return;
        };

        match rx.try_recv() {
            Ok(Ok(summary)) => {
                self.status = summary.message;
                self.sync_rx = None;
                self.refresh_view();
            }
            Ok(Err(error)) => {
                let _ = addon::record_log(LogLevel::Error, error.clone());
                self.status = error;
                self.sync_rx = None;
                self.refresh_view();
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.status = "Update check stopped unexpectedly.".to_string();
                self.sync_rx = None;
                self.refresh_view();
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    fn poll_app_update(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.app_update_rx.as_ref() else {
            self.poll_app_update_install(ctx);
            return;
        };

        match rx.try_recv() {
            Ok(Ok(Some(update))) => {
                self.app_update_state = AppUpdateUiState::Available(update.version.clone());
                self.status = format!("Brick {} is available.", update.version);
                self.app_update_rx = None;
            }
            Ok(Ok(None)) => {
                self.app_update_state = AppUpdateUiState::UpToDate;
                self.app_update_rx = None;
            }
            Ok(Err(error)) => {
                let _ = addon::record_log(LogLevel::Warn, error.clone());
                self.app_update_state =
                    AppUpdateUiState::Error(friendly_app_update_problem(&error));
                self.app_update_rx = None;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                let message = "Brick app update check stopped unexpectedly.".to_string();
                let _ = addon::record_log(LogLevel::Warn, message.clone());
                self.app_update_state =
                    AppUpdateUiState::Error(friendly_app_update_problem(&message));
                self.app_update_rx = None;
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }

        self.poll_app_update_install(ctx);
    }

    fn poll_app_update_install(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.app_update_install_rx.as_ref() else {
            return;
        };

        match rx.try_recv() {
            Ok(Ok(Some(version))) => {
                let message = format!("Installing Brick {version}.");
                let _ = addon::record_log(LogLevel::Info, message.clone());
                self.status = message;
                self.app_update_state = AppUpdateUiState::Installing;
                self.app_update_install_rx = None;
                self.quit_requested = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Ok(Ok(None)) => {
                self.status = "Brick is up to date.".to_string();
                self.app_update_state = AppUpdateUiState::UpToDate;
                self.app_update_install_rx = None;
            }
            Ok(Err(error)) => {
                let _ = addon::record_log(LogLevel::Error, error.clone());
                self.status = error;
                self.app_update_state = AppUpdateUiState::Error("Update failed".to_string());
                self.app_update_install_rx = None;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                let message = "Brick app update stopped unexpectedly.".to_string();
                let _ = addon::record_log(LogLevel::Error, message.clone());
                self.status = message;
                self.app_update_state = AppUpdateUiState::Error("Update failed".to_string());
                self.app_update_install_rx = None;
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }

    fn ensure_tray(&mut self, ctx: &egui::Context) {
        if self.tray_attempted {
            return;
        }

        self.tray_attempted = true;
        match catch_unwind(AssertUnwindSafe(|| tray::create(ctx.clone()))) {
            Ok(Ok(tray)) => self.tray = Some(tray),
            Ok(Err(error)) => {
                let _ = addon::record_log(LogLevel::Warn, error.clone());
                self.status = error;
            }
            Err(_) => {
                let error = "Brick could not add itself to the system tray.".to_string();
                let _ = addon::record_log(LogLevel::Warn, error.clone());
                self.status = error;
            }
        }
    }

    fn handle_tray(&mut self, ctx: &egui::Context) {
        let Some(tray) = self.tray.as_ref() else {
            return;
        };

        for command in tray.drain_commands() {
            match command {
                tray::TrayCommand::Show => {
                    self.show_window(ctx);
                }
                #[cfg(not(target_os = "windows"))]
                tray::TrayCommand::Quit => {
                    self.quit_requested = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
    }

    fn handle_show_request(&mut self, ctx: &egui::Context) {
        let mut should_show = false;
        while let Ok(token) = self.show_request_rx.try_recv() {
            if self.last_show_request.as_deref() == Some(token.as_str()) {
                continue;
            }

            self.last_show_request = Some(token);
            should_show = true;
        }

        if should_show {
            self.show_window(ctx);
        }
    }

    fn handle_close_request(&mut self, ctx: &egui::Context) {
        let close_requested = ctx.input(|input| input.viewport().close_requested());
        if close_requested && !self.quit_requested && self.tray.is_some() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.hide_window(ctx);
        }
    }

    fn draw_content(&mut self, ui: &mut egui::Ui) {
        if self.erasure.blocks_normal_use() {
            if self.erasure.draw_pending(ui) {
                self.quit_requested = true;
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
            return;
        }
        if !self.auth_state.is_authorized() {
            self.draw_login_screen(ui);
            return;
        }

        if self.guild_switching || self.guild_access_lost {
            self.draw_header(ui);
            ui.add_space(18.0);
            empty_panel_message(ui, "Opening guild", "Checking your Discord access…");
            return;
        }

        if self.review_workspace_open() {
            self.draw_review_header(ui);
            ui.add_space(8.0);
        } else {
            self.draw_header(ui);
            let compact_streams =
                self.active_tab == MainTab::Streams && ui.ctx().content_rect().height() < 640.0;
            ui.add_space(if compact_streams { 4.0 } else { 14.0 });
            self.draw_tab_bar(ui);
            ui.add_space(if compact_streams { 4.0 } else { 18.0 });
        }
        match self.active_tab {
            MainTab::Home => self.draw_scrollable_updates_tab(ui),
            MainTab::Guild => self.draw_guild_tab(ui),
            MainTab::Raids => self.draw_raids_tab(ui),
            MainTab::Attendance => self.draw_attendance_tab(ui),
            MainTab::Streams => self.streams.draw(ui),
        }
    }

    fn draw_scrollable_updates_tab(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .id_salt("updates-tab")
            .auto_shrink([false, false])
            .max_height(ui.available_height().max(0.0))
            .min_scrolled_height(0.0)
            .show(ui, |ui| {
                let content_width = (ui.available_width() - 18.0).max(260.0);
                ui.set_width(content_width);
                self.draw_updates_tab(ui);
            });
    }

    fn draw_updates_tab(&mut self, ui: &mut egui::Ui) {
        if !self.view_initialized {
            panel_frame().show(ui, |ui| {
                ui.horizontal(|ui| {
                    busy_indicator(ui, 16.0, info_accent());
                    ui.label("Loading your settings...");
                });
            });
            if privacy_links(ui) {
                self.erasure.show(ui.ctx());
            }
            return;
        }
        if let Some(status) = self.display_status() {
            self.draw_status_panel(ui, &status);
            ui.add_space(18.0);
        }
        if !self.view.settings.clients.is_empty() {
            self.draw_addons_section(ui);
            ui.add_space(18.0);
        }
        self.draw_installs_section(ui);
        ui.add_space(18.0);
        self.draw_settings_panel(ui);
        if privacy_links(ui) {
            self.erasure.show(ui.ctx());
        }
    }

    fn draw_tab_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            self.draw_tab_buttons(ui, 106.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                self.draw_guild_selector(ui, 135.0);
            });
        });
    }

    fn draw_tab_buttons(&mut self, ui: &mut egui::Ui, width: f32) {
        if tab_button(ui, "Home", self.active_tab == MainTab::Home, width).clicked() {
            self.active_tab = MainTab::Home;
        }
        if tab_button(ui, "Guild", self.active_tab == MainTab::Guild, width).clicked() {
            self.active_tab = MainTab::Guild;
            self.start_roster_refresh_if_stale();
        }
        if tab_button(ui, "Raids", self.active_tab == MainTab::Raids, width).clicked() {
            self.active_tab = MainTab::Raids;
            self.start_roster_refresh_if_stale();
        }
        if tab_button(
            ui,
            "Attendance",
            self.active_tab == MainTab::Attendance,
            width,
        )
        .clicked()
        {
            self.active_tab = MainTab::Attendance;
            self.start_roster_refresh_if_stale();
        }
        if tab_button(ui, "Streams", self.active_tab == MainTab::Streams, width).clicked() {
            self.active_tab = MainTab::Streams;
        }
    }

    fn review_workspace_open(&self) -> bool {
        self.auth_state.is_authorized()
            && self.active_tab == MainTab::Streams
            && self.streams.reviewing()
    }

    fn draw_review_header(&mut self, ui: &mut egui::Ui) {
        let compact = ui.available_width() < 850.0;
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), 34.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                draw_icon(ui, self.brick_texture.as_ref(), 28.0);
                ui.label(
                    RichText::new("Brick")
                        .size(18.0)
                        .strong()
                        .color(primary_text()),
                );
                if !compact {
                    ui.label(
                        RichText::new(concat!("v", env!("CARGO_PKG_VERSION")))
                            .small()
                            .color(muted_text()),
                    );
                }
                ui.add_space(10.0);
                self.draw_tab_buttons(ui, if compact { 82.0 } else { 106.0 });
                self.draw_guild_selector(ui, if compact { 96.0 } else { 135.0 });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let available = matches!(self.app_update_state, AppUpdateUiState::Available(_));
                    let busy = self.app_update_rx.is_some() || self.app_update_install_rx.is_some();
                    let text = if available {
                        "Update now"
                    } else if compact {
                        "Updates"
                    } else {
                        "Check updates"
                    };
                    if ui
                        .add_enabled(!busy, compact_update_button(text, available))
                        .clicked()
                    {
                        if available {
                            self.start_app_update_install();
                        } else {
                            self.start_app_update_check();
                        }
                    }
                    if busy {
                        busy_indicator(ui, 12.0, info_accent());
                    }
                    let status = app_update_status_text(&self.app_update_state);
                    let attention =
                        available || matches!(self.app_update_state, AppUpdateUiState::Error(_));
                    ui.add(
                        egui::Label::new(RichText::new(&status).small().color(if attention {
                            warning_accent()
                        } else {
                            muted_text()
                        }))
                        .truncate(),
                    )
                    .on_hover_text(status);
                });
            },
        );
    }

    fn draw_guild_tab(&mut self, ui: &mut egui::Ui) {
        if let PresenceUiState::Ready(roster) = &self.presence_state {
            let own_id = match &self.auth_state {
                AuthUiState::Authorized(user) => user.user_id.as_str(),
                _ => "",
            };
            let mut role_change = None;
            let refresh = self.guild.draw(
                ui,
                roster,
                own_id,
                self.roster_notice.as_deref(),
                &self.profile,
                &mut role_change,
            );
            if let Some((id, role)) = role_change {
                self.profile.set_member_role(ui.ctx(), id, role);
            }
            if refresh {
                self.start_roster_refresh();
                self.guild.refresh(ui.ctx(), true);
            }
            return;
        }
        self.draw_roster_pending(ui);
    }

    fn draw_raids_tab(&mut self, ui: &mut egui::Ui) {
        if let PresenceUiState::Ready(roster) = &self.presence_state {
            let own_id = match &self.auth_state {
                AuthUiState::Authorized(user) => user.user_id.as_str(),
                _ => "",
            };
            if self.planner.draw(
                ui,
                roster,
                own_id,
                self.roster_notice.as_deref(),
                self.guild.characters_view(),
                &self.attendance,
            ) {
                self.start_roster_refresh();
                self.guild.refresh(ui.ctx(), true);
                self.attendance.refresh(ui.ctx(), true);
                self.planner.refresh(ui.ctx(), true);
            }
            return;
        }
        self.draw_roster_pending(ui);
    }

    fn draw_attendance_tab(&mut self, ui: &mut egui::Ui) {
        if let PresenceUiState::Ready(roster) = &self.presence_state {
            let own_id = match &self.auth_state {
                AuthUiState::Authorized(user) => user.user_id.as_str(),
                _ => "",
            };
            if self
                .attendance
                .draw(ui, roster, own_id, self.roster_notice.as_deref())
            {
                self.start_roster_refresh();
                self.attendance.refresh(ui.ctx(), true);
            }
            return;
        }
        self.draw_roster_pending(ui);
    }

    /// The Guild and Attendance tabs before the roster has loaded.
    fn draw_roster_pending(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if secondary_button(ui, "Refresh").clicked() {
                    self.start_roster_refresh();
                }
                if self.roster_rx.is_some() {
                    busy_indicator(ui, 16.0, info_accent());
                }
            });
        });
        ui.add_space(8.0);

        panel_frame().show(ui, |ui| match &self.presence_state {
            PresenceUiState::Unavailable(error) => {
                empty_panel_message(ui, "Roster unavailable", &friendly_roster_problem(error));
            }
            PresenceUiState::Error(error) => {
                empty_panel_message(ui, "Roster unavailable", error);
            }
            _ => {
                ui.vertical_centered(|ui| {
                    ui.add_space(18.0);
                    busy_indicator(ui, 24.0, info_accent());
                    ui.add_space(12.0);
                    ui.label(
                        RichText::new("Loading roster")
                            .strong()
                            .color(primary_text()),
                    );
                    ui.add_space(18.0);
                });
            }
        });
    }

    fn draw_login_screen(&mut self, ui: &mut egui::Ui) {
        let canvas = ui.max_rect();
        let state = &self.auth_state;
        let (title, detail, button_text, button_enabled) = login_copy(state);
        // Clicks act once the state is no longer borrowed.
        let mut sign_in = false;
        let mut sign_out = false;
        let panel_width = canvas.width().clamp(320.0, 420.0);
        let panel_height = match state {
            AuthUiState::Denied(_) | AuthUiState::Retrying => 350.0,
            AuthUiState::Checking | AuthUiState::Refreshing => 340.0,
            AuthUiState::ConfigMissing(_) => 340.0,
            _ => 300.0,
        };
        let panel_top = (canvas.center().y - panel_height * 0.55)
            .clamp(canvas.top() + 28.0, canvas.bottom() - panel_height - 28.0);
        let panel_rect = egui::Rect::from_min_size(
            egui::pos2(canvas.center().x - panel_width * 0.5, panel_top),
            egui::vec2(panel_width, panel_height),
        );

        ui.allocate_rect(panel_rect, egui::Sense::hover());
        ui.painter()
            .rect_filled(panel_rect, egui::CornerRadius::same(8), panel_background());
        ui.painter().rect_stroke(
            panel_rect,
            egui::CornerRadius::same(8),
            Stroke::new(1.0_f32, panel_stroke()),
            egui::StrokeKind::Inside,
        );

        let inner_rect = panel_rect.shrink2(egui::vec2(34.0, 32.0));
        let content_height = login_content_height(state);
        let retrying = matches!(state, AuthUiState::Retrying);
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(inner_rect)
                .layout(egui::Layout::top_down(egui::Align::Center)),
            |ui| {
                ui.set_clip_rect(inner_rect);
                ui.add_space(((inner_rect.height() - content_height) * 0.5).max(0.0));
                draw_icon(ui, self.brick_texture.as_ref(), 52.0);
                ui.add_space(18.0);
                ui.label(
                    RichText::new(title)
                        .size(24.0)
                        .strong()
                        .color(primary_text()),
                );
                ui.add_space(6.0);
                ui.add(egui::Label::new(RichText::new(detail).color(secondary_text())).wrap());
                ui.add_space(24.0);

                if matches!(state, AuthUiState::Checking | AuthUiState::Refreshing) {
                    busy_indicator(ui, 24.0, info_accent());
                    ui.add_space(12.0);
                }

                if button_enabled {
                    if ui
                        .add_sized(egui::vec2(236.0, 46.0), login_button(button_text))
                        .clicked()
                    {
                        sign_in = true;
                    }
                } else {
                    ui.add_enabled_ui(false, |ui| {
                        ui.add_sized(egui::vec2(236.0, 46.0), login_button(button_text));
                    });
                }

                if matches!(state, AuthUiState::Denied(_) | AuthUiState::Retrying) {
                    ui.add_space(8.0);
                    if ui
                        .add_sized(egui::vec2(236.0, 36.0), login_secondary_button("Log out"))
                        .clicked()
                    {
                        sign_out = true;
                    }
                }
            },
        );
        if sign_in {
            if retrying {
                self.start_auth_refresh();
            } else {
                self.start_discord_login();
            }
        }
        if sign_out {
            self.request_sign_out();
        }
        let privacy = ui.scope_builder(
            egui::UiBuilder::new().max_rect(egui::Rect::from_min_size(
                egui::pos2(panel_rect.left(), panel_rect.bottom() + 12.0),
                egui::vec2(panel_rect.width(), 20.0),
            )),
            privacy_links,
        );
        if privacy.inner {
            self.erasure.show(ui.ctx());
        }
    }

    fn draw_header(&mut self, ui: &mut egui::Ui) {
        let app_version = concat!("v", env!("CARGO_PKG_VERSION"));

        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), 46.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                draw_icon(ui, self.brick_texture.as_ref(), 44.0);
                ui.add_space(10.0);
                ui.label(
                    RichText::new("Brick")
                        .size(25.0)
                        .strong()
                        .color(Color32::from_rgb(244, 247, 251)),
                );
                ui.add_space(12.0);
                header_chip(
                    ui,
                    app_version,
                    56.0,
                    Color32::from_rgb(215, 223, 234),
                    Color32::from_rgb(38, 42, 50),
                );
                ui.add_space(10.0);
                self.draw_app_update_control(ui);
            },
        );
    }

    fn draw_app_update_control(&mut self, ui: &mut egui::Ui) {
        let available = matches!(self.app_update_state, AppUpdateUiState::Available(_));
        let busy = self.app_update_rx.is_some() || self.app_update_install_rx.is_some();
        let button_text = if available {
            "Update now"
        } else {
            "Check for updates"
        };
        let button_width = if available { 104.0 } else { 144.0 };

        let status = app_update_status_text(&self.app_update_state);
        if !status.is_empty() {
            let color = if available {
                warning_accent()
            } else {
                muted_text()
            };
            header_status_text(ui, status.as_str(), color);
            ui.add_space(10.0);
        }

        if busy {
            busy_indicator(ui, 12.0, info_accent());
            ui.add_space(10.0);
        }

        let response = ui
            .add_enabled_ui(!busy, |ui| {
                // As tall as the version chip beside it.
                ui.spacing_mut().button_padding.y = 5.0;
                ui.add_sized(
                    egui::vec2(button_width, 26.0),
                    compact_update_button(button_text, available),
                )
            })
            .inner;

        if response.clicked() {
            if available {
                self.start_app_update_install();
            } else {
                self.start_app_update_check();
            }
        }
    }

    fn draw_status_panel(&self, ui: &mut egui::Ui, status: &DisplayStatus) {
        let row_height = if status.detail.is_empty() { 34.0 } else { 54.0 };

        panel_frame().show(ui, |ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), row_height),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    status_dot(ui, status.accent);
                    ui.add_space(6.0);

                    let right_width = if status.version.is_some() {
                        134.0
                    } else {
                        28.0
                    };
                    let text_width = (ui.available_width() - right_width).max(180.0);

                    if !status.detail.is_empty() {
                        ui.allocate_ui_with_layout(
                            egui::vec2(text_width, row_height),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.vertical(|ui| {
                                    ui.label(
                                        RichText::new(status.title.as_str())
                                            .size(22.0)
                                            .strong()
                                            .color(primary_text()),
                                    );
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(status.detail.as_str())
                                                .color(secondary_text()),
                                        )
                                        .wrap(),
                                    );
                                });
                            },
                        );
                    } else {
                        ui.allocate_ui_with_layout(
                            egui::vec2(text_width, row_height),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.label(
                                    RichText::new(status.title.as_str())
                                        .size(22.0)
                                        .strong()
                                        .color(primary_text()),
                                );
                            },
                        );
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if let Some(version) = status.version.as_deref() {
                            capsule(ui, version, primary_text(), status.accent_soft);
                        }
                        if self.sync_rx.is_some() {
                            busy_indicator(ui, 18.0, status.accent);
                        }
                    });
                },
            );
        });
    }

    fn draw_installs_section(&mut self, ui: &mut egui::Ui) {
        ui.add_enabled_ui(!self.view_work.mutating(), |ui| {
            self.draw_installs_contents(ui)
        });
    }

    fn draw_installs_contents(&mut self, ui: &mut egui::Ui) {
        crate::stream_widgets::row(ui, |ui| {
            section_title(ui, "World of Warcraft");
            if !self.view.settings.clients.is_empty() {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if secondary_button(ui, "Add Folder").clicked() {
                        self.pick_wow_folders();
                    }
                });
            }
        });
        ui.add_space(8.0);

        if self.view.settings.clients.is_empty() {
            panel_frame().show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Choose your WoW folder")
                            .size(18.0)
                            .strong()
                            .color(primary_text()),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new("Select your World of Warcraft folder.")
                                .color(secondary_text()),
                        )
                        .wrap(),
                    );
                    ui.add_space(8.0);
                    if primary_button(ui, "Choose Folder").clicked() {
                        self.pick_wow_folders();
                    }
                    ui.add_space(4.0);
                });
            });
            return;
        }

        // Every folder row stays visible: the Home tab already scrolls as a
        // whole, so a nested scroll box here only hid rows.
        let mut remove = None;
        panel_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            for (index, client) in self.view.settings.clients.iter().enumerate() {
                if index > 0 {
                    ui.separator();
                }
                if draw_install_row(ui, client) {
                    remove = Some(client.id.clone());
                }
            }
        });
        // Asked for once the rows no longer borrow the folders.
        if let Some(id) = remove {
            self.remove_client(&id);
        }
    }

    /// Every addon Brick manages: ART first, then the optional addons by group.
    fn draw_addons_section(&mut self, ui: &mut egui::Ui) {
        section_title(ui, "Addons");
        ui.add_space(8.0);

        panel_frame().show(ui, |ui| {
            ui.add_enabled_ui(!self.view_work.mutating(), |ui| {
                let art_version = current_version(&self.view.settings.clients);
                addon_row(
                    ui,
                    AddonRow {
                        name: "Advance Raid Tools",
                        author: None,
                        url: "https://github.com/IsogiE/AdvanceRaidTools",
                        version: art_version.as_deref(),
                        toggle: None,
                    },
                );

                for group in addon::extras::Group::ALL {
                    ui.add_space(10.0);
                    ui.label(RichText::new(group.title()).small().color(muted_text()));
                    let addons = addon::extras::CATALOG
                        .iter()
                        .filter(|extra| extra.group == group);
                    for extra in addons {
                        ui.separator();
                        let enabled = addon::extras::is_enabled(&self.view.settings, extra.id);
                        let version = self.view.extra_addon_versions.get(extra.id);
                        let clicked = addon_row(
                            ui,
                            AddonRow {
                                name: extra.name,
                                author: Some(extra.author),
                                url: extra.project_url,
                                version: version.map(String::as_str),
                                toggle: Some(enabled),
                            },
                        );
                        if clicked {
                            self.view_work.request(
                                ViewRequest::ExtraAddon {
                                    id: extra.id.to_string(),
                                    enabled: !enabled,
                                },
                                &self.egui_ctx,
                            );
                        }
                    }
                }
            });
        });
    }

    fn draw_settings_panel(&mut self, ui: &mut egui::Ui) {
        section_title(ui, "Settings");
        ui.add_space(8.0);

        panel_frame().show(ui, |ui| {
            ui.add_enabled_ui(!self.view_work.mutating(), |ui| {
                let startup_enabled = self.view.settings.startup_enabled;
                if settings_toggle_row(ui, "Open at login", startup_enabled) {
                    self.set_startup_enabled(!startup_enabled);
                }

                ui.separator();

                let startup_minimized = self.view.settings.startup_minimized;
                if settings_toggle_row(ui, "Start minimized", startup_minimized) {
                    self.set_startup_minimized(!startup_minimized);
                }
            });

            if let AuthUiState::Authorized(user) = &self.auth_state {
                ui.separator();
                let log_out =
                    settings_account_row(ui, "Discord", Some(&user.display_name), "Log out")
                        .clicked();
                ui.separator();
                self.profile.draw(ui, &user.display_name);
                // Asked for once the user is no longer borrowed; the profile
                // rows above do not read it.
                if log_out {
                    self.request_sign_out();
                }
            }
        });
    }

    fn draw_logout_confirmation(&mut self, ctx: &egui::Context) {
        if !self.confirm_logout {
            return;
        }

        let mut open = self.confirm_logout;
        let mut confirm = false;
        let mut cancel = false;

        egui::Window::new("Log out")
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .fixed_size(egui::vec2(320.0, 138.0))
            .frame(panel_frame())
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new("Are you sure you want to log out?")
                        .strong()
                        .color(primary_text()),
                );
                ui.add_space(18.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if danger_button(ui, "Yes").clicked() {
                        confirm = true;
                    }
                    if secondary_button(ui, "No").clicked() {
                        cancel = true;
                    }
                });
            });

        self.confirm_logout = open && !cancel;
        if confirm {
            self.sign_out();
        }
    }

    /// The banner above the addons, shown only when the user has to act or
    /// Brick is restarting. Addon updates themselves run silently.
    fn display_status(&self) -> Option<DisplayStatus> {
        let version = current_version(&self.view.settings.clients);

        let settings_error = self.view_error.as_deref().or_else(|| {
            (settings_problem(&self.status) && status_needs_attention(&self.status))
                .then_some(self.status.as_str())
        });
        if let Some(error) = settings_error {
            return Some(DisplayStatus {
                title: "Settings need attention".to_string(),
                detail: friendly_problem(error),
                accent: error_accent(),
                accent_soft: Color32::from_rgb(62, 32, 36),
                // A failed settings save can leave the cached version behind
                // the actual addon installation. Do not present it as current.
                version: None,
            });
        }

        if self
            .status
            .to_ascii_lowercase()
            .starts_with("installing brick ")
        {
            return Some(DisplayStatus {
                title: "Updating Brick".to_string(),
                detail: "Brick will restart to finish.".to_string(),
                accent: info_accent(),
                accent_soft: Color32::from_rgb(29, 48, 62),
                version,
            });
        }

        if self.view.setup_required || self.view.settings.clients.is_empty() {
            return Some(DisplayStatus {
                title: "Setup needed".to_string(),
                detail: "Select your World of Warcraft folder.".to_string(),
                accent: warning_accent(),
                accent_soft: Color32::from_rgb(61, 47, 30),
                version,
            });
        }

        None
    }

    fn pick_wow_folders(&mut self) {
        if let Some(paths) = rfd::FileDialog::new()
            .set_title("Select World of Warcraft folder")
            .pick_folders()
        {
            self.add_wow_folders(paths);
        }
    }

    fn next_repaint_after(&self) -> Duration {
        // Workers wake egui when they finish. Only schedule work that can run;
        // paused or in-flight checks must not leave expired deadlines spinning.
        let mut next = Duration::from_secs(IDLE_REPAINT_MAX_SECS);
        if self.periodic_app_update_enabled() {
            next = next.min(time_until(
                self.last_app_update_check,
                APP_UPDATE_CHECK_INTERVAL_SECS,
            ));
        }

        if (self.auth_state.is_authorized() || matches!(self.auth_state, AuthUiState::Retrying))
            && self.auth_rx.is_none()
        {
            next = next.min(time_until(
                self.last_auth_check,
                AUTH_REFRESH_CHECK_INTERVAL_SECS,
            ));
        }
        if self.auth_state.is_authorized() {
            if self.window_visible && self.sync_rx.is_none() && !self.view_work.busy() {
                next = next.min(time_until(
                    self.last_view_refresh,
                    VIEW_REFRESH_INTERVAL_SECS,
                ));
            }
            if self.roster_refresh_enabled() {
                next = next.min(time_until(
                    self.last_roster_refresh,
                    ROSTER_REFRESH_INTERVAL_SECS,
                ));
            }
        }

        next = next.min(self.profile.repaint_after(
            self.auth_state.is_authorized()
                && self.window_visible
                && self.active_tab == MainTab::Home,
        ));
        next.min(self.streams.repaint_after(
            self.auth_state.is_authorized()
                && self.window_visible
                && self.active_tab == MainTab::Streams,
        ))
    }
}

impl eframe::App for BrickApp {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        #[cfg(target_os = "linux")]
        if let Some(window) = frame.winit_window() {
            use winit::platform::wayland::WindowExtWayland as _;
            self.native_wayland = window.xdg_toplevel().is_some();
        }
        if self.initial_visibility_applied {
            if let Some(window) = frame.winit_window() {
                let visible = window.is_visible();
                // On X11 winit answers this by asking the server and waiting
                // for the reply. Eframe asked for this very frame and passes
                // the answer along, so read that instead of asking again.
                // Wayland has no answer (None), which winit gives at no cost.
                #[cfg(target_os = "linux")]
                let minimized = (!self.native_wayland)
                    .then(|| reported_minimized(ctx))
                    .flatten()
                    .or_else(|| window.is_minimized());
                #[cfg(not(target_os = "linux"))]
                let minimized = window.is_minimized();
                #[cfg(target_os = "windows")]
                if !self.window_visible && visible == Some(true) && minimized == Some(false) {
                    // A second instance restores via ShowWindowAsync. Sync
                    // winit's cached VISIBLE flag with that already-visible
                    // native window, otherwise its next hide becomes a no-op.
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                }
                // Minimize belongs to the window manager: retain the taskbar
                // entry. Only a close request (or startup) hides to the tray.
                self.update_window_visibility(visible, minimized, window.has_focus());
            }
        }
        tray::remember_main_window(frame, ctx);
        self.ensure_tray(ctx);
        if !self.initial_visibility_applied {
            self.initial_visibility_applied = true;
            if !self.window_visible {
                // Eframe makes the window visible after its first paint. Apply
                // startup visibility afterward, once a working tray is known.
                if self.tray.is_some() {
                    self.hide_window(ctx);
                } else {
                    self.show_window(ctx);
                }
            }
        }
        self.handle_tray(ctx);
        self.handle_show_request(ctx);
        self.erasure.poll();
        if self.erasure.blocks_normal_use() {
            self.poll_app_update(ctx);
            self.start_periodic_app_update_check();
            self.handle_close_request(ctx);
            ctx.request_repaint_after(Duration::from_secs(IDLE_REPAINT_MAX_SECS));
            return;
        }
        #[cfg(target_os = "linux")]
        self.poll_saved_session();
        self.poll_auth();
        self.poll_view();
        self.poll_guilds();
        if self.auth_state.is_authorized()
            && self.last_guild_check.elapsed() >= Duration::from_secs(300)
        {
            self.start_guild_lookup(None);
        }
        self.refresh_auth_if_expired();
        self.poll_app_update(ctx);
        self.start_periodic_app_update_check();
        self.handle_close_request(ctx);
        if self.tick_streams(ctx) {
            self.handle_guild_access_loss();
        }
        if self.auth_state.is_authorized() && !self.guild_switching && !self.guild_access_lost {
            let user = match &self.auth_state {
                AuthUiState::Authorized(user) => Some(user),
                _ => None,
            };
            if self.profile.tick(
                ctx,
                user,
                self.window_visible && self.active_tab == MainTab::Home,
            ) {
                self.start_roster_refresh();
                self.streams.profiles_changed();
            }
            if let Some((id, role)) = self.profile.take_role_change() {
                self.apply_roster_role(&id, role);
            }
            self.poll_sync();
            self.poll_roster();
            self.guild.poll();
            self.attendance.poll(&self.egui_ctx);
            self.planner.poll(&self.egui_ctx);
            self.start_roster_refresh_if_stale();
            self.refresh_view_if_stale();
        }

        ctx.request_repaint_after(self.next_repaint_after());
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let fullscreen = self.auth_state.is_authorized()
            && self.window_visible
            && self.active_tab == MainTab::Streams
            && !self.confirm_logout
            && self.streams.fullscreen();
        let reviewing = self.review_workspace_open();
        let vertical_margin = if reviewing {
            12
        } else if self.auth_state.is_authorized()
            && self.active_tab == MainTab::Streams
            && ctx.content_rect().height() < 640.0
        {
            8
        } else {
            24
        };
        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(app_background())
                    .inner_margin(if fullscreen {
                        egui::Margin::ZERO
                    } else {
                        egui::Margin::symmetric(if reviewing { 20 } else { 28 }, vertical_margin)
                    }),
            )
            .show_inside(ui, |ui| {
                ui.set_width(ui.available_width());
                if fullscreen {
                    self.streams.draw_fullscreen(ui);
                } else {
                    self.draw_content(ui);
                }
            });
        self.draw_logout_confirmation(&ctx);
        if let Some(identity) = self.erasure.draw_confirmation(&ctx) {
            // Close provider windows and cancel all account-bound work before
            // the erasure worker can revoke grants or touch protected storage.
            discord_auth::suspend_session();
            self.streams.clear();
            self.auth_rx = None;
            self.guild_rx = None;
            self.roster_rx = None;
            self.sync_rx = None;
            self.profile = ProfileUi::default();
            self.guild = GuildUi::default();
            self.auth_state = AuthUiState::SignedOut;
            self.presence_state = initial_presence_state();
            self.roster_notice = None;
            self.confirm_logout = false;
            self.view_work.stop();
            self.view = AppView::default();
            self.view_error = None;
            self.status.clear();
            self.erasure.start(&ctx, identity);
        }
        self.streams.update_account_windows(
            frame,
            &ctx,
            self.auth_state.is_authorized() && !self.guild_switching && !self.guild_access_lost,
            self.window_visible && !self.confirm_logout && !self.erasure.modal_open(),
        );
        self.streams.set_away(self.away_from_streams());
        if self.streams.update_player(
            frame,
            &ctx,
            self.auth_state.is_authorized()
                && !self.guild_switching
                && !self.guild_access_lost
                && self.window_visible
                && self.active_tab == MainTab::Streams
                && !self.confirm_logout
                && !self.erasure.modal_open(),
        ) {
            self.handle_guild_access_loss();
        }

        if let Err(error) = crate::browser::open_pending_urls(&ctx) {
            let _ = addon::record_log(LogLevel::Error, error.clone());
            self.status = error;
        }
        ctx.request_repaint_after(self.next_repaint_after());
    }
}

/// Whether the main window is minimized, as eframe read it from the window
/// when it prepared the frame now running.
#[cfg(target_os = "linux")]
fn reported_minimized(ctx: &egui::Context) -> Option<bool> {
    ctx.input(|input| {
        input
            .raw
            .viewports
            .get(&egui::ViewportId::ROOT)
            .and_then(|viewport| viewport.minimized)
    })
}

pub fn load_window_icon() -> Option<egui::IconData> {
    let image = image::load_from_memory(ICON_BYTES).ok()?.to_rgba8();
    let (width, height) = image.dimensions();
    Some(egui::IconData {
        rgba: image.into_raw(),
        width,
        height,
    })
}

fn load_texture(ctx: &egui::Context) -> Option<TextureHandle> {
    let image = image::load_from_memory(ICON_BYTES).ok()?.to_rgba8();
    let (width, height) = image.dimensions();
    let size = [width as usize, height as usize];
    let color_image = egui::ColorImage::from_rgba_unmultiplied(size, &image.into_raw());
    Some(ctx.load_texture("brick-icon", color_image, egui::TextureOptions::LINEAR))
}

fn spawn_show_request_wake(ctx: &egui::Context) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();

    #[cfg(not(target_os = "windows"))]
    {
        let tx = tx.clone();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let mut last_token = single_instance::read_show_request().ok().flatten();

            loop {
                thread::sleep(Duration::from_secs(SHOW_REQUEST_POLL_INTERVAL_SECS));
                let token = single_instance::read_show_request().ok().flatten();
                if token != last_token {
                    last_token = token.clone();
                    if let Some(token) = token {
                        let _ = tx.send(token);
                    }
                    ctx.request_repaint();
                }
            }
        });
    }

    #[cfg(target_os = "windows")]
    {
        let _ = ctx;
        let _ = tx;
    }

    rx
}

fn time_until(last: Instant, interval_secs: u64) -> Duration {
    Duration::from_secs(interval_secs).saturating_sub(last.elapsed())
}

pub(crate) fn configure_style(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    ctx.set_visuals(egui::Visuals::dark());
    let mut style = (*ctx.global_style()).clone();
    style.spacing.item_spacing = egui::vec2(10.0, 8.0);
    style.spacing.button_padding = egui::vec2(14.0, 8.0);
    style.visuals.panel_fill = app_background();
    style.visuals.window_fill = app_background();
    // egui computes button padding from the theme stroke before applying a
    // Button::stroke override. Different state widths would resize our outlined
    // buttons on hover even with expansion disabled. Keep all frame geometry
    // constant; colors still communicate hover, focus and pressed states.
    let widgets = &mut style.visuals.widgets;
    let corner_radius = widgets.inactive.corner_radius;
    for state in [
        &mut widgets.noninteractive,
        &mut widgets.inactive,
        &mut widgets.hovered,
        &mut widgets.active,
        &mut widgets.open,
    ] {
        state.expansion = 0.0;
        state.bg_stroke.width = 1.0;
        state.corner_radius = corner_radius;
    }
    style.visuals.widgets.inactive.bg_fill = Color32::from_rgb(35, 39, 47);
    style.visuals.widgets.hovered.bg_fill = Color32::from_rgb(45, 50, 60);
    style.visuals.widgets.active.bg_fill = Color32::from_rgb(55, 61, 72);
    style.visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, primary_text());
    style.visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    style.visuals.selection.bg_fill = Color32::from_rgb(65, 120, 170);
    ctx.set_global_style(style);
}

fn draw_icon(ui: &mut egui::Ui, texture: Option<&TextureHandle>, size: f32) {
    if let Some(texture) = texture {
        ui.image((texture.id(), egui::vec2(size, size)));
    } else {
        ui.allocate_space(egui::vec2(size, size));
    }
}

pub(crate) fn panel_frame() -> egui::Frame {
    egui::Frame::NONE
        .fill(panel_background())
        .stroke(Stroke::new(1.0_f32, panel_stroke()))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::same(18))
}

pub(crate) fn section_title(ui: &mut egui::Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .small()
            .strong()
            .color(Color32::from_rgb(164, 176, 193)),
    );
}

fn path_label(ui: &mut egui::Ui, path: &str) {
    ui.add(
        egui::Label::new(RichText::new(path).small().color(muted_text()))
            .truncate()
            .selectable(false),
    )
    .on_hover_text(path);
}

fn primary_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(
            RichText::new(text)
                .strong()
                .color(Color32::from_rgb(22, 18, 12)),
        )
        .corner_radius(egui::CornerRadius::same(8))
        .fill(Color32::from_rgb(236, 161, 54)),
    )
}

fn login_button(text: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(text).strong().color(primary_text()))
        .corner_radius(egui::CornerRadius::same(8))
        .fill(Color32::from_rgb(82, 103, 235))
        .min_size(egui::vec2(236.0, 46.0))
}

fn login_secondary_button(text: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(text).strong().color(secondary_text()))
        .corner_radius(egui::CornerRadius::same(8))
        .fill(Color32::from_rgb(31, 34, 40))
        .stroke(Stroke::new(1.0_f32, panel_stroke()))
        .min_size(egui::vec2(236.0, 36.0))
}

pub(crate) fn secondary_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(text).strong().color(primary_text()))
            .corner_radius(egui::CornerRadius::same(8))
            .fill(Color32::from_rgb(38, 42, 50)),
    )
}

fn compact_update_button(text: &str, available: bool) -> egui::Button<'_> {
    let fill = if available {
        Color32::from_rgb(236, 161, 54)
    } else {
        Color32::from_rgb(38, 42, 50)
    };
    let text_color = if available {
        Color32::from_rgb(22, 18, 12)
    } else {
        secondary_text()
    };

    egui::Button::new(RichText::new(text).small().strong().color(text_color))
        .corner_radius(egui::CornerRadius::same(7))
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, panel_stroke()))
}

fn header_chip(ui: &mut egui::Ui, text: &str, width: f32, text_color: Color32, fill: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 26.0), egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(7), fill);
        ui.painter().rect_stroke(
            rect,
            egui::CornerRadius::same(7),
            Stroke::new(1.0_f32, panel_stroke()),
            egui::StrokeKind::Inside,
        );
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            text,
            egui::FontId::proportional(11.0),
            text_color,
        );
    }
}

fn header_status_text(ui: &mut egui::Ui, text: &str, color: Color32) {
    let width = match text {
        "Up to date" | "Checking" => 68.0,
        text if text.starts_with('v') => 68.0,
        text if text.starts_with("Installing") => 112.0,
        _ => 132.0,
    };
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 26.0), egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().text(
            rect.left_center(),
            egui::Align2::LEFT_CENTER,
            text,
            egui::FontId::proportional(11.0),
            color,
        );
    }
}

pub(crate) fn danger_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(
        egui::Button::new(
            RichText::new(text)
                .strong()
                .color(Color32::from_rgb(242, 104, 114)),
        )
        .corner_radius(egui::CornerRadius::same(8))
        .fill(Color32::from_rgb(38, 42, 50)),
    )
}

pub(crate) fn capsule(ui: &mut egui::Ui, text: &str, text_color: Color32, fill: Color32) {
    egui::Frame::NONE
        .fill(fill)
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(9, 4))
        .show(ui, |ui| {
            ui.label(RichText::new(text).small().strong().color(text_color));
        });
}

// A network wait does not need an animation or a continuous render loop.
pub(crate) fn busy_indicator(ui: &mut egui::Ui, size: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        for offset in [-0.3, 0.0, 0.3] {
            let center = rect.center() + egui::vec2(size * offset, 0.0);
            ui.painter().circle_filled(center, size * 0.09, color);
        }
    }
}

/// `Response::on_hover_text` for text that is only worth building while its
/// tooltip shows. The tooltip is the one `on_hover_text` makes.
pub(crate) fn hover_text_with<T: Into<egui::WidgetText>>(
    response: egui::Response,
    text: impl FnOnce() -> T,
) -> egui::Response {
    response.on_hover_ui(|ui| {
        // As in egui's on_hover_text.
        ui.set_max_width(ui.spacing().tooltip_width);
        ui.label(text());
    })
}

/// One World of Warcraft folder. Returns true when its removal was asked for.
fn draw_install_row(ui: &mut egui::Ui, client: &WowClient) -> bool {
    let mut remove = false;
    let compact = ui.available_width() < 500.0;
    if compact {
        ui.vertical(|ui| {
            crate::stream_widgets::row(ui, |ui| {
                ui.label(
                    RichText::new(client.display_label())
                        .strong()
                        .color(primary_text()),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if danger_button(ui, "Remove").clicked() {
                        remove = true;
                    }
                });
            });
            path_label(ui, &client.path);
        });
        return remove;
    }

    ui.horizontal(|ui| {
        let detail_width = (ui.available_width() - 100.0).max(180.0);
        ui.vertical(|ui| {
            ui.set_width(detail_width);
            ui.label(
                RichText::new(client.display_label())
                    .strong()
                    .color(primary_text()),
            );
            path_label(ui, &client.path);
        });

        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if danger_button(ui, "Remove").clicked() {
                remove = true;
            }
        });
    });
    remove
}

fn status_dot(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        ui.painter().circle_filled(rect.center(), 6.0, color);
        ui.painter().circle_stroke(
            rect.center(),
            7.0,
            Stroke::new(
                1.0_f32,
                Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 70),
            ),
        );
    }
}

fn toggle(ui: &mut egui::Ui, on: bool) -> bool {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(46.0, 24.0), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let bg = if on {
            Color32::from_rgb(40, 130, 82)
        } else {
            Color32::from_rgb(74, 79, 89)
        };
        let knob = Color32::from_rgb(245, 247, 250);
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(12), bg);
        let x = if on {
            rect.right() - 12.0
        } else {
            rect.left() + 12.0
        };
        ui.painter()
            .circle_filled(egui::pos2(x, rect.center().y), 8.5, knob);
    }
    response.clicked()
}

fn privacy_links(ui: &mut egui::Ui) -> bool {
    let mut delete = false;
    ui.horizontal(|ui| {
        ui.hyperlink_to(
            RichText::new("Privacy").small().color(muted_text()),
            "https://brick.lusaggo.com/privacy/",
        );
        ui.hyperlink_to(
            RichText::new("Terms").small().color(muted_text()),
            "https://brick.lusaggo.com/terms/",
        );
        delete = ui
            .link(RichText::new("Delete my data").small().color(muted_text()))
            .clicked();
    });
    delete
}

pub(crate) fn settings_account_row(
    ui: &mut egui::Ui,
    provider: &str,
    name: Option<&str>,
    action: &str,
) -> egui::Response {
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), 44.0),
        egui::Layout::right_to_left(egui::Align::Center),
        |ui| {
            let response = ui.add(
                egui::Button::new(RichText::new(action).strong().color(primary_text()))
                    .corner_radius(8)
                    .fill(Color32::from_rgb(38, 42, 50))
                    .min_size(egui::vec2(80.0, 32.0)),
            );
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), 44.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    if let Some(name) = name {
                        ui.vertical(|ui| {
                            ui.label(RichText::new(provider).strong().color(primary_text()));
                            ui.add(
                                egui::Label::new(
                                    RichText::new(name).small().color(secondary_text()),
                                )
                                .truncate(),
                            );
                        });
                    } else {
                        ui.label(RichText::new(provider).strong().color(primary_text()));
                    }
                },
            );
            response
        },
    )
    .inner
}

fn settings_toggle_row(ui: &mut egui::Ui, label: &str, on: bool) -> bool {
    let mut clicked = false;
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), 34.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            let text_width = (ui.available_width() - 74.0).max(180.0);

            ui.allocate_ui_with_layout(
                egui::vec2(text_width, 34.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.label(RichText::new(label).strong().color(primary_text()));
                },
            );

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if toggle(ui, on) {
                    clicked = true;
                }
            });
        },
    );
    clicked
}

struct AddonRow<'a> {
    name: &'a str,
    author: Option<&'a str>,
    url: &'a str,
    version: Option<&'a str>,
    /// `None` for addons that are always installed.
    toggle: Option<bool>,
}

/// One addon: name and author on the left; installed version and toggle on
/// the right. Returns true when the toggle was clicked.
fn addon_row(ui: &mut egui::Ui, row: AddonRow<'_>) -> bool {
    let mut clicked = false;
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), 34.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            addon_link(
                ui,
                RichText::new(row.name).strong().color(primary_text()),
                row.url,
            );
            if let Some(author) = row.author {
                ui.label(
                    RichText::new(format!("by {author}"))
                        .small()
                        .color(muted_text()),
                );
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                match row.toggle {
                    Some(on) => clicked = toggle(ui, on),
                    // Always installed: keep versions aligned with toggled rows.
                    None => {
                        ui.allocate_exact_size(egui::vec2(46.0, 24.0), egui::Sense::hover());
                    }
                }
                if let Some(version) = row.version.filter(|_| row.toggle != Some(false)) {
                    ui.add_space(12.0);
                    ui.label(RichText::new(version).small().color(secondary_text()));
                }
            });
        },
    );
    clicked
}

/// A link whose hover underline sits at the same height under every name.
/// egui's own hyperlink underlines at the bottom of the drawn letters, so a
/// name with a descender (BugGrabber's "g") got a lower line than one
/// without (Advance Raid Tools Media). This draws it at the text line's
/// bottom instead, which depends only on the font.
fn addon_link(ui: &mut egui::Ui, text: RichText, url: &str) -> egui::Response {
    let label = egui::Label::new(text)
        .sense(egui::Sense::click())
        .selectable(false);
    let (galley_pos, galley, response) = label.layout_in_ui(ui);
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Link, ui.is_enabled(), galley.text())
    });

    if ui.is_rect_visible(response.rect) {
        let text_rect = galley.rect.translate(galley_pos.to_vec2());
        ui.painter()
            .galley(galley_pos, galley, ui.visuals().text_color());
        if response.hovered() || response.has_focus() {
            let width = ui.style().interact(&response).fg_stroke.width;
            let y = text_rect.bottom() - 1.0;
            ui.painter().hline(
                text_rect.x_range(),
                y,
                Stroke::new(width, ui.visuals().hyperlink_color),
            );
        }
    }

    if response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if response.clicked_with_open_in_background() {
        ui.ctx().open_url(egui::OpenUrl::new_tab(url));
    } else if response.clicked() {
        ui.ctx().open_url(egui::OpenUrl::same_tab(url));
    }
    if ui.style().url_in_tooltip {
        response.on_hover_text(url)
    } else {
        response
    }
}

fn initial_presence_state() -> PresenceUiState {
    if presence::configured() {
        PresenceUiState::Idle
    } else {
        PresenceUiState::Unavailable(presence::configuration_error())
    }
}

fn tab_button(ui: &mut egui::Ui, text: &str, selected: bool, width: f32) -> egui::Response {
    let fill = if selected {
        Color32::from_rgb(38, 42, 50)
    } else {
        Color32::from_rgb(24, 27, 33)
    };
    let stroke = if selected {
        Stroke::new(1.0_f32, Color32::from_rgb(71, 78, 91))
    } else {
        Stroke::new(1.0_f32, panel_stroke())
    };
    let color = if selected {
        primary_text()
    } else {
        secondary_text()
    };

    ui.add_sized(
        egui::vec2(width, 34.0),
        egui::Button::new(RichText::new(text).strong().color(color))
            .corner_radius(egui::CornerRadius::same(8))
            .fill(fill)
            .stroke(stroke),
    )
}

pub(crate) fn empty_panel_message(ui: &mut egui::Ui, title: &str, detail: &str) {
    ui.vertical_centered(|ui| {
        ui.add_space(18.0);
        ui.label(
            RichText::new(title)
                .size(18.0)
                .strong()
                .color(primary_text()),
        );
        ui.add(egui::Label::new(RichText::new(detail).color(secondary_text())).wrap());
        ui.add_space(18.0);
    });
}

pub(crate) fn roster_notice(ui: &mut egui::Ui, detail: &str) {
    egui::Frame::NONE
        .fill(Color32::from_rgb(45, 39, 31))
        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(73, 61, 43)))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.add(egui::Label::new(RichText::new(detail).color(secondary_text())).wrap());
        });
}

pub(crate) fn roster_member_status(member: &RosterMember) -> String {
    if member.online {
        let version = member
            .app_version
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .map(|value| format!("v{value}"));
        let platform = member
            .platform
            .as_deref()
            .filter(|value| !value.trim().is_empty());

        match (version, platform) {
            (Some(version), Some(platform)) => format!("Online - {version} {platform}"),
            (Some(version), None) => format!("Online - {version}"),
            _ => "Online".to_string(),
        }
    } else if member.last_seen_at.is_some() {
        "Offline".to_string()
    } else {
        "Not reporting".to_string()
    }
}

pub(crate) fn roster_refresh_label(generated_at: &str, online_window_seconds: u64) -> String {
    format!(
        "Updated {generated_at}. Online means seen in the last {}.",
        duration_label(online_window_seconds)
    )
}

fn duration_label(seconds: u64) -> String {
    if seconds >= 60 && seconds % 60 == 0 {
        let minutes = seconds / 60;
        if minutes == 1 {
            "1 minute".to_string()
        } else {
            format!("{minutes} minutes")
        }
    } else if seconds == 1 {
        "1 second".to_string()
    } else {
        format!("{seconds} seconds")
    }
}

fn saved_auth_state(status: Result<SessionStatus, String>) -> AuthUiState {
    match status {
        Ok(SessionStatus::ConfigMissing(error)) => AuthUiState::ConfigMissing(error),
        Ok(SessionStatus::SignedOut) => AuthUiState::SignedOut,
        Ok(SessionStatus::NeedsRefresh) => AuthUiState::Refreshing,
        Ok(SessionStatus::Authorized(user)) => AuthUiState::Authorized(user),
        Err(error) => AuthUiState::Denied(error),
    }
}

fn login_content_height(state: &AuthUiState) -> f32 {
    let base = 52.0 + 18.0 + 30.0 + 6.0 + 20.0 + 24.0 + 46.0;
    if matches!(state, AuthUiState::Checking | AuthUiState::Refreshing) {
        base + 44.0
    } else if matches!(state, AuthUiState::Denied(_) | AuthUiState::Retrying) {
        base + 52.0
    } else {
        base
    }
}

fn login_copy(state: &AuthUiState) -> (&'static str, String, &'static str, bool) {
    match state {
        AuthUiState::ConfigMissing(error) => ("Setup needed", error.clone(), "Unavailable", false),
        AuthUiState::SignedOut => (
            "Sign in",
            "Use Discord to continue.".to_string(),
            "Continue with Discord",
            true,
        ),
        AuthUiState::Checking => (
            "Waiting for Discord",
            "Complete the prompt in your browser.".to_string(),
            "Waiting...",
            false,
        ),
        AuthUiState::Refreshing => (
            "Checking Discord",
            "Restoring your saved sign-in.".to_string(),
            "Checking...",
            false,
        ),
        AuthUiState::Retrying => (
            "Reconnecting to Discord",
            "Your sign-in is saved. Brick will retry automatically.".to_string(),
            "Retry now",
            true,
        ),
        AuthUiState::Authorized(user) => (
            "Ready",
            format!("Signed in as {}.", user.display_name),
            "Continue",
            false,
        ),
        AuthUiState::Denied(error) => (
            "Could not verify access",
            friendly_auth_problem(error),
            "Try again",
            true,
        ),
    }
}

fn friendly_auth_problem(status: &str) -> String {
    let lower = status.to_ascii_lowercase();
    if lower.contains("does not have") || lower.contains("role") {
        "This Discord account needs a Raider or Officer role in an eligible guild.".to_string()
    } else if lower.contains("timed out") {
        "Discord login timed out. Try again when the browser prompt is ready.".to_string()
    } else if lower.contains("invalid_client") || lower.contains("configured") {
        "Brick could not use its Discord app configuration.".to_string()
    } else if lower.contains("401")
        || lower.contains("unauthorized")
        || lower.contains("revoked")
        || lower.contains("expired")
    {
        "The saved Discord session expired or was revoked.".to_string()
    } else {
        "Discord could not verify access right now.".to_string()
    }
}

pub(crate) fn friendly_roster_problem(status: &str) -> String {
    let lower = status.to_ascii_lowercase();
    if lower.contains("built without") || lower.contains("configured") {
        "Roster service is not configured for this Brick build.".to_string()
    } else if lower.contains("rate limit") || lower.contains("429") {
        "Discord is rate limiting roster checks. Brick will retry automatically.".to_string()
    } else if lower.contains("session") || lower.contains("authorization") || lower.contains("401")
    {
        "Sign in again so Brick can refresh roster access.".to_string()
    } else if lower.contains("bot")
        || lower.contains("discord request failed")
        || lower.contains("server members")
        || lower.contains("403")
    {
        "The roster server cannot read Discord yet. Check the bot token and Server Members Intent."
            .to_string()
    } else {
        "Brick could not reach the roster service. It will try again automatically.".to_string()
    }
}

fn app_update_status_text(state: &AppUpdateUiState) -> String {
    match state {
        AppUpdateUiState::Idle => String::new(),
        AppUpdateUiState::Checking => "Checking".to_string(),
        AppUpdateUiState::UpToDate => "Up to date".to_string(),
        AppUpdateUiState::Available(_) => "Update available".to_string(),
        AppUpdateUiState::Installing => "Installing update".to_string(),
        AppUpdateUiState::Error(message) => message.clone(),
    }
}

fn friendly_app_update_problem(status: &str) -> String {
    let lower = status.to_ascii_lowercase();
    if lower.contains("signature") || lower.contains("sha") || lower.contains("mismatch") {
        "Update not trusted".to_string()
    } else if lower.contains("supported") {
        "No installer for this device".to_string()
    } else {
        "Could not check updates".to_string()
    }
}

fn current_version(clients: &[WowClient]) -> Option<String> {
    let mut versions = clients
        .iter()
        .filter_map(|client| client.last_installed_version.as_deref())
        .filter(|version| !version.trim().is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>();
    versions.sort();
    versions.dedup();

    match versions.len() {
        0 => None,
        1 => versions.into_iter().next(),
        _ => Some("Mixed versions".to_string()),
    }
}

fn status_needs_attention(status: &str) -> bool {
    let status = status.to_ascii_lowercase();
    status.contains("failed")
        || status.contains("error")
        || status.contains("invalid")
        || status.contains("mismatch")
        || status.contains("not available")
        || status.contains("not published")
        || status.contains("stopped unexpectedly")
        || status.contains("could not")
        || status.contains("permission")
        || status.contains("refused")
}

fn friendly_problem(status: &str) -> String {
    let lower = status.to_ascii_lowercase();
    let disk_full = lower.contains("os error 112")
        || lower.contains("os error 28")
        || lower.contains("not enough space")
        || lower.contains("no space left")
        || lower.contains("disk full")
        || lower.contains("storage full");
    if lower.contains("could not find a supported wow client folder") {
        return "Brick did not recognize that folder as a WoW game folder. Select the World of Warcraft folder or a game folder such as _retail_.".to_string();
    }
    if settings_problem(status) {
        if disk_full {
            "Brick could not save its settings because the disk is full. Free some space; Brick will retry automatically.".to_string()
        } else if lower.contains("save") || lower.contains("write") {
            "Brick could not save its settings. Check disk space and access to Brick's settings folder.".to_string()
        } else {
            "Brick could not read its settings. Check access to Brick's settings folder; Brick will retry automatically.".to_string()
        }
    } else if disk_full {
        "Brick ran out of disk space. Free some space; Brick will retry automatically.".to_string()
    } else if lower.contains("download")
        || lower.contains("request")
        || lower.contains("not available")
    {
        "Brick could not reach the update service. It will try again automatically.".to_string()
    } else if lower.contains("signature") || lower.contains("sha") || lower.contains("mismatch") {
        "Brick rejected an update because it could not verify it.".to_string()
    } else if lower.contains("permission") || lower.contains("access") || lower.contains("denied") {
        "Brick could not write to one of the selected WoW folders.".to_string()
    } else if lower.contains("tray") {
        "Brick is running, but the system tray is not available on this desktop.".to_string()
    } else {
        "Brick could not update Advance Raid Tools. It will try again automatically.".to_string()
    }
}

fn settings_problem(status: &str) -> bool {
    let lower = status.to_ascii_lowercase();
    lower.contains("brick settings")
        || lower.contains("settings.json")
        || lower.contains("appdata/localappdata")
        || lower.contains("home/xdg_config_home")
}

fn app_background() -> Color32 {
    Color32::from_rgb(21, 23, 28)
}

pub(crate) fn panel_background() -> Color32 {
    Color32::from_rgb(29, 32, 38)
}

pub(crate) fn panel_stroke() -> Color32 {
    Color32::from_rgb(47, 52, 61)
}

pub(crate) fn primary_text() -> Color32 {
    Color32::from_rgb(241, 244, 248)
}

pub(crate) fn secondary_text() -> Color32 {
    Color32::from_rgb(183, 194, 208)
}

pub(crate) fn muted_text() -> Color32 {
    Color32::from_rgb(130, 142, 158)
}

pub(crate) fn success_accent() -> Color32 {
    Color32::from_rgb(69, 211, 127)
}

pub(crate) fn warning_accent() -> Color32 {
    Color32::from_rgb(236, 178, 80)
}

pub(crate) fn error_accent() -> Color32 {
    Color32::from_rgb(244, 91, 102)
}

pub(crate) fn info_accent() -> Color32 {
    Color32::from_rgb(94, 168, 224)
}

#[cfg(test)]
pub(crate) mod tests {
    pub(crate) fn apply_style(ctx: &egui::Context) {
        super::configure_style(ctx);
    }
    use super::*;
    use eframe::App as _;

    #[cfg(target_os = "linux")]
    #[test]
    fn the_minimized_state_is_the_one_eframe_read_for_the_frame() {
        let ctx = egui::Context::default();
        for reported in [Some(true), Some(false), None] {
            let mut input = egui::RawInput::default();
            input
                .viewports
                .entry(egui::ViewportId::ROOT)
                .or_default()
                .minimized = reported;
            let mut read = Some(reported != Some(true));
            let _ = ctx.run_ui(input, |ui| read = reported_minimized(ui.ctx()));
            assert_eq!(read, reported);
        }
    }

    // No disk, network, tray, or saved user session is needed to exercise scheduling.
    fn app() -> BrickApp {
        let now = Instant::now();
        let mut app = BrickApp {
            view: AppView::default(),
            view_initialized: true,
            status: "Ready".into(),
            view_error: None,
            view_work: ViewWork::default(),
            egui_ctx: egui::Context::default(),
            sync_lock: Arc::new(Mutex::new(())),
            auth_state: AuthUiState::Authorized(AuthorizedUser {
                user_id: "test".into(),
                display_name: "Test".into(),
                username: "test".into(),
                guild_name: "Advance".into(),
                role_label: "Raider".into(),
                expires_at_unix: u64::MAX,
                created_at_unix: u64::MAX,
                guild_id: crate::guild::ADVANCE.into(),
                guilds: Vec::new(),
            }),
            presence_state: PresenceUiState::Idle,
            streams: StreamsUi::default(),
            profile: ProfileUi::default(),
            guild: GuildUi::default(),
            attendance: AttendanceUi::default(),
            planner: PlannerUi::default(),
            active_tab: MainTab::Home,
            sync_rx: None,
            auth_rx: None,
            guild_rx: None,
            guild_switching: false,
            guild_access_lost: false,
            last_guild_check: now,
            app_update_rx: None,
            app_update_install_rx: None,
            roster_rx: None,
            app_update_state: AppUpdateUiState::UpToDate,
            brick_texture: None,
            tray: None,
            tray_attempted: true,
            window_visible: true,
            initial_visibility_applied: true,
            #[cfg(target_os = "linux")]
            native_wayland: false,
            quit_requested: false,
            confirm_logout: false,
            show_request_rx: mpsc::channel().1,
            last_show_request: None,
            last_auth_check: now,
            last_view_refresh: now,
            last_app_update_check: now,
            last_roster_refresh: now,
            roster_notice: None,
            erasure: crate::account_erasure_ui::ErasureUi::default(),
            #[cfg(target_os = "linux")]
            saved_session_rx: None,
        };
        app.streams.bind_provider_account("test");
        app
    }

    #[test]
    fn a_player_rests_only_while_brick_is_in_use_on_another_tab() {
        let mut app = app();
        app.active_tab = MainTab::Guild;
        assert!(app.away_from_streams());
        // On the Streams tab the player is in use, not resting.
        app.active_tab = MainTab::Streams;
        assert!(!app.away_from_streams());
        app.active_tab = MainTab::Guild;
        // Hidden to the tray, switching guild or without access it closes.
        app.window_visible = false;
        assert!(!app.away_from_streams());
        app.window_visible = true;
        app.guild_switching = true;
        assert!(!app.away_from_streams());
        app.guild_switching = false;
        app.guild_access_lost = true;
        assert!(!app.away_from_streams());
        app.guild_access_lost = false;
        app.auth_state = AuthUiState::SignedOut;
        assert!(!app.away_from_streams());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_window_shows_checking_until_the_saved_sign_in_is_read() {
        let mut app = app();
        app.streams = StreamsUi::default();
        app.auth_state = AuthUiState::Refreshing;
        let (tx, rx) = mpsc::channel();
        app.saved_session_rx = Some(rx);
        // Still being read: nothing changes, and no renewal is started for it.
        app.poll_saved_session();
        assert!(matches!(app.auth_state, AuthUiState::Refreshing));
        assert!(app.reading_saved_session() && app.auth_rx.is_none());
        assert_eq!(login_copy(&app.auth_state).0, "Checking Discord");

        tx.send(Ok(SessionStatus::SignedOut)).unwrap();
        app.poll_saved_session();
        assert!(matches!(app.auth_state, AuthUiState::SignedOut));
        assert!(!app.reading_saved_session());

        // A keyring that could not be read says so, as it did at start-up.
        let (tx, rx) = mpsc::channel();
        app.saved_session_rx = Some(rx);
        tx.send(Err("Unlock your keyring".into())).unwrap();
        app.poll_saved_session();
        assert!(
            matches!(&app.auth_state, AuthUiState::Denied(error) if error == "Unlock your keyring")
        );

        // A reader that stopped without an answer does not leave the window waiting.
        let (tx, rx) = mpsc::channel::<Result<SessionStatus, String>>();
        app.saved_session_rx = Some(rx);
        app.auth_state = AuthUiState::Refreshing;
        drop(tx);
        app.poll_saved_session();
        assert!(matches!(app.auth_state, AuthUiState::Denied(_)));
        assert!(!app.reading_saved_session());
    }

    #[test]
    fn routine_auth_renewal_preserves_only_the_same_accounts_viewing_session() {
        let mut app = app();
        let AuthUiState::Authorized(user) = &app.auth_state else {
            unreachable!()
        };
        let user = user.clone();
        let sessions = app.streams.personal_provider_sessions();
        let old_access = crate::guild::Access::new(
            "fixture".into(),
            user.guild_id.clone(),
            user.user_id.clone(),
            crate::guild::generation(),
        );
        let (guild_tx, guild_rx) = mpsc::channel();
        app.guild_rx = Some(guild_rx);
        app.prepare_auth_refresh();
        assert!(!app.auth_state.is_authorized());
        assert!(old_access.check().is_err());
        assert!(guild_tx.send(Ok(user.clone())).is_err());
        let (_auth_tx, auth_rx) = mpsc::channel();
        app.auth_rx = Some(auth_rx);
        let ctx = egui::Context::default();
        assert!(!app.tick_streams(&ctx));
        assert!(!sessions.ended_for_test());
        assert!(std::rc::Rc::ptr_eq(
            &sessions,
            &app.streams.personal_provider_sessions()
        ));
        // Successful restore checks the retained account even though the auth
        // enum no longer contains its previous Authorized value.
        app.reset_changed_guild(&user);
        app.auth_state = AuthUiState::Authorized(user.clone());
        assert!(std::rc::Rc::ptr_eq(
            &sessions,
            &app.streams.personal_provider_sessions()
        ));
        app.prepare_auth_refresh();
        let mut other = user;
        other.user_id = "different-account".into();
        app.reset_changed_guild(&other);
        assert!(sessions.ended_for_test());
        assert!(!std::rc::Rc::ptr_eq(
            &sessions,
            &app.streams.personal_provider_sessions()
        ));
    }

    #[test]
    fn auth_renewal_retains_personal_state_only_across_retryable_failures() {
        for outcome in [Some(false), Some(true), None] {
            let mut app = app();
            let sessions = app.streams.personal_provider_sessions();
            app.prepare_auth_refresh();
            let (tx, rx) = mpsc::channel();
            app.auth_rx = Some(rx);
            if let Some(retryable) = outcome {
                tx.send(Err(RefreshError {
                    message: "Synthetic renewal failure".into(),
                    retryable,
                }))
                .unwrap();
            }
            drop(tx);
            app.poll_auth();
            assert!(!app.auth_state.is_authorized());
            if outcome == Some(true) {
                let ctx = egui::Context::default();
                assert!(!app.tick_streams(&ctx));
                assert!(matches!(app.auth_state, AuthUiState::Retrying));
                assert!(!sessions.ended_for_test());
                assert!(std::rc::Rc::ptr_eq(
                    &sessions,
                    &app.streams.personal_provider_sessions()
                ));
                app.prepare_auth_refresh();
                assert!(!sessions.ended_for_test());
                assert!(std::rc::Rc::ptr_eq(
                    &sessions,
                    &app.streams.personal_provider_sessions()
                ));
            } else {
                assert!(sessions.ended_for_test());
                assert!(!std::rc::Rc::ptr_eq(
                    &sessions,
                    &app.streams.personal_provider_sessions()
                ));
            }
        }
    }

    #[test]
    fn guild_change_preserves_viewing_identity_but_account_change_ends_it() {
        let mut app = app();
        let sessions = app.streams.personal_provider_sessions();
        let AuthUiState::Authorized(user) = &app.auth_state else {
            unreachable!();
        };
        let mut next = user.clone();
        next.guild_id = crate::guild::ASCENDANCE.into();
        app.reset_changed_guild(&next);
        assert!(std::rc::Rc::ptr_eq(
            &sessions,
            &app.streams.personal_provider_sessions()
        ));
        assert!(!sessions.ended_for_test());
        app.auth_state = AuthUiState::Authorized(next.clone());
        next.user_id = "another-account".into();
        app.reset_changed_guild(&next);
        assert!(sessions.ended_for_test());
        assert!(!std::rc::Rc::ptr_eq(
            &sessions,
            &app.streams.personal_provider_sessions()
        ));
    }

    #[test]
    fn guild_access_loss_pauses_the_panel_and_recovers_another_membership() {
        let mut app = app();
        let AuthUiState::Authorized(user) = &app.auth_state else {
            unreachable!();
        };
        let mut next = user.clone();
        next.guild_id = crate::guild::ASCENDANCE.into();
        next.guild_name = "Ascendance".into();
        let old_access = crate::guild::Access::new(
            "fixture-token".into(),
            user.guild_id.clone(),
            user.user_id.clone(),
            crate::guild::generation(),
        );
        let (guild_tx, guild_rx) = mpsc::channel();
        app.guild_rx = Some(guild_rx); // Already pending: no network or credential access.
        let (_roster_tx, roster_rx) = mpsc::channel();
        app.roster_rx = Some(roster_rx);
        app.roster_notice = Some("Previous guild data".into());

        app.handle_guild_access_loss();
        assert!(app.auth_state.is_authorized());
        assert!(app.guild_access_lost);
        assert!(app.roster_rx.is_none());
        assert!(app.roster_notice.is_none());
        assert!(old_access.check().is_err());

        guild_tx
            .send(Err("Temporary service failure".to_string().into()))
            .unwrap();
        app.poll_guilds();
        assert!(app.auth_state.is_authorized());
        assert!(app.guild_access_lost);

        let (guild_tx, guild_rx) = mpsc::channel();
        app.guild_rx = Some(guild_rx);
        guild_tx.send(Ok(next.clone())).unwrap();
        app.poll_guilds();
        let AuthUiState::Authorized(current) = &app.auth_state else {
            panic!("The other eligible guild must remain available without login");
        };
        assert_eq!(current.guild_id, crate::guild::ASCENDANCE);
        assert_eq!(current.user_id, next.user_id);
        assert_eq!(current.created_at_unix, next.created_at_unix);
        assert!(!app.guild_access_lost);
    }

    // Inspect both allocated rows and painted frames/text after the previous-frame
    // WidgetState has caught up. A single hover frame misses egui's ButtonStyle path.
    pub(crate) fn assert_static_button_hover(labels: &[&str], mut draw: impl FnMut(&mut egui::Ui)) {
        #[derive(Debug, PartialEq)]
        enum Geometry {
            Rect(egui::Rect, egui::CornerRadius, f32),
            Text(String, egui::Pos2, egui::Vec2),
        }
        fn collect(shape: &egui::Shape, out: &mut Vec<Geometry>) {
            match shape {
                egui::Shape::Rect(rect) => out.push(Geometry::Rect(
                    rect.rect,
                    rect.corner_radius,
                    rect.stroke.width,
                )),
                egui::Shape::Text(text) => out.push(Geometry::Text(
                    text.galley.text().into(),
                    text.pos,
                    text.galley.size(),
                )),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        collect(shape, out);
                    }
                }
                _ => {}
            }
        }
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let ctx = egui::Context::default();
            configure_style(&ctx);
            ctx.set_pixels_per_point(scale);
            let mut frame = |events| {
                let mut bounds = egui::Rect::NOTHING;
                let output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(980.0, 720.0),
                        )),
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        draw(ui);
                        bounds = ui.min_rect();
                    },
                );
                let mut geometry = Vec::new();
                for shape in output.shapes {
                    collect(&shape.shape, &mut geometry);
                }
                (bounds, geometry)
            };
            frame(vec![]);
            frame(vec![]);
            let baseline = frame(vec![]);
            for label in labels {
                let center = baseline
                    .1
                    .iter()
                    .find_map(|part| match part {
                        Geometry::Text(text, pos, size) if text == label => {
                            Some(*pos + *size * 0.5)
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("Missing button {label}"));
                // The first frame discovers hover; later frames allocate with it.
                for n in 0..4 {
                    assert_eq!(
                        baseline,
                        frame(vec![egui::Event::PointerMoved(center)]),
                        "Button {label}, hover frame {n}, scale {scale} changed geometry",
                    );
                }
                for n in 0..4 {
                    assert_eq!(
                        baseline,
                        frame(vec![egui::Event::PointerGone]),
                        "Button {label}, exit frame {n}, scale {scale} changed geometry",
                    );
                }
            }
        }
    }

    #[test]
    fn common_buttons_keep_painted_geometry_on_hover() {
        assert_static_button_hover(
            &[
                "Refresh",
                "Choose Folder",
                "Log out",
                "Save profile",
                "Advanced",
            ],
            |ui| {
                ui.horizontal(|ui| {
                    secondary_button(ui, "Refresh");
                    primary_button(ui, "Choose Folder");
                    danger_button(ui, "Log out");
                    let _ = ui.button("Save profile");
                    ui.add_sized(
                        [80.0, 28.0],
                        egui::Button::new("Advanced").stroke(Stroke::new(1.0_f32, panel_stroke())),
                    );
                });
            },
        );
    }

    #[test]
    fn settings_accounts_align_actions_with_short_absent_and_long_names() {
        let long_name = "A very long account name ".repeat(20);
        for width in [720.0, 980.0, 1600.0] {
            let ctx = egui::Context::default();
            let mut previous = None;
            for name in [None, Some("Isogi"), Some(long_name.as_str())] {
                for label in ["Sign in", "Sign out"] {
                    let mut buttons = Vec::new();
                    let _ = ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(egui::Rect::from_min_size(
                                egui::Pos2::ZERO,
                                egui::vec2(width, 560.0),
                            )),
                            ..Default::default()
                        },
                        |ui| {
                            ui.set_width(width - 80.0);
                            ui.columns(2, |columns| {
                                for (column, provider) in
                                    columns.iter_mut().zip(["YouTube", "Twitch"])
                                {
                                    let available = column.max_rect();
                                    let button =
                                        settings_account_row(column, provider, name, label);
                                    assert_eq!(button.rect.right(), available.right());
                                    assert_eq!(button.rect.size(), egui::vec2(80.0, 32.0));
                                    assert!(column.min_rect().right() <= available.right());
                                    buttons.push(button.rect);
                                }
                            });
                        },
                    );
                    assert_eq!(buttons[0].top(), buttons[1].top());
                    if let Some(previous) = &previous {
                        assert_eq!(&buttons, previous);
                    }
                    previous = Some(buttons);
                }
            }
        }
    }

    #[test]
    fn both_update_headers_keep_painted_geometry_on_hover() {
        for available in [false, true] {
            for review in [false, true] {
                let mut app = app();
                if available {
                    app.app_update_state = AppUpdateUiState::Available("0.4.7".into());
                }
                let label = if available {
                    "Update now"
                } else if review {
                    "Check updates"
                } else {
                    "Check for updates"
                };
                assert_static_button_hover(&["Home", "Guild", "Streams", label], |ui| {
                    if review {
                        app.draw_review_header(ui);
                    } else {
                        app.draw_header(ui);
                        app.draw_tab_bar(ui);
                    }
                });
            }
        }
    }

    fn overdue() -> Instant {
        Instant::now() - Duration::from_secs(600)
    }

    #[test]
    fn review_header_keeps_navigation_and_update_states_in_one_bounded_row() {
        for size in [
            egui::vec2(720.0, 560.0),
            egui::vec2(980.0, 600.0),
            egui::vec2(1440.0, 900.0),
        ] {
            for state in [
                AppUpdateUiState::UpToDate,
                AppUpdateUiState::Checking,
                AppUpdateUiState::Available("0.4.2".into()),
                AppUpdateUiState::Installing,
                AppUpdateUiState::Error("Update not trusted".into()),
                AppUpdateUiState::Error("An unexpectedly long update failure message ".repeat(20)),
            ] {
                let mut app = app();
                if let AuthUiState::Authorized(user) = &mut app.auth_state {
                    user.guild_name =
                        "A guild with a deliberately long name for layout checks".into();
                    user.guilds = ["11", "22", "33"].into_iter().map(|id| serde_json::from_value(serde_json::json!({
                        "guildId": id, "guildName": user.guild_name, "displayName": "Raider", "roleLabel": "Raider",
                        "roleIds": ["1"], "authorizedRoleIds": ["1"]
                    })).unwrap()).collect();
                    user.guild_id = "11".into();
                }
                app.active_tab = MainTab::Streams;
                app.app_update_state = state.clone();
                if matches!(
                    state,
                    AppUpdateUiState::Checking | AppUpdateUiState::Installing
                ) {
                    app.app_update_rx = Some(mpsc::channel().1);
                }
                let ctx = egui::Context::default();
                configure_style(&ctx);
                for _ in 0..2 {
                    let _ = ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                            ..Default::default()
                        },
                        |ui| {
                            egui::Frame::NONE
                                .inner_margin(egui::Margin::symmetric(20, 12))
                                .show(ui, |ui| {
                                    let before = ui.available_rect_before_wrap();
                                    app.draw_review_header(ui);
                                    assert!(
                                        ui.min_rect().right() <= before.right() + 1.0,
                                        "Header expanded beyond the window"
                                    );
                                    assert!(
                                        ui.min_rect().bottom() <= before.top() + 35.0,
                                        "Header wrapped into the replay workspace: size={size:?}, actual={:?}, before={before:?}", ui.min_rect()
                                    );
                                });
                        },
                    );
                }
            }
        }
    }

    #[test]
    fn settings_failures_are_distinct_from_addon_failures_even_without_clients() {
        let mut app = app();
        for error in [
            "Failed to parse settings.json: EOF while parsing a value at line 1 column 0",
            "Failed to save Brick settings at C:\\Users\\User\\settings.json: There is not enough space on the disk. (os error 112)",
            "Failed to read Brick settings at settings.json: Access is denied. (os error 5)",
        ] {
            app.status = error.into();
            let status = app.display_status().unwrap();
            assert_eq!(status.title, "Settings need attention");
            assert!(status.detail.contains("settings"));
            assert!(!status.detail.contains("Advance Raid Tools"));
            assert!(!status.detail.contains("WoW folders"));
            assert!(status.version.is_none());
        }
        assert!(
            friendly_problem("Failed to write settings.json: os error 112")
                .contains("disk is full")
        );
        assert!(friendly_problem(
            "Failed to save Brick settings: No space left on device (os error 28)"
        )
        .contains("disk is full"));
        let folder = friendly_problem(
            "C:\\Program Files (x86)\\World of Warcraft\\_foo_: Could not find a supported WoW client folder. Select the World of Warcraft folder or a _retail_/_ptr_ client folder.",
        );
        assert!(folder.contains("WoW game folder"));
        assert!(!folder.contains("Advance Raid Tools"));
    }

    #[test]
    fn successful_view_retry_clears_its_error_but_preserves_unrelated_failures() {
        let mut app = app();
        app.apply_view_refresh(Err("Failed to read Brick settings".into()));
        app.apply_view_refresh(Ok(AppView::default()));
        assert_eq!(app.status, "Ready");
        assert!(app.view_error.is_none());

        app.apply_view_refresh(Err("Failed to read Brick settings".into()));
        app.status = "Failed to verify addon signature".into();
        app.apply_view_refresh(Ok(AppView::default()));
        assert_eq!(app.status, "Failed to verify addon signature");
    }

    #[test]
    fn confirmed_roster_role_keeps_sections_and_discards_older_refresh() {
        let mut app = app();
        app.presence_state = PresenceUiState::Ready(serde_json::from_value(serde_json::json!({
            "generatedAt":"2026-09-10", "onlineWindowSeconds":60, "canEditRoles":true,
            "officers":[{"userId":"1","name":"Officer","role":"Officer","online":true,"raidRole":"dps"}],
            "raiders":[
                {"userId":"2","name":"Zulu","role":"Raider","online":true,"raidRole":"healer"},
                {"userId":"3","name":"Alpha","role":"Raider","online":true,"raidRole":"tank"}
            ]
        })).unwrap());
        let (tx, rx) = mpsc::channel();
        app.roster_rx = Some(rx);
        app.apply_roster_role("2", Some(RaidRole::Tank));
        let PresenceUiState::Ready(roster) = &app.presence_state else {
            panic!("roster was cleared");
        };
        assert_eq!(roster.officers[0].user_id, "1");
        assert_eq!(
            roster
                .raiders
                .iter()
                .map(|member| member.user_id.as_str())
                .collect::<Vec<_>>(),
            ["3", "2"]
        );
        assert_eq!(roster.raiders[1].raid_role, Some(RaidRole::Tank));
        assert!(app.roster_rx.is_none());
        assert!(tx.send(Ok(roster.clone())).is_err());
        assert!(app.last_roster_refresh.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn disabling_open_at_login_does_not_change_addon_update_status() {
        let mut app = app();
        app.view.settings.startup_enabled = false;
        app.view.settings.clients.push(WowClient {
            id: "retail".into(),
            flavor: addon::Flavor::Retail,
            path: "World of Warcraft/_retail_".into(),
            game_version: None,
            last_installed_version: Some("1.7.1".into()),
            last_installed_sha256: Some("abc123".into()),
            last_sync_at: None,
        });
        // Routine addon work never puts a banner in front of the user.
        assert!(app.display_status().is_none());
        app.status = "Installed 1.7.1 on 1 client(s).".into();
        assert!(app.display_status().is_none());
        app.sync_rx = Some(mpsc::channel().1);
        assert!(app.display_status().is_none());
    }

    #[test]
    fn unknown_wayland_visibility_preserves_hidden_state_until_user_focuses() {
        let mut app = app();
        app.window_visible = false;
        app.update_window_visibility(None, None, false);
        assert!(!app.window_visible);
        app.update_window_visibility(None, None, true);
        assert!(app.window_visible);
        app.update_window_visibility(Some(true), Some(true), false);
        assert!(!app.window_visible);
        app.update_window_visibility(Some(true), Some(false), false);
        assert!(app.window_visible);
    }

    #[test]
    fn completed_update_check_keeps_hidden_window_hidden() {
        let mut app = app();
        app.window_visible = false;
        let (tx, rx) = mpsc::channel();
        app.app_update_rx = Some(rx);
        tx.send(Ok(Some(AvailableAppUpdate {
            version: "9.0.0".into(),
        })))
        .unwrap();
        let ctx = app.egui_ctx.clone();
        let output = ctx.run_ui(egui::RawInput::default(), |_| app.poll_app_update(&ctx));
        assert!(!app.window_visible);
        assert!(app.app_update_rx.is_none());
        assert!(matches!(
            app.app_update_state,
            AppUpdateUiState::Available(_)
        ));
        assert!(output.viewport_output[&egui::ViewportId::ROOT]
            .commands
            .is_empty());
    }

    #[test]
    fn offered_update_does_not_keep_an_expired_repaint_deadline() {
        let mut app = app();
        app.app_update_state = AppUpdateUiState::Available("9.0.0".into());
        app.last_app_update_check = overdue();
        app.start_periodic_app_update_check();
        assert!(app.app_update_rx.is_none());
        assert!(app.next_repaint_after() > Duration::from_secs(50));
    }

    #[test]
    fn workers_sleep_until_completion_instead_of_polling_every_100ms() {
        let mut app = app();
        app.app_update_rx = Some(mpsc::channel().1);
        app.sync_rx = Some(mpsc::channel().1);
        app.auth_rx = Some(mpsc::channel().1);
        app.roster_rx = Some(mpsc::channel().1);
        app.active_tab = MainTab::Guild;
        app.last_app_update_check = overdue();
        app.last_view_refresh = overdue();
        app.last_auth_check = overdue();
        app.last_roster_refresh = overdue();
        assert_eq!(app.next_repaint_after(), Duration::from_secs(60));
    }

    #[test]
    fn pending_installer_work_does_not_close_or_repaint_the_window() {
        let mut app = app();
        let (_tx, rx) = mpsc::channel();
        app.app_update_install_rx = Some(rx);
        app.app_update_state = AppUpdateUiState::Installing;
        app.last_app_update_check = overdue();
        let ctx = app.egui_ctx.clone();
        let output = ctx.run_ui(egui::RawInput::default(), |_| {
            app.poll_app_update_install(&ctx);
        });
        assert!(!app.quit_requested);
        assert!(app.app_update_install_rx.is_some());
        assert!(output.viewport_output[&egui::ViewportId::ROOT]
            .commands
            .is_empty());
        assert!(app.next_repaint_after() > Duration::from_secs(50));
    }

    #[test]
    fn unavailable_roster_does_not_retry_on_every_frame() {
        let mut app = app();
        app.active_tab = MainTab::Guild;
        app.presence_state = PresenceUiState::Unavailable("Not configured".into());
        app.last_roster_refresh = overdue();
        app.start_roster_refresh_if_stale();
        assert!(app.roster_rx.is_none());
        assert!(app.next_repaint_after() > Duration::from_secs(50));
    }

    #[test]
    fn failed_view_read_waits_before_retrying() {
        let mut app = app();
        app.last_view_refresh = overdue();
        app.view_initialized = false;
        app.apply_view_refresh(Err("Unreadable settings".into()));
        assert!(
            app.view_initialized,
            "an initial failure must leave the loading state"
        );
        assert_eq!(app.status, "Unreadable settings");
        assert_eq!(
            app.display_status().unwrap().title,
            "Settings need attention"
        );
        app.status = "Up to date".into();
        assert_eq!(
            app.display_status().unwrap().title,
            "Settings need attention"
        );
        assert!(app.next_repaint_after() > Duration::from_secs(50));
        app.apply_view_refresh(Ok(AppView::default()));
        assert!(app.view_error.is_none());
    }

    #[test]
    fn hidden_window_skips_roster_and_filesystem_refreshes() {
        let mut app = app();
        app.window_visible = false;
        app.active_tab = MainTab::Guild;
        app.last_roster_refresh = overdue();
        app.last_view_refresh = overdue();
        app.start_roster_refresh_if_stale();
        app.refresh_view_if_stale();
        assert!(app.roster_rx.is_none());
        assert_eq!(app.status, "Ready");
        assert!(app.next_repaint_after() > Duration::from_secs(50));
    }

    #[test]
    fn due_checks_still_wake_and_completed_workers_are_consumed() {
        let mut app = app();
        app.last_app_update_check = overdue();
        assert_eq!(app.next_repaint_after(), Duration::ZERO);
        let (tx, rx) = mpsc::channel();
        app.app_update_rx = Some(rx);
        tx.send(Ok(Some(AvailableAppUpdate {
            version: "9.0.0".into(),
        })))
        .unwrap();
        app.poll_app_update(&app.egui_ctx.clone());
        assert!(matches!(
            app.app_update_state,
            AppUpdateUiState::Available(_)
        ));
        assert!(app.next_repaint_after() > Duration::from_secs(50));
    }

    #[test]
    fn rendering_a_network_wait_does_not_request_animation_frames() {
        let mut app = app();
        app.app_update_rx = Some(mpsc::channel().1);
        app.app_update_state = AppUpdateUiState::Checking;
        app.sync_rx = Some(mpsc::channel().1);
        let ctx = app.egui_ctx.clone();
        let mut frame = eframe::Frame::_new_kittest();
        // Allow egui's initial layout and font passes to settle first.
        for _ in 0..5 {
            let _ = ctx.run_ui(egui::RawInput::default(), |ui| app.ui(ui, &mut frame));
        }
        let output = ctx.run_ui(egui::RawInput::default(), |ui| app.ui(ui, &mut frame));
        assert!(
            output.viewport_output[&egui::ViewportId::ROOT].repaint_delay > Duration::from_secs(1)
        );
    }
    #[test]
    fn a_temporary_refresh_failure_preserves_retry_state_without_busy_polling() {
        let mut app = app();
        app.auth_state = AuthUiState::Refreshing;
        let (tx, rx) = mpsc::channel();
        app.auth_rx = Some(rx);
        tx.send(Err(RefreshError {
            message: "Temporary Discord failure".into(),
            retryable: true,
        }))
        .unwrap();
        app.poll_auth();
        assert!(matches!(app.auth_state, AuthUiState::Retrying));
        assert!(!app.auth_state.is_authorized());
        assert!(app.auth_rx.is_none());
        let delay = app.next_repaint_after();
        assert!(delay >= Duration::from_secs(59) && delay <= Duration::from_secs(60));
        let (title, detail, button, enabled) = login_copy(&app.auth_state);
        assert_eq!(title, "Reconnecting to Discord");
        assert!(detail.contains("sign-in is saved"));
        assert_eq!(button, "Retry now");
        assert!(enabled);
    }

    #[test]
    fn a_confirmed_authentication_rejection_requires_login_instead_of_retrying_forever() {
        let mut app = app();
        let (tx, rx) = mpsc::channel();
        app.auth_rx = Some(rx);
        tx.send(Err(RefreshError::rejected(
            "Discord login was revoked".into(),
        )))
        .unwrap();
        app.poll_auth();
        assert!(matches!(app.auth_state, AuthUiState::Denied(_)));
        assert!(!app.auth_state.is_authorized());
        assert!(login_copy(&app.auth_state).1.contains("revoked"));
    }

    #[test]
    fn restoring_saved_credentials_does_not_ask_for_a_browser_prompt() {
        let copy = login_copy(&AuthUiState::Refreshing);
        assert_eq!(copy.0, "Checking Discord");
        assert!(!copy.1.contains("browser"));
        assert!(!copy.3);
    }
}
