use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    time::{Duration, Instant},
};

use eframe::egui;
use reqwest::Method;
use serde::{Deserialize, Serialize};

use crate::{
    discord_auth::{self, AuthorizedUser},
    presence,
};

const BATTLENET_AUTHORIZE: &str = "https://oauth.battle.net/authorize?";
const LINK_TIMEOUT: Duration = Duration::from_secs(180);
const LINK_POLL_INTERVAL: Duration = Duration::from_millis(750);
const LINK_CANCELLED: &str = "Battle.net sign-in was cancelled.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RaidRole {
    Dps,
    Healer,
    Tank,
}

impl RaidRole {
    pub fn label(self) -> &'static str {
        match self {
            Self::Dps => "DPS",
            Self::Healer => "Healer",
            Self::Tank => "Tank",
        }
    }
    fn bytes(self) -> &'static [u8] {
        match self {
            Self::Dps => include_bytes!("assets/roles/dps.png"),
            Self::Healer => include_bytes!("assets/roles/healer.png"),
            Self::Tank => include_bytes!("assets/roles/tank.png"),
        }
    }
}

pub fn role_order(role: Option<RaidRole>) -> u8 {
    match role {
        Some(RaidRole::Tank) => 0,
        Some(RaidRole::Healer) => 1,
        Some(RaidRole::Dps) => 2,
        None => 3,
    }
}

pub(crate) fn role_texture(ctx: &egui::Context, role: RaidRole) -> egui::TextureHandle {
    let id = egui::Id::new(("wow-role-texture", role.label()));
    if let Some(texture) = ctx.data(|data| data.get_temp::<egui::TextureHandle>(id)) {
        return texture;
    }
    let image = image::load_from_memory(role.bytes())
        .expect("bundled WoW role icon")
        .to_rgba8();
    let color = egui::ColorImage::from_rgba_unmultiplied(
        [image.width() as usize, image.height() as usize],
        image.as_raw(),
    );
    let texture = ctx.load_texture(role.label(), color, egui::TextureOptions::LINEAR);
    ctx.data_mut(|data| data.insert_temp(id, texture.clone()));
    texture
}

fn role_control_height(ui: &egui::Ui) -> f32 {
    ui.spacing().interact_size.y.max(
        ui.text_style_height(&egui::TextStyle::Button)
            .max(ui.spacing().icon_width)
            .max(18.0)
            + 2.0 * ui.spacing().button_padding.y,
    )
}

pub fn role_icon(ui: &mut egui::Ui, role: Option<RaidRole>) {
    if let Some(role) = role {
        let (slot, response) = ui.allocate_exact_size(
            egui::vec2(18.0, ui.spacing().interact_size.y.max(18.0)),
            egui::Sense::hover(),
        );
        paint_role_icon(
            ui,
            Some(role),
            egui::Rect::from_center_size(slot.center(), egui::vec2(18.0, 18.0)),
        );
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Image, ui.is_enabled(), role.label())
        });
        response.on_hover_text(role.label());
    }
}

pub fn paint_role_icon(ui: &egui::Ui, role: Option<RaidRole>, rect: egui::Rect) {
    if let Some(role) = role.filter(|_| ui.is_rect_visible(rect)) {
        ui.painter().image(
            role_texture(ui.ctx(), role).id(),
            rect,
            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
            egui::Color32::WHITE,
        );
    }
}

pub fn role_picker(
    ui: &mut egui::Ui,
    id: impl std::hash::Hash,
    value: &mut Option<RaidRole>,
) -> bool {
    let before = *value;
    let height = role_control_height(ui);
    // ComboBox inherits its parent's layout for its padded contents. Allocate the
    // whole control first so a centered horizontal row cannot offset that padding.
    ui.allocate_ui_with_layout(
        egui::vec2(96.0, height),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            ui.spacing_mut().interact_size.y = height;
            egui::ComboBox::from_id_salt(id)
                .width(96.0)
                .selected_text(value.map(RaidRole::label).unwrap_or("No role"))
                .show_ui(ui, |ui| {
                    ui.spacing_mut().interact_size.y = height;
                    let size = egui::vec2(ui.available_width(), height);
                    if ui
                        .add_sized(size, egui::Button::selectable(value.is_none(), "No role"))
                        .clicked()
                    {
                        *value = None;
                        ui.close();
                    }
                    for role in [RaidRole::Dps, RaidRole::Healer, RaidRole::Tank] {
                        let icon = egui::Image::new((
                            role_texture(ui.ctx(), role).id(),
                            egui::vec2(18.0, 18.0),
                        ));
                        if ui
                            .add_sized(
                                size,
                                egui::Button::selectable(
                                    *value == Some(role),
                                    (icon, role.label()),
                                ),
                            )
                            .clicked()
                        {
                            *value = Some(role);
                            ui.close();
                        }
                    }
                });
        },
    );
    before != *value
}

#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    pub custom_name: Option<String>,
    pub raid_role: Option<RaidRole>,
    /// The Battle.net account's characters, imported by signing in. The server
    /// pairs a broadcast with the reports that list one of them.
    #[serde(default)]
    pub battlenet: Option<BattlenetLink>,
    #[serde(default)]
    pub available: bool,
    /// The server has a Battle.net client to sign in with.
    #[serde(default)]
    pub battlenet_available: bool,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BattlenetLink {
    pub battletag: String,
    pub synced_at: String,
    #[serde(default)]
    pub characters: Vec<BattlenetCharacter>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BattlenetCharacter {
    pub name: String,
    pub realm: String,
    pub region: String,
    #[serde(default)]
    pub level: u32,
    #[serde(default)]
    pub class: Option<String>,
}

impl BattlenetCharacter {
    fn summary(&self) -> String {
        let class = self.class.as_deref().unwrap_or("");
        format!(
            "{} · {} ({}) · {} {}",
            self.name,
            self.realm,
            self.region.to_uppercase(),
            self.level,
            class
        )
        .trim_end()
        .to_owned()
    }
}

enum Operation {
    Load,
    Save(String, Option<RaidRole>),
    Role(String, Option<RaidRole>),
    /// Sign in with Battle.net in the browser and wait for the server to
    /// import the account's characters. Signing in again replaces the list.
    Link(Arc<AtomicBool>),
    Unlink,
}

struct Completed {
    target: String,
    saved: bool,
    result: Result<Profile, String>,
}

// Profiles are server-authoritative and stay only in memory on this device.
// Background requests wake egui exactly once when they finish.
#[derive(Default)]
pub struct ProfileUi {
    user_id: String,
    value: Option<Profile>,
    name: String,
    role: Option<RaidRole>,
    pending: Option<mpsc::Receiver<Completed>>,
    pending_role: Option<(String, Option<RaidRole>)>,
    saving: bool,
    link_cancel: Option<Arc<AtomicBool>>,
    queued_roles: VecDeque<(String, Option<RaidRole>)>,
    completed_role: Option<(String, Option<RaidRole>)>,
    last_fetch: Option<Instant>,
}

impl ProfileUi {
    pub fn busy(&self) -> bool {
        self.pending.is_some()
    }

    pub fn tick(
        &mut self,
        ctx: &egui::Context,
        user: Option<&AuthorizedUser>,
        visible: bool,
    ) -> bool {
        let id = user.map(|user| user.user_id.as_str()).unwrap_or("");
        if id != self.user_id {
            *self = Self {
                user_id: id.to_owned(),
                ..Self::default()
            };
        }
        let mut changed = false;
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(completed) => {
                    self.pending = None;
                    self.saving = false;
                    self.link_cancel = None;
                    let role_only = self.pending_role.take().is_some();
                    match completed.result {
                        Ok(profile) => {
                            changed = completed.saved && !role_only;
                            if role_only {
                                self.completed_role =
                                    Some((completed.target.clone(), profile.raid_role));
                            }
                            if completed.target == self.user_id {
                                if (completed.saved && !role_only) || !self.dirty() {
                                    self.name = profile.custom_name.clone().unwrap_or_default();
                                    self.role = profile.raid_role;
                                } else if role_only {
                                    self.role = profile.raid_role;
                                }
                                self.value = Some(profile);
                            }
                        }
                        // Keep the confirmed value and unsaved draft on failure.
                        // The form remains available for another attempt without banners.
                        Err(_) => {}
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.pending = None;
                    self.saving = false;
                    self.pending_role = None;
                    self.link_cancel = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if !id.is_empty() && self.pending.is_none() {
            if let Some((id, role)) = self.queued_roles.pop_front() {
                self.start(ctx, Operation::Role(id, role));
            }
        }
        if !id.is_empty()
            && visible
            && presence::configured()
            && self.pending.is_none()
            && self
                .last_fetch
                .is_none_or(|last| last.elapsed() >= Duration::from_secs(60))
        {
            self.start(ctx, Operation::Load);
        }
        changed
    }

    pub fn repaint_after(&self, visible: bool) -> Duration {
        if !visible || self.user_id.is_empty() || self.pending.is_some() || !presence::configured()
        {
            Duration::from_secs(60)
        } else {
            self.last_fetch
                .map(|last| Duration::from_secs(60).saturating_sub(last.elapsed()))
                .unwrap_or_default()
        }
    }

    pub fn draw(&mut self, ui: &mut egui::Ui, discord_name: &str) {
        ui.label(egui::RichText::new("Your profile").strong());
        let Some(value) = self.value.as_ref() else {
            ui.label(egui::RichText::new("Loading your profile…").small().weak());
            return;
        };
        if !value.available {
            ui.label(
                egui::RichText::new("Profile settings aren't available yet.")
                    .small()
                    .weak(),
            );
            return;
        }
        // A background read must not disable a confirmed profile or interrupt a draft.
        let enabled = !self.saving;
        let mut save = false;
        ui.add_enabled_ui(enabled, |ui| {
            // Size the row before placing labels and icons, so later padded
            // controls cannot move its center after those widgets are painted.
            ui.spacing_mut().interact_size.y = role_control_height(ui);
            ui.horizontal(|ui| {
                ui.label("Name");
                let edit = egui::TextEdit::singleline(&mut self.name)
                    .hint_text(discord_name)
                    .char_limit(64)
                    .desired_width(190.0);
                let name = ui.add(crate::stream_widgets::field(ui, edit));
                save |= name.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            });
            ui.horizontal(|ui| {
                ui.label("Raid role");
                role_icon(ui, self.role);
                role_picker(ui, "own-raid-role", &mut self.role);
                save |= ui
                    .add_enabled(
                        self.dirty() && !self.busy(),
                        egui::Button::new("Save profile"),
                    )
                    .clicked();
            });
        });
        if enabled && !self.busy() && self.dirty() && save {
            self.start(ui.ctx(), Operation::Save(self.name.clone(), self.role));
        }
        ui.label(egui::RichText::new("Leave the name empty to use your Discord name.").small());
        self.draw_battlenet(ui);
    }

    /// The Battle.net row: sign in to import the account's characters, or the
    /// linked BattleTag with its characters, a resync and an unlink.
    fn draw_battlenet(&mut self, ui: &mut egui::Ui) {
        let Some(value) = self.value.as_ref() else {
            return;
        };
        if !value.battlenet_available && value.battlenet.is_none() {
            ui.label(
                egui::RichText::new("Battle.net sign-in isn't available yet.")
                    .small()
                    .weak(),
            );
            return;
        }
        ui.add_space(6.0);
        if let Some(cancel) = &self.link_cancel {
            crate::stream_widgets::row(ui, |ui| {
                // The worker wakes egui when the sign-in ends, so the wait
                // needs no animation and no frames of its own.
                let size = ui.spacing().interact_size.y;
                crate::ui::busy_indicator(ui, size, crate::ui::info_accent());
                ui.label("Waiting for Battle.net in your browser…");
                if ui.button("Cancel").clicked() {
                    cancel.store(true, Ordering::Relaxed);
                }
            });
            return;
        }
        let busy = self.busy();
        // Clicks start their work once the profile is no longer borrowed.
        let mut sign_in = false;
        let mut unlink = false;
        match &value.battlenet {
            Some(link) => {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Battle.net").strong());
                    ui.label(&link.battletag);
                    ui.label(
                        egui::RichText::new(format!(
                            "{} characters, synced {}",
                            link.characters.len(),
                            link.synced_at.get(..10).unwrap_or(&link.synced_at)
                        ))
                        .small()
                        .weak(),
                    );
                });
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!busy, egui::Button::new("Sync again"))
                        .on_hover_text("Import the account's characters again after a rename, transfer or new character.")
                        .clicked()
                    {
                        sign_in = true;
                    }
                    if ui.add_enabled(!busy, egui::Button::new("Unlink")).clicked() {
                        unlink = true;
                    }
                });
                egui::CollapsingHeader::new(egui::RichText::new("Characters").small())
                    .id_salt("battlenet-characters")
                    .show(ui, |ui| {
                        for character in &link.characters {
                            ui.label(egui::RichText::new(character.summary()).small());
                        }
                    });
            }
            None => {
                if ui
                    .add_enabled(!busy, egui::Button::new("Sign in with Battle.net"))
                    .clicked()
                {
                    sign_in = true;
                }
                ui.label(
                    egui::RichText::new(
                        "Imports the characters on your Battle.net account, so your \
                         streams pair with the logs you raided in. Or list names by hand.",
                    )
                    .small(),
                );
            }
        }
        if sign_in {
            self.start_link(ui.ctx());
        }
        if unlink {
            self.start(ui.ctx(), Operation::Unlink);
        }
    }

    fn start_link(&mut self, ctx: &egui::Context) {
        if self.busy() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.link_cancel = Some(cancel.clone());
        self.start(ctx, Operation::Link(cancel));
    }

    pub fn set_member_role(&mut self, ctx: &egui::Context, id: String, role: Option<RaidRole>) {
        if !self.busy() {
            self.start(ctx, Operation::Role(id, role));
        } else if let Some(queued) = self.queued_roles.iter_mut().find(|queued| queued.0 == id) {
            queued.1 = role;
        } else if self.queued_roles.len() < 32 {
            self.queued_roles.push_back((id, role));
        }
    }

    pub fn role_for_member(&self, id: &str, confirmed: Option<RaidRole>) -> Option<RaidRole> {
        self.queued_roles
            .iter()
            .find(|queued| queued.0 == id)
            .or_else(|| self.pending_role.as_ref().filter(|pending| pending.0 == id))
            .map_or(confirmed, |pending| pending.1)
    }

    pub fn take_role_change(&mut self) -> Option<(String, Option<RaidRole>)> {
        self.completed_role.take()
    }

    fn dirty(&self) -> bool {
        self.value.as_ref().is_some_and(|value| {
            self.name != value.custom_name.as_deref().unwrap_or("") || self.role != value.raid_role
        })
    }

    fn start(&mut self, ctx: &egui::Context, operation: Operation) {
        if self.pending.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        // Wakes the window when the worker answers, and when it ends without
        // an answer: nothing else redraws while a wait shows.
        let tx = crate::guild_ui::Answer::new(tx, ctx);
        let own_id = self.user_id.clone();
        self.last_fetch = Some(Instant::now());
        self.saving = !matches!(operation, Operation::Load);
        self.pending_role = match &operation {
            Operation::Role(id, role) => Some((id.clone(), *role)),
            _ => None,
        };
        self.pending = Some(rx);
        crate::guild::spawn(move || {
            let expected_user = own_id.clone();
            let (target, method, path, body, saved) = match operation {
                Operation::Link(cancel) => {
                    let result = discord_auth::current_or_refreshed_access_token()
                        .and_then(|token| {
                            token.ok_or_else(|| "Sign in again to link Battle.net.".to_string())
                        })
                        .and_then(|token| link_battlenet(&token, &expected_user, &cancel));
                    tx.send(Completed {
                        target: own_id,
                        saved: true,
                        result,
                    });
                    return;
                }
                Operation::Unlink => (
                    own_id,
                    Method::DELETE,
                    "/v1/profile/me/battlenet".to_owned(),
                    None,
                    true,
                ),
                Operation::Load => (
                    own_id,
                    Method::GET,
                    "/v1/profile/me".to_owned(),
                    None,
                    false,
                ),
                // Characters come from the Battle.net sign-in only; a save clears
                // any list typed by hand in an earlier version.
                Operation::Save(name, role) => (
                    own_id,
                    Method::PUT,
                    "/v1/profile/me".to_owned(),
                    Some(serde_json::json!({
                        "customName": name, "raidRole": role, "characters": [],
                    })),
                    true,
                ),
                Operation::Role(id, role) => (
                    id.clone(),
                    Method::PUT,
                    format!("/v1/profiles/{id}/role"),
                    Some(serde_json::json!({"raidRole": role})),
                    true,
                ),
            };
            let result = discord_auth::current_or_refreshed_access_token()
                .and_then(|token| {
                    token.ok_or_else(|| "Sign in again to update your profile.".to_string())
                })
                .and_then(|token| {
                    presence::profile_request(method, &path, &token, &expected_user, body.as_ref())
                });
            tx.send(Completed {
                target,
                saved,
                result,
            });
        });
    }
}

/// Register a state, open Battle.net consent in the browser, and poll until
/// the server has imported the account's characters.
fn link_battlenet(
    token: &crate::guild::Access,
    expected_user: &str,
    cancel: &AtomicBool,
) -> Result<Profile, String> {
    let state = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let (status, body) = presence::profile_call(
        Method::POST,
        "/v1/profile/me/battlenet",
        token,
        expected_user,
        Some(&serde_json::json!({ "state": state })),
    )?;
    if !status.is_success() {
        return Err(presence::profile_error(
            "Battle.net sign-in failed",
            status,
            &body,
        ));
    }
    let url = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|value| value.get("url")?.as_str().map(str::to_owned))
        .filter(|url| authorize_url(url, &state))
        .ok_or("Battle.net sign-in failed: invalid server response.")?;
    crate::browser::open(&url)?;
    let deadline = Instant::now() + LINK_TIMEOUT;
    while Instant::now() < deadline {
        std::thread::sleep(LINK_POLL_INTERVAL);
        if cancel.load(Ordering::Relaxed) {
            return Err(LINK_CANCELLED.into());
        }
        let (status, body) = presence::profile_call(
            Method::GET,
            &format!("/v1/profile/me/battlenet?state={state}"),
            token,
            expected_user,
            None,
        )?;
        if status == reqwest::StatusCode::ACCEPTED {
            continue;
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(LINK_CANCELLED.into());
        }
        if !status.is_success() {
            return Err(presence::profile_error(
                "Battle.net sign-in failed",
                status,
                &body,
            ));
        }
        return serde_json::from_slice(&body)
            .map_err(|_| "Profile service returned invalid settings.".to_string());
    }
    Err("Battle.net sign-in timed out. Try again.".into())
}

/// Only Battle.net's own consent page, carrying our state, is opened.
fn authorize_url(url: &str, state: &str) -> bool {
    url.strip_prefix(BATTLENET_AUTHORIZE)
        .and_then(|query| url::Url::parse(url).ok().map(|parsed| (query, parsed)))
        .is_some_and(|(query, parsed)| {
            parsed.host_str() == Some("oauth.battle.net")
                && query.len() <= 2048
                && parsed
                    .query_pairs()
                    .any(|(key, value)| key == "state" && value == state)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_battlenet_consent_pages_with_our_state_are_opened() {
        let state = "a".repeat(64);
        assert!(authorize_url(
            &format!("https://oauth.battle.net/authorize?client_id=x&response_type=code&state={state}&scope=openid+wow.profile"),
            &state
        ));
        for url in [
            format!(
                "https://oauth.battle.net/authorize?state={}",
                "b".repeat(64)
            ),
            format!("https://oauth.battle.net.evil.test/authorize?state={state}"),
            format!("http://oauth.battle.net/authorize?state={state}"),
            format!("https://oauth.battle.net/authorize/../x?state={state}"),
            "https://oauth.battle.net/authorize".to_owned(),
        ] {
            assert!(!authorize_url(&url, &state), "{url}");
        }
    }

    #[test]
    fn a_synced_link_decodes_and_summarises_characters() {
        let profile: Profile = serde_json::from_value(serde_json::json!({
            "customName": null, "raidRole": null, "characters": [], "available": true,
            "battlenetAvailable": true,
            "battlenet": { "battletag": "Humi#2345", "syncedAt": "2026-10-30T11:00:00.000Z",
                "characters": [{ "name": "Humisenx", "realm": "Tarren Mill", "realmSlug": "tarren-mill",
                    "region": "eu", "level": 80, "class": "Paladin" },
                    { "name": "Humialt", "realm": "Silvermoon", "region": "eu", "level": 70 }] }
        }))
        .unwrap();
        let link = profile.battlenet.as_ref().unwrap();
        assert_eq!(link.battletag, "Humi#2345");
        assert_eq!(
            link.characters[0].summary(),
            "Humisenx · Tarren Mill (EU) · 80 Paladin"
        );
        assert_eq!(
            link.characters[1].summary(),
            "Humialt · Silvermoon (EU) · 70"
        );
        assert!(profile.battlenet_available);
        let legacy: Profile = serde_json::from_value(serde_json::json!({
            "customName": null, "raidRole": null, "characters": ["Typed"], "available": true
        }))
        .unwrap();
        assert!(legacy.battlenet.is_none() && !legacy.battlenet_available);
    }

    #[test]
    fn cancelling_a_link_clears_the_waiting_state_when_the_worker_reports() {
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut profile = ProfileUi {
            user_id: "123".into(),
            pending: Some(rx),
            saving: true,
            link_cancel: Some(cancel.clone()),
            last_fetch: Some(Instant::now()),
            ..ProfileUi::default()
        };
        assert!(profile.busy());
        tx.send(Completed {
            target: "123".into(),
            saved: true,
            result: Err(LINK_CANCELLED.into()),
        })
        .unwrap();
        assert!(!profile.tick(&egui::Context::default(), Some(&user()), true));
        assert!(profile.link_cancel.is_none() && !profile.busy() && !profile.saving);
    }

    #[test]
    fn waiting_for_battlenet_asks_for_no_frames_of_its_own() {
        let ctx = egui::Context::default();
        let (_tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut profile = ProfileUi {
            user_id: "123".into(),
            value: Some(Profile {
                available: true,
                battlenet_available: true,
                ..Profile::default()
            }),
            pending: Some(rx),
            saving: true,
            link_cancel: Some(cancel.clone()),
            last_fetch: Some(Instant::now()),
            ..ProfileUi::default()
        };
        let mut delay = Duration::ZERO;
        let mut waiting = false;
        for _ in 0..5 {
            let output = ctx.run_ui(egui::RawInput::default(), |ui| {
                profile.draw_battlenet(ui);
            });
            delay = output.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
            waiting = output.shapes.iter().any(|shape| match &shape.shape {
                egui::epaint::Shape::Text(text) => {
                    text.galley.text() == "Waiting for Battle.net in your browser…"
                }
                _ => false,
            });
        }
        // The worker's own wake-up ends the wait; until then the row is still.
        assert!(waiting);
        assert_eq!(delay, Duration::MAX);
        assert!(profile.link_cancel.is_some() && !cancel.load(Ordering::Relaxed));
    }

    fn user() -> AuthorizedUser {
        AuthorizedUser {
            user_id: "123".into(),
            display_name: "Discord Name".into(),
            username: "user".into(),
            guild_name: "Advance".into(),
            role_label: "Raider".into(),
            expires_at_unix: u64::MAX,
            created_at_unix: u64::MAX,
            guild_id: crate::guild::ADVANCE.into(),
            guilds: Vec::new(),
        }
    }

    #[test]
    fn initial_profile_populates_the_form_and_refresh_preserves_unsaved_edits() {
        let (tx, rx) = mpsc::channel();
        let loaded = Profile {
            custom_name: Some("Raid Name".into()),
            raid_role: Some(RaidRole::Healer),
            available: true,
            ..Default::default()
        };
        tx.send(Completed {
            target: "123".into(),
            saved: false,
            result: Ok(loaded.clone()),
        })
        .unwrap();
        let mut profile = ProfileUi {
            user_id: "123".into(),
            pending: Some(rx),
            last_fetch: Some(Instant::now()),
            ..ProfileUi::default()
        };
        let ctx = egui::Context::default();
        assert!(!profile.tick(&ctx, Some(&user()), false));
        assert_eq!(profile.name, "Raid Name");
        assert_eq!(profile.role, Some(RaidRole::Healer));
        assert!(!profile.dirty());
        profile.name = "Unsaved Name".into();
        let (tx, rx) = mpsc::channel();
        profile.pending = Some(rx);
        tx.send(Completed {
            target: "123".into(),
            saved: false,
            result: Ok(Profile {
                raid_role: Some(RaidRole::Tank),
                ..loaded
            }),
        })
        .unwrap();
        profile.tick(&ctx, Some(&user()), false);
        assert_eq!(profile.name, "Unsaved Name");
        assert!(profile.dirty());
        profile.tick(&ctx, None, false);
        assert!(profile.name.is_empty());
        assert!(profile.value.is_none());
    }

    #[test]
    fn embedded_roles_decode_and_wire_values_are_stable() {
        for (role, expected) in [
            (RaidRole::Dps, "dps"),
            (RaidRole::Healer, "healer"),
            (RaidRole::Tank, "tank"),
        ] {
            assert_eq!(serde_json::to_value(role).unwrap(), expected);
            assert_eq!(image::load_from_memory(role.bytes()).unwrap().width(), 64);
        }
        assert!(serde_json::from_str::<RaidRole>("\"officer\"").is_err());
    }

    #[test]
    fn confirmed_role_save_updates_only_its_member_without_a_full_refresh() {
        let (tx, rx) = mpsc::channel();
        let mut profile = ProfileUi {
            user_id: "123".into(),
            pending: Some(rx),
            pending_role: Some(("456".into(), Some(RaidRole::Tank))),
            last_fetch: Some(Instant::now()),
            ..Default::default()
        };
        assert_eq!(
            profile.role_for_member("456", Some(RaidRole::Dps)),
            Some(RaidRole::Tank)
        );
        assert_eq!(
            profile.role_for_member("789", Some(RaidRole::Healer)),
            Some(RaidRole::Healer)
        );
        tx.send(Completed {
            target: "456".into(),
            saved: true,
            result: Ok(Profile {
                raid_role: Some(RaidRole::Tank),
                available: true,
                ..Default::default()
            }),
        })
        .unwrap();
        assert!(!profile.tick(&egui::Context::default(), Some(&user()), false));
        assert_eq!(
            profile.take_role_change(),
            Some(("456".into(), Some(RaidRole::Tank)))
        );
        assert!(profile.take_role_change().is_none());
        assert!(!profile.busy());
    }

    #[test]
    fn rapid_role_choices_are_coalesced_bounded_and_cleared_on_account_change() {
        let (_tx, rx) = mpsc::channel();
        let mut profile = ProfileUi {
            user_id: "123".into(),
            pending: Some(rx),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        for id in 1000..1100 {
            profile.set_member_role(&ctx, id.to_string(), Some(RaidRole::Tank));
        }
        assert_eq!(profile.queued_roles.len(), 32);
        profile.set_member_role(&ctx, "1000".into(), Some(RaidRole::Healer));
        assert_eq!(profile.queued_roles.len(), 32);
        assert_eq!(
            profile.role_for_member("1000", None),
            Some(RaidRole::Healer)
        );
        profile.tick(&ctx, None, false);
        assert!(profile.queued_roles.is_empty() && profile.pending.is_none());
        assert!(profile.role_for_member("1000", None).is_none());
    }

    #[test]
    fn a_failed_profile_fetch_keeps_the_retry_interval() {
        let (tx, rx) = mpsc::channel();
        tx.send(Completed {
            target: "123".into(),
            saved: false,
            result: Err("offline".into()),
        })
        .unwrap();
        let mut profile = ProfileUi {
            user_id: "123".into(),
            pending: Some(rx),
            last_fetch: Some(Instant::now()),
            ..ProfileUi::default()
        };
        assert!(!profile.tick(&egui::Context::default(), Some(&user()), true));
        assert!(!profile.busy());
        assert!(profile.repaint_after(true) > Duration::from_secs(59));
    }
}
