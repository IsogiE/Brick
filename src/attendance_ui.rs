use std::{
    sync::mpsc,
    time::{Duration, Instant},
};

use eframe::egui::{self, Color32, RichText, Stroke};
use serde::{Deserialize, Serialize};
use time::{Date, Month, Weekday};

use crate::{
    discord_auth,
    guild_ui::{
        append, bar_button, clipped, control_row, get, line_color, single, text_at, Answer,
        CONTROL_HEIGHT,
    },
    presence::{self, Roster, RosterMember},
    profile::RaidRole,
    ui::{
        busy_indicator, hover_text_with, info_accent, muted_text, panel_background, panel_frame,
        primary_text, roster_notice, secondary_text,
    },
};

const MAX_VIEW_BYTES: u64 = 1024 * 1024;
const REFRESH_SECS: u64 = 60;
// The grid shows every day from this week's Wednesday reset, twelve weeks out.
const WEEKS: i64 = 12;
const SAVE_DELAY: Duration = Duration::from_millis(1200);
const MAX_ABSENCES: usize = 40;
const MAX_NOTE: usize = 60;

pub(crate) const NAME_WIDTH: f32 = 176.0;
const DAY_WIDTH: f32 = 40.0;
const HEADER_HEIGHT: f32 = 54.0;
const SUMMARY_HEIGHT: f32 = 30.0;
const PINNED_HEIGHT: f32 = HEADER_HEIGHT + SUMMARY_HEIGHT;
pub(crate) const GROUP_HEIGHT: f32 = 30.0;
pub(crate) const ROW_HEIGHT: f32 = 34.0;
const KIND_WIDTH: f32 = 84.0;
const DATE_WIDTH: f32 = 128.0;

pub(crate) const OUT_FILL: Color32 = Color32::from_rgb(29, 48, 62);
pub(crate) const OUT_TEXT: Color32 = Color32::from_rgb(124, 186, 236);
pub(crate) const LATE_FILL: Color32 = Color32::from_rgb(58, 46, 26);
pub(crate) const LATE_TEXT: Color32 = Color32::from_rgb(236, 178, 80);
pub(crate) const OWN_ROW: Color32 = Color32::from_rgb(33, 37, 44);
const RAID_NIGHT: Color32 = Color32::from_rgba_premultiplied(5, 6, 7, 7);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Out,
    Late,
}

impl Kind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Out => "Out",
            Self::Late => "Late",
        }
    }

    fn fill(self) -> Color32 {
        match self {
            Self::Out => OUT_FILL,
            Self::Late => LATE_FILL,
        }
    }

    fn text(self) -> Color32 {
        match self {
            Self::Out => OUT_TEXT,
            Self::Late => LATE_TEXT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct Absence {
    pub kind: Kind,
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub note: String,
}

impl Absence {
    fn covers(&self, day: &str) -> bool {
        self.from.as_str() <= day && day <= self.to.as_str()
    }

    pub(crate) fn cell(&self) -> String {
        let note = self.note.trim();
        if note.is_empty() {
            self.kind.label().to_owned()
        } else {
            format!("{} · {note}", self.kind.label())
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttendanceView {
    #[serde(default)]
    pub available: bool,
    #[serde(default)]
    pub raid_days: Vec<String>,
    /// The nights officers planned, as dates; older servers send only raid_days.
    #[serde(default)]
    pub raid_nights: Option<Vec<String>>,
    #[serde(default)]
    pub members: Vec<MemberAbsences>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemberAbsences {
    pub user_id: String,
    #[serde(default)]
    pub absences: Vec<Absence>,
}

impl AttendanceView {
    /// The plain search that `Loaded::absences` answers from its lookup.
    #[cfg(test)]
    fn absences(&self, user_id: &str) -> &[Absence] {
        self.members
            .iter()
            .find(|member| member.user_id == user_id)
            .map_or(&[][..], |member| member.absences.as_slice())
    }
}

/// The server's view with a lookup by member. The view is private to this
/// module and changes only in `new` and `set_member`, which both rebuild the
/// lookup and take a new revision, so neither can fall behind the view.
mod loaded {
    use std::{
        collections::HashMap,
        sync::atomic::{AtomicU64, Ordering},
    };

    use super::{Absence, AttendanceView, MemberAbsences};

    static NEXT_REVISION: AtomicU64 = AtomicU64::new(1);

    pub(super) struct Loaded {
        view: AttendanceView,
        index: HashMap<String, usize>,
        revision: u64,
    }

    impl Loaded {
        pub(super) fn new(view: AttendanceView) -> Self {
            let mut loaded = Self {
                view,
                index: HashMap::new(),
                revision: 0,
            };
            loaded.changed();
            loaded
        }

        pub(super) fn view(&self) -> &AttendanceView {
            &self.view
        }

        /// A number no other view, and no earlier state of this one, has had.
        pub(super) fn revision(&self) -> u64 {
            self.revision
        }

        pub(super) fn absences(&self, user_id: &str) -> &[Absence] {
            self.index
                .get(user_id)
                .and_then(|index| self.view.members.get(*index))
                .map_or(&[][..], |member| member.absences.as_slice())
        }

        /// Replaces one member's absences with what the server saved.
        pub(super) fn set_member(&mut self, user_id: &str, absences: Vec<Absence>) {
            self.view.members.retain(|member| member.user_id != user_id);
            if !absences.is_empty() {
                self.view.members.push(MemberAbsences {
                    user_id: user_id.to_owned(),
                    absences,
                });
            }
            self.changed();
        }

        fn changed(&mut self) {
            self.index.clear();
            for (index, member) in self.view.members.iter().enumerate() {
                // The first entry wins, as it does in a search from the front.
                self.index.entry(member.user_id.clone()).or_insert(index);
            }
            self.revision = NEXT_REVISION.fetch_add(1, Ordering::Relaxed);
        }
    }
}
use loaded::Loaded;

/// What the grid derives from the day, the view, your own edits and the
/// roster. It holds everything it was built from and is rebuilt whenever any
/// of that differs, so it never shows older data than the frame it is drawn in.
struct Grid {
    today: Date,
    revision: u64,
    own_id: String,
    mine: Vec<Absence>,
    members: Vec<String>,
    days: Vec<Date>,
    keys: Vec<String>,
    raid: Vec<bool>,
    totals: Vec<(usize, usize)>,
}

impl Grid {
    fn build(
        today: Date,
        loaded: &Loaded,
        own_id: &str,
        mine: &[Absence],
        members: &[&RosterMember],
    ) -> Self {
        let view = loaded.view();
        let days = grid_days(today);
        let keys: Vec<String> = days.iter().copied().map(format_date).collect();
        let raid: Vec<bool> = days
            .iter()
            .zip(&keys)
            .map(|(day, key)| match &view.raid_nights {
                Some(nights) => nights.contains(key),
                None => is_raid_night(&view.raid_days, *day),
            })
            .collect();
        // Most members have no absences; they add nothing to any day.
        let absent: Vec<&[Absence]> = members
            .iter()
            .map(|member| {
                if member.user_id == own_id {
                    mine
                } else {
                    loaded.absences(&member.user_id)
                }
            })
            .filter(|absences| !absences.is_empty())
            .collect();
        let totals: Vec<(usize, usize)> = keys
            .iter()
            .map(|key| {
                absent.iter().fold((0, 0), |(out, late), absences| {
                    match first_absence(absences, key).map(|absence| absence.kind) {
                        Some(Kind::Out) => (out + 1, late),
                        Some(Kind::Late) => (out, late + 1),
                        None => (out, late),
                    }
                })
            })
            .collect();
        Self {
            today,
            revision: loaded.revision(),
            own_id: own_id.to_owned(),
            mine: mine.to_vec(),
            members: members
                .iter()
                .map(|member| member.user_id.clone())
                .collect(),
            days,
            keys,
            raid,
            totals,
        }
    }

    /// True while everything `build` read is what it was.
    fn current(
        &self,
        today: Date,
        loaded: &Loaded,
        own_id: &str,
        mine: &[Absence],
        members: &[&RosterMember],
    ) -> bool {
        self.today == today
            && self.revision == loaded.revision()
            && self.own_id == own_id
            && self.mine == mine
            && self.members.len() == members.len()
            && self
                .members
                .iter()
                .zip(members)
                .all(|(id, member)| *id == member.user_id)
    }
}

type Reply<T> = mpsc::Receiver<Result<T, String>>;

#[derive(Default)]
pub struct AttendanceUi {
    view: Option<Loaded>,
    grid: Option<Grid>,
    view_error: Option<String>,
    view_rx: Option<Reply<AttendanceView>>,
    last_fetch: Option<Instant>,
    mine: Vec<Absence>,
    seeded: bool,
    own_id: String,
    dirty_at: Option<Instant>,
    save_rx: Option<Reply<Vec<Absence>>>,
    save_error: Option<String>,
}

impl AttendanceUi {
    #[cfg(test)]
    pub(crate) fn with_absences(view: AttendanceView, own_id: &str, mine: Vec<Absence>) -> Self {
        Self {
            view: Some(Loaded::new(view)),
            own_id: own_id.to_owned(),
            mine,
            ..Self::default()
        }
    }

    /// One member's out and late dates; your own come from your edits.
    pub(crate) fn absences_of(&self, user_id: &str) -> &[Absence] {
        if user_id == self.own_id {
            &self.mine
        } else {
            self.view
                .as_ref()
                .map_or(&[][..], |view| view.absences(user_id))
        }
    }

    pub fn refresh(&mut self, ctx: &egui::Context, force: bool) {
        if self.view_rx.is_some() || !presence::configured() {
            return;
        }
        if !force
            && self
                .last_fetch
                .is_some_and(|at| at.elapsed() < Duration::from_secs(REFRESH_SECS))
        {
            return;
        }
        // Your own list reloads only when nothing of yours is waiting to save.
        if force && self.dirty_at.is_none() && self.save_rx.is_none() {
            self.seeded = false;
        }
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        crate::guild::spawn(move || {
            let result = discord_auth::current_access_token()
                .and_then(|access_token| fetch_absences(&access_token));
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        self.view_rx = Some(rx);
        self.last_fetch = Some(Instant::now());
    }

    /// Runs every frame, so a change saves even after leaving the tab.
    pub fn poll(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.view_rx {
            match rx.try_recv() {
                Ok(Ok(view)) => {
                    self.view = Some(Loaded::new(view));
                    self.view_error = None;
                    self.view_rx = None;
                }
                Ok(Err(error)) => {
                    self.view_error = Some(friendly_problem(&error));
                    self.view_rx = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.view_error = Some("Attendance could not be loaded.".into());
                    self.view_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.save_rx {
            match rx.try_recv() {
                Ok(Ok(saved)) => {
                    if let Some(view) = self.view.as_mut() {
                        view.set_member(&self.own_id, saved);
                    }
                    self.save_error = None;
                    self.save_rx = None;
                }
                Ok(Err(error)) => {
                    self.save_error = Some(friendly_problem(&error));
                    self.save_rx = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.save_error = Some("Your absences could not be saved.".into());
                    self.save_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        let Some(changed) = self.dirty_at else {
            return;
        };
        if self.save_rx.is_some() {
            // The save in flight wakes egui when it ends; the next one starts
            // from that frame, so nothing has to poll for it.
            return;
        }
        let waited = changed.elapsed();
        if waited < SAVE_DELAY {
            ctx.request_repaint_after(
                SAVE_DELAY
                    .saturating_sub(waited)
                    .max(Duration::from_millis(100)),
            );
            return;
        }
        self.dirty_at = None;
        let (tx, rx) = mpsc::channel();
        let answer = Answer::new(tx, ctx);
        let own_id = self.own_id.clone();
        let absences = self.mine.clone();
        crate::guild::spawn(move || {
            let result = save_absences(&own_id, &absences);
            answer.send(result);
        });
        self.save_rx = Some(rx);
    }

    /// The Attendance tab once the roster has loaded. Returns true when the
    /// user asked for a refresh.
    pub fn draw(
        &mut self,
        ui: &mut egui::Ui,
        roster: &Roster,
        own_id: &str,
        notice: Option<&str>,
    ) -> bool {
        if self.own_id != own_id {
            self.own_id = own_id.to_owned();
            self.seeded = false;
        }
        if !self.seeded && self.dirty_at.is_none() && self.save_rx.is_none() {
            if let Some(view) = &self.view {
                self.mine = view.absences(own_id).to_vec();
                self.seeded = true;
            }
        }

        let mut refresh = false;
        control_row(ui, |ui| {
            ui.label(
                RichText::new("Attendance")
                    .size(18.0)
                    .strong()
                    .color(primary_text()),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if bar_button(ui, "Refresh").clicked() {
                    refresh = true;
                }
                if self.view_rx.is_some() || self.save_rx.is_some() {
                    busy_indicator(ui, 16.0, info_accent());
                }
            });
        });
        ui.add_space(10.0);

        let today = today();
        let max_height = ui.available_height().max(0.0);
        egui::ScrollArea::vertical()
            .id_salt("attendance")
            .auto_shrink([false, true])
            .max_height(max_height)
            .min_scrolled_height(0.0)
            .show(ui, |ui| {
                let width = (ui.available_width() - 18.0).max(300.0);
                ui.set_width(width);
                if let Some(notice) = notice {
                    roster_notice(ui, notice);
                    ui.add_space(12.0);
                }
                if let Some(error) = self.view_error.as_deref() {
                    roster_notice(ui, error);
                    ui.add_space(12.0);
                }
                let Some(loaded) = self.view.as_ref() else {
                    if self.view_rx.is_some() {
                        busy_indicator(ui, 20.0, info_accent());
                    }
                    return;
                };
                if !loaded.view().available {
                    roster_notice(ui, "Attendance is unavailable right now.");
                    return;
                }
                if draw_mine(ui, &mut self.mine, today) {
                    self.dirty_at = Some(Instant::now());
                    self.save_error = None;
                }
                if let Some(error) = self.save_error.as_deref() {
                    ui.add_space(8.0);
                    roster_notice(ui, error);
                }
                ui.add_space(14.0);
                let members: Vec<&RosterMember> =
                    roster.officers.iter().chain(&roster.raiders).collect();
                if !self
                    .grid
                    .as_ref()
                    .is_some_and(|grid| grid.current(today, loaded, own_id, &self.mine, &members))
                {
                    self.grid = Some(Grid::build(today, loaded, own_id, &self.mine, &members));
                }
                if let Some(grid) = &self.grid {
                    draw_grid(ui, grid, loaded, &members, own_id, &self.mine, today);
                }
            });
        refresh
    }
}

/// Your own out and late dates. Returns true when anything changed.
fn draw_mine(ui: &mut egui::Ui, mine: &mut Vec<Absence>, today: Date) -> bool {
    let mut changed = false;
    let mut remove = None;
    panel_frame()
        .inner_margin(egui::Margin::symmetric(16, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), CONTROL_HEIGHT),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.label(
                        RichText::new("Your absences")
                            .size(15.0)
                            .strong()
                            .color(primary_text()),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let full = mine.len() >= MAX_ABSENCES;
                        if ui
                            .add_enabled_ui(!full, |ui| bar_button(ui, "+ Add"))
                            .inner
                            .clicked()
                        {
                            let day = format_date(today);
                            mine.push(Absence {
                                kind: Kind::Out,
                                from: day.clone(),
                                to: day,
                                note: String::new(),
                            });
                            changed = true;
                        }
                    });
                },
            );
            if mine.is_empty() {
                ui.add_space(6.0);
                ui.label(RichText::new("None").color(muted_text()));
                return;
            }
            for (index, entry) in mine.iter_mut().enumerate() {
                ui.add_space(8.0);
                ui.push_id(index, |ui| {
                    let (edited, removed) = absence_row(ui, entry, today);
                    changed |= edited;
                    if removed {
                        remove = Some(index);
                    }
                });
            }
        });
    if let Some(index) = remove {
        mine.remove(index);
        changed = true;
    }
    changed
}

/// One editable absence: kind, from, to, note and remove. Returns (changed, removed).
fn absence_row(ui: &mut egui::Ui, entry: &mut Absence, today: Date) -> (bool, bool) {
    let mut changed = false;
    let mut removed = false;
    let width = ui.available_width();
    ui.allocate_ui_with_layout(
        egui::vec2(width, CONTROL_HEIGHT),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let kind = field_button(ui, entry.kind.label(), KIND_WIDTH, entry.kind.text());
            egui::Popup::menu(&kind).width(KIND_WIDTH).show(|ui| {
                for option in [Kind::Out, Kind::Late] {
                    if ui
                        .selectable_label(
                            entry.kind == option,
                            RichText::new(option.label()).color(option.text()),
                        )
                        .clicked()
                        && entry.kind != option
                    {
                        entry.kind = option;
                        changed = true;
                    }
                }
            });

            let from = parse_date(&entry.from).unwrap_or(today);
            if let Some(day) = date_field(ui, "from", from, None) {
                entry.from = format_date(day);
                if entry.to < entry.from {
                    entry.to = entry.from.clone();
                }
                changed = true;
            }
            ui.label(RichText::new("–").color(muted_text()));
            let to = parse_date(&entry.to).unwrap_or(from);
            if let Some(day) = date_field(ui, "to", to, Some(from)) {
                entry.to = format_date(day);
                changed = true;
            }

            let hint = match entry.kind {
                Kind::Out => "Note",
                Kind::Late => "From 19:45",
            };
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let close = ui.add(
                    egui::Button::new("")
                        .corner_radius(egui::CornerRadius::same(8))
                        .fill(Color32::from_rgb(38, 42, 50))
                        .min_size(egui::vec2(CONTROL_HEIGHT, CONTROL_HEIGHT)),
                );
                paint_cross(ui, close.rect.center(), secondary_text());
                if close.on_hover_text("Remove").clicked() {
                    removed = true;
                }
                // The note draws its own fill so it matches the buttons beside it.
                let (field, _) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width().max(80.0), CONTROL_HEIGHT),
                    egui::Sense::hover(),
                );
                ui.painter().rect_filled(
                    field,
                    egui::CornerRadius::same(8),
                    Color32::from_rgb(38, 42, 50),
                );
                let inner = field.shrink2(egui::vec2(12.0, 0.0));
                let note = ui
                    .scope_builder(egui::UiBuilder::new().max_rect(inner), |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut entry.note)
                                .char_limit(MAX_NOTE)
                                .hint_text(RichText::new(hint).color(muted_text()))
                                .text_color(primary_text())
                                .frame(egui::Frame::NONE)
                                .vertical_align(egui::Align::Center)
                                .margin(egui::Margin::ZERO)
                                .min_size(egui::vec2(inner.width(), CONTROL_HEIGHT))
                                .desired_width(inner.width()),
                        )
                    })
                    .inner;
                if note.changed() {
                    changed = true;
                }
            });
        },
    );
    (changed, removed)
}

pub(crate) fn field_button(
    ui: &mut egui::Ui,
    text: &str,
    width: f32,
    color: Color32,
) -> egui::Response {
    ui.add(
        egui::Button::new(RichText::new(text).strong().color(color))
            .corner_radius(egui::CornerRadius::same(8))
            .fill(Color32::from_rgb(38, 42, 50))
            .min_size(egui::vec2(width, CONTROL_HEIGHT)),
    )
}

pub(crate) fn paint_cross(ui: &egui::Ui, center: egui::Pos2, color: Color32) {
    let stroke = Stroke::new(1.6_f32, color);
    let r = 4.5;
    ui.painter().line_segment(
        [center - egui::vec2(r, r), center + egui::vec2(r, r)],
        stroke,
    );
    ui.painter().line_segment(
        [center + egui::vec2(-r, r), center + egui::vec2(r, -r)],
        stroke,
    );
}

/// A date button with a month calendar. Returns the picked day.
fn date_field(ui: &mut egui::Ui, id: &str, value: Date, min: Option<Date>) -> Option<Date> {
    let button = field_button(ui, &short_date(value), DATE_WIDTH, primary_text());
    calendar_popup(ui, &button, id, value, min)
}

/// A month calendar under `button`; returns the day picked.
pub(crate) fn calendar_popup(
    ui: &mut egui::Ui,
    button: &egui::Response,
    id: &str,
    value: Date,
    min: Option<Date>,
) -> Option<Date> {
    let month_id = ui.id().with(id).with("month");
    if button.clicked() {
        ui.data_mut(|data| data.insert_temp(month_id, first_of_month(value)));
    }
    let mut picked = None;
    egui::Popup::from_toggle_button_response(button)
        .id(ui.id().with(id).with("calendar"))
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            let shown = ui
                .data(|data| data.get_temp::<Date>(month_id))
                .unwrap_or_else(|| first_of_month(value));
            if let Some(month) = calendar(ui, shown, value, min) {
                match month {
                    Pick::Month(month) => {
                        ui.data_mut(|data| data.insert_temp(month_id, month));
                    }
                    Pick::Day(day) => {
                        picked = Some(day);
                        ui.close();
                    }
                }
            }
        });
    picked
}

enum Pick {
    Month(Date),
    Day(Date),
}

const DAY_SIZE: egui::Vec2 = egui::vec2(32.0, 28.0);

fn calendar(ui: &mut egui::Ui, month: Date, selected: Date, min: Option<Date>) -> Option<Pick> {
    let mut pick = None;
    let width = DAY_SIZE.x * 7.0;
    ui.set_width(width);
    ui.spacing_mut().item_spacing = egui::vec2(0.0, 2.0);
    let (bar, _) = ui.allocate_exact_size(egui::vec2(width, 30.0), egui::Sense::hover());
    let previous = ui.put(
        egui::Rect::from_min_size(bar.min, egui::vec2(30.0, 28.0)),
        egui::Button::new("").frame(false),
    );
    crate::guild_ui::arrow(ui, previous.rect.center(), -1.0);
    let next = ui.put(
        egui::Rect::from_min_size(
            bar.right_top() - egui::vec2(30.0, 0.0),
            egui::vec2(30.0, 28.0),
        ),
        egui::Button::new("").frame(false),
    );
    crate::guild_ui::arrow(ui, next.rect.center(), 1.0);
    text_at(
        ui,
        bar.center(),
        egui::Align2::CENTER_CENTER,
        &format!("{} {}", month_name(month.month()), month.year()),
        13.0,
        primary_text(),
    );
    if previous.clicked() {
        pick = Some(Pick::Month(add_months(month, -1)));
    }
    if next.clicked() {
        pick = Some(Pick::Month(add_months(month, 1)));
    }

    let (labels, _) = ui.allocate_exact_size(egui::vec2(width, 22.0), egui::Sense::hover());
    for (index, label) in ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"]
        .iter()
        .enumerate()
    {
        text_at(
            ui,
            egui::pos2(
                labels.left() + DAY_SIZE.x * (index as f32 + 0.5),
                labels.center().y,
            ),
            egui::Align2::CENTER_CENTER,
            label,
            11.0,
            muted_text(),
        );
    }

    let today = today();
    let lead = month.weekday().number_days_from_monday() as i64;
    let start = month - time::Duration::days(lead);
    for week in 0..6 {
        let (row, _) = ui.allocate_exact_size(egui::vec2(width, DAY_SIZE.y), egui::Sense::hover());
        for weekday in 0..7 {
            let day = start + time::Duration::days(week * 7 + weekday);
            if day.month() != month.month() {
                continue;
            }
            let rect = egui::Rect::from_min_size(
                row.min + egui::vec2(DAY_SIZE.x * weekday as f32, 0.0),
                DAY_SIZE,
            )
            .shrink2(egui::vec2(2.0, 1.0));
            let enabled = min.is_none_or(|min| day >= min);
            let response = ui.interact(
                rect,
                ui.id().with(("day", day.to_julian_day())),
                if enabled {
                    egui::Sense::click()
                } else {
                    egui::Sense::hover()
                },
            );
            let painter = ui.painter();
            if day == selected {
                painter.rect_filled(rect, egui::CornerRadius::same(6), info_accent());
            } else if response.hovered() && enabled {
                painter.rect_filled(rect, egui::CornerRadius::same(6), line_color());
            }
            if day == today && day != selected {
                painter.rect_stroke(
                    rect,
                    egui::CornerRadius::same(6),
                    Stroke::new(1.0_f32, info_accent()),
                    egui::StrokeKind::Inside,
                );
            }
            let color = if day == selected {
                Color32::WHITE
            } else if enabled {
                primary_text()
            } else {
                muted_text()
            };
            text_at(
                ui,
                rect.center(),
                egui::Align2::CENTER_CENTER,
                &day.day().to_string(),
                12.0,
                color,
            );
            if response.clicked() {
                pick = Some(Pick::Day(day));
            }
        }
    }
    pick
}

pub(crate) enum Line<'a> {
    Header,
    Summary,
    Group(&'static str),
    Member(&'a RosterMember),
}

impl Line<'_> {
    fn height(&self) -> f32 {
        match self {
            Self::Header => HEADER_HEIGHT,
            Self::Summary => SUMMARY_HEIGHT,
            Self::Group(_) => GROUP_HEIGHT,
            Self::Member(_) => ROW_HEIGHT,
        }
    }
}

pub(crate) fn grouped<'a>(members: &[&'a RosterMember]) -> Vec<Line<'a>> {
    let mut lines = vec![Line::Header, Line::Summary];
    for (label, role) in [
        ("TANKS", Some(RaidRole::Tank)),
        ("HEALERS", Some(RaidRole::Healer)),
        ("DPS", Some(RaidRole::Dps)),
        ("NO ROLE", None),
    ] {
        let heading = lines.len();
        lines.push(Line::Group(label));
        lines.extend(
            members
                .iter()
                .copied()
                .filter(|member| member.raid_role == role)
                .map(Line::Member),
        );
        if lines.len() == heading + 1 {
            // Nobody has this role: no heading either.
            lines.pop();
        }
    }
    lines
}

/// Every day from this week's reset, twelve weeks out.
fn grid_days(today: Date) -> Vec<Date> {
    let since_reset = (today.weekday().number_days_from_monday() + 7
        - Weekday::Wednesday.number_days_from_monday())
        % 7;
    let start = today - time::Duration::days(since_reset as i64);
    (0..WEEKS * 7)
        .map(|offset| start + time::Duration::days(offset))
        .collect()
}

fn is_raid_night(raid_days: &[String], day: Date) -> bool {
    raid_days
        .iter()
        .any(|name| *name == weekday_key(day.weekday()))
}

pub(crate) fn first_absence<'a>(absences: &'a [Absence], day: &str) -> Option<&'a Absence> {
    absences
        .iter()
        .filter(|absence| absence.covers(day))
        .min_by_key(|absence| absence.kind == Kind::Late)
}

/// Consecutive days that show the same absence, as (first, last, absence).
fn runs<'a>(absences: &'a [Absence], keys: &[String]) -> Vec<(usize, usize, &'a Absence)> {
    let mut runs: Vec<(usize, usize, &Absence)> = Vec::new();
    if absences.is_empty() {
        return runs;
    }
    for (index, key) in keys.iter().enumerate() {
        let Some(absence) = first_absence(absences, key) else {
            continue;
        };
        match runs.last_mut() {
            Some((_, last, shown)) if *last + 1 == index && std::ptr::eq(*shown, absence) => {
                *last = index;
            }
            _ => runs.push((index, index, absence)),
        }
    }
    runs
}

fn draw_grid(
    ui: &mut egui::Ui,
    grid: &Grid,
    loaded: &Loaded,
    members: &[&RosterMember],
    own_id: &str,
    mine: &[Absence],
    today: Date,
) {
    let Grid {
        days,
        keys,
        raid,
        totals,
        ..
    } = grid;
    let lines = grouped(members);
    let absences_of = |member: &RosterMember| -> &[Absence] {
        if member.user_id == own_id {
            mine
        } else {
            loaded.absences(&member.user_id)
        }
    };
    let height: f32 = lines.iter().map(Line::height).sum();
    let mut pan_y = 0.0;

    panel_frame()
        .inner_margin(egui::Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                let (names, _) =
                    ui.allocate_exact_size(egui::vec2(NAME_WIDTH, height), egui::Sense::hover());
                let mut y = names.top();
                for line in &lines {
                    let rect = egui::Rect::from_min_size(
                        egui::pos2(names.left(), y),
                        egui::vec2(NAME_WIDTH, line.height()),
                    );
                    draw_name_cell(ui, rect, line, own_id);
                    y += line.height();
                }
                let pinned = pinned_offset(ui, names, height);
                if pinned > 0.0 {
                    let top = names.top() + pinned;
                    let band = egui::Rect::from_min_size(
                        egui::pos2(names.left(), top),
                        egui::vec2(NAME_WIDTH, PINNED_HEIGHT),
                    );
                    ui.painter().rect_filled(band, 0.0, panel_background());
                    let summary = egui::Rect::from_min_size(
                        egui::pos2(names.left(), top + HEADER_HEIGHT),
                        egui::vec2(NAME_WIDTH, SUMMARY_HEIGHT),
                    );
                    draw_name_cell(ui, summary, &Line::Summary, own_id);
                    ui.painter().hline(
                        band.x_range(),
                        band.bottom(),
                        Stroke::new(1.0_f32, line_color()),
                    );
                }

                // A bar of its own below the rows, not one over the last row.
                ui.spacing_mut().scroll.floating = false;
                egui::ScrollArea::horizontal()
                    .id_salt("attendance-grid")
                    .auto_shrink([false, true])
                    .scroll_source(egui::scroll_area::ScrollSource {
                        drag: false,
                        ..Default::default()
                    })
                    .show(ui, |ui| {
                        let width = days.len() as f32 * DAY_WIDTH;
                        let (grid, response) =
                            ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::drag());
                        let drag = response.drag_delta();
                        if drag != egui::Vec2::ZERO {
                            ui.scroll_with_delta_animation(
                                egui::vec2(drag.x, 0.0),
                                egui::style::ScrollAnimation::none(),
                            );
                            pan_y = drag.y;
                        }
                        if response.dragged() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                        }
                        let column = |index: usize| {
                            egui::Rect::from_min_size(
                                egui::pos2(grid.left() + index as f32 * DAY_WIDTH, grid.top()),
                                egui::vec2(DAY_WIDTH, height),
                            )
                        };
                        for (index, day) in days.iter().enumerate() {
                            if raid[index] {
                                ui.painter().rect_filled(column(index), 0.0, RAID_NIGHT);
                            }
                            if index > 0 && day.weekday() == Weekday::Wednesday {
                                ui.painter().vline(
                                    column(index).left(),
                                    grid.y_range(),
                                    Stroke::new(1.0_f32, line_color()),
                                );
                            }
                        }
                        let pinned = pinned_offset(ui, grid, height);
                        let hidden_above = if pinned > 0.0 {
                            grid.top() + pinned + PINNED_HEIGHT
                        } else {
                            f32::NEG_INFINITY
                        };
                        let mut y = grid.top();
                        for line in &lines {
                            let row = egui::Rect::from_min_size(
                                egui::pos2(grid.left(), y),
                                egui::vec2(width, line.height()),
                            );
                            let cell = |index: usize| {
                                egui::Rect::from_min_size(
                                    egui::pos2(row.left() + index as f32 * DAY_WIDTH, row.top()),
                                    egui::vec2(DAY_WIDTH, row.height()),
                                )
                            };
                            match line {
                                Line::Header | Line::Summary => {}
                                Line::Group(_) => {}
                                // A row scrolled out of view paints nothing
                                // and cannot be hovered: skip it.
                                Line::Member(_) if !shows(ui, row) => {}
                                Line::Member(member) => {
                                    if member.user_id == own_id {
                                        ui.painter().rect_filled(row, 0.0, OWN_ROW);
                                    }
                                    ui.painter().hline(
                                        row.x_range(),
                                        row.top(),
                                        Stroke::new(1.0_f32, line_color()),
                                    );
                                    for (first, last, absence) in runs(absences_of(member), keys) {
                                        let span = cell(first).union(cell(last));
                                        if !shows(ui, span) {
                                            continue;
                                        }
                                        draw_absence(
                                            ui,
                                            span,
                                            absence,
                                            &member.user_id,
                                            hidden_above,
                                        );
                                    }
                                }
                            }
                            y += line.height();
                        }

                        // The dates and totals stay at the top while the rows scroll.
                        let top = grid.top() + pinned;
                        let cell = |index: usize, y: f32, h: f32| {
                            egui::Rect::from_min_size(
                                egui::pos2(grid.left() + index as f32 * DAY_WIDTH, y),
                                egui::vec2(DAY_WIDTH, h),
                            )
                        };
                        if pinned > 0.0 {
                            let band = egui::Rect::from_min_size(
                                egui::pos2(grid.left(), top),
                                egui::vec2(width, PINNED_HEIGHT),
                            );
                            ui.painter().rect_filled(band, 0.0, panel_background());
                            for (index, day) in days.iter().enumerate() {
                                let column = cell(index, top, PINNED_HEIGHT);
                                if raid[index] {
                                    ui.painter().rect_filled(column, 0.0, RAID_NIGHT);
                                }
                                if index > 0 && day.weekday() == Weekday::Wednesday {
                                    ui.painter().vline(
                                        column.left(),
                                        column.y_range(),
                                        Stroke::new(1.0_f32, line_color()),
                                    );
                                }
                            }
                            ui.painter().hline(
                                band.x_range(),
                                band.bottom(),
                                Stroke::new(1.0_f32, line_color()),
                            );
                        }
                        let shown = ((ui.clip_rect().left() - grid.left()) / DAY_WIDTH)
                            .ceil()
                            .max(0.0) as usize;
                        for (index, day) in days.iter().enumerate() {
                            // A column more than a day's width outside the
                            // view has nothing that reaches into it.
                            let near =
                                cell(index, top, PINNED_HEIGHT).expand2(egui::vec2(DAY_WIDTH, 0.0));
                            if !shows(ui, near) {
                                continue;
                            }
                            draw_day_header(
                                ui,
                                cell(index, top, HEADER_HEIGHT),
                                *day,
                                index == shown,
                                raid[index],
                                today,
                            );
                            draw_total(
                                ui,
                                cell(index, top + HEADER_HEIGHT, SUMMARY_HEIGHT),
                                totals[index],
                                raid[index],
                            );
                        }
                    });
            });
        });
    if pan_y != 0.0 {
        ui.scroll_with_delta_animation(
            egui::vec2(0.0, pan_y),
            egui::style::ScrollAnimation::none(),
        );
    }
}

/// Whether anything painted within `rect` can show. The margin is for what
/// reaches past the rect itself: half a line's width and its anti-aliasing.
pub(crate) fn shows(ui: &egui::Ui, rect: egui::Rect) -> bool {
    ui.is_rect_visible(rect.expand(2.0))
}

pub(crate) fn draw_name_cell(ui: &egui::Ui, rect: egui::Rect, line: &Line, own_id: &str) {
    let y = rect.center().y;
    match line {
        Line::Header => {}
        Line::Summary => {
            let mut job = single("Out", 12.0, OUT_TEXT);
            append(&mut job, " · ", 12.0, muted_text());
            append(&mut job, "late", 12.0, LATE_TEXT);
            let galley = ui.fonts_mut(|fonts| fonts.layout_job(job));
            ui.painter().galley(
                egui::pos2(rect.left() + 4.0, y - galley.size().y / 2.0),
                galley,
                secondary_text(),
            );
        }
        Line::Group(label) => {
            text_at(
                ui,
                egui::pos2(rect.left() + 4.0, rect.bottom() - 8.0),
                egui::Align2::LEFT_BOTTOM,
                label,
                11.0,
                Color32::from_rgb(164, 176, 193),
            );
        }
        Line::Member(member) => {
            let visible = shows(ui, rect);
            if visible {
                if member.user_id == own_id {
                    ui.painter().rect_filled(rect, 0.0, OWN_ROW);
                }
                ui.painter().hline(
                    rect.x_range(),
                    rect.top(),
                    Stroke::new(1.0_f32, line_color()),
                );
            }
            // Also for a row scrolled out of view, so its picture is loaded
            // by the time it scrolls in.
            let center = egui::pos2(rect.left() + 16.0, y);
            crate::avatars::draw(
                ui,
                &member.name,
                member.avatar.as_deref(),
                center,
                12.0,
                10.0,
            );
            if !visible {
                return;
            }
            let galley = clipped(
                ui,
                single(&member.name, 13.0, primary_text()),
                NAME_WIDTH - 46.0,
            );
            ui.painter().galley(
                egui::pos2(rect.left() + 36.0, y - galley.size().y / 2.0),
                galley,
                primary_text(),
            );
        }
    }
}

/// How far the dates and totals sit below the grid's top so they stay in view.
fn pinned_offset(ui: &egui::Ui, area: egui::Rect, height: f32) -> f32 {
    (ui.clip_rect().top() - area.top()).clamp(0.0, (height - PINNED_HEIGHT).max(0.0))
}

fn draw_day_header(
    ui: &egui::Ui,
    cell: egui::Rect,
    day: Date,
    first: bool,
    raid_night: bool,
    today: Date,
) {
    if first || day.day() == 1 {
        text_at(
            ui,
            egui::pos2(cell.left() + 6.0, cell.top() + 4.0),
            egui::Align2::LEFT_TOP,
            &month_name(day.month())[..3],
            11.0,
            muted_text(),
        );
    }
    let color = if day == today {
        info_accent()
    } else if day < today || !raid_night {
        muted_text()
    } else {
        primary_text()
    };
    let x = cell.center().x;
    text_at(
        ui,
        egui::pos2(x, cell.top() + 20.0),
        egui::Align2::CENTER_TOP,
        weekday_short(day.weekday()),
        11.0,
        color,
    );
    text_at(
        ui,
        egui::pos2(x, cell.top() + 34.0),
        egui::Align2::CENTER_TOP,
        &day.day().to_string(),
        13.0,
        color,
    );
}

fn draw_total(ui: &egui::Ui, cell: egui::Rect, (out, late): (usize, usize), raid_night: bool) {
    let job = match (out, late) {
        (0, 0) if raid_night => single("–", 12.0, muted_text()),
        (0, 0) => return,
        (out, 0) => single(&out.to_string(), 12.0, OUT_TEXT),
        (0, late) => single(&late.to_string(), 12.0, LATE_TEXT),
        (out, late) => {
            let mut job = single(&out.to_string(), 12.0, OUT_TEXT);
            append(&mut job, "·", 12.0, muted_text());
            append(&mut job, &late.to_string(), 12.0, LATE_TEXT);
            job
        }
    };
    let galley = ui.fonts_mut(|fonts| fonts.layout_job(job));
    ui.painter().galley(
        cell.center() - galley.size() / 2.0,
        galley,
        secondary_text(),
    );
}

/// One absence as a bar across the days it covers.
fn draw_absence(
    ui: &egui::Ui,
    span: egui::Rect,
    absence: &Absence,
    user_id: &str,
    hidden_above: f32,
) {
    let rect = egui::Rect::from_center_size(span.center(), egui::vec2(span.width() - 4.0, 26.0));
    ui.painter()
        .rect_filled(rect, egui::CornerRadius::same(4), absence.kind.fill());
    let text = absence.cell();
    let color = absence.kind.text();
    let full = ui.fonts_mut(|fonts| fonts.layout_job(single(&text, 12.0, color)));
    let y = rect.center().y - full.size().y / 2.0;
    if full.size().x <= rect.width() - 12.0 {
        ui.painter()
            .galley(egui::pos2(rect.left() + 6.0, y), full, color);
    } else if rect.width() < 2.0 * DAY_WIDTH {
        let short =
            ui.fonts_mut(|fonts| fonts.layout_job(single(absence.kind.label(), 12.0, color)));
        ui.painter().galley(
            egui::pos2(rect.center().x - short.size().x / 2.0, y),
            short,
            color,
        );
    } else {
        let galley = clipped(ui, single(&text, 12.0, color), rect.width() - 12.0);
        ui.painter()
            .galley(egui::pos2(rect.left() + 6.0, y), galley, color);
    }
    if rect.center().y < hidden_above {
        return;
    }
    let id = ui.id().with(("absence", user_id, span.left() as i32));
    hover_text_with(ui.interact(rect, id, egui::Sense::hover()), || {
        let dates = match (parse_date(&absence.from), parse_date(&absence.to)) {
            (Some(from), Some(to)) if from == to => short_date(from),
            (Some(from), Some(to)) => format!("{} – {}", short_date(from), short_date(to)),
            _ => String::new(),
        };
        format!("{text}\n{dates}")
    });
}

fn fetch_absences(access: &crate::guild::Access) -> Result<AttendanceView, String> {
    let body = get(access, "/v1/absences", MAX_VIEW_BYTES, "Attendance")?;
    serde_json::from_slice(&body)
        .map_err(|_| "Attendance: the server sent an invalid response.".to_string())
}

fn save_absences(own_id: &str, absences: &[Absence]) -> Result<Vec<Absence>, String> {
    #[derive(Deserialize)]
    struct Saved {
        absences: Vec<Absence>,
    }
    let token = discord_auth::current_or_refreshed_access_token()?
        .ok_or_else(|| "Sign in again to save your absences.".to_string())?;
    let (status, body) = presence::profile_call(
        reqwest::Method::PUT,
        "/v1/absences/me",
        &token,
        own_id,
        Some(&serde_json::json!({ "absences": absences })),
    )?;
    if !status.is_success() {
        return Err(presence::profile_error("Absences", status, &body));
    }
    serde_json::from_slice::<Saved>(&body)
        .map(|saved| saved.absences)
        .map_err(|_| "Absences: the server sent an invalid response.".to_string())
}

fn friendly_problem(error: &str) -> String {
    let message = error.split_once(": ").map_or(error, |(_, rest)| rest);
    if message.contains("HTTP 404") || message == "Not found." {
        "Attendance is not available on this server yet.".into()
    } else if message.contains("HTTP") || message.trim().is_empty() {
        "Attendance could not be loaded. Brick will try again.".into()
    } else {
        message.to_owned()
    }
}

pub(crate) fn today() -> Date {
    time::OffsetDateTime::now_utc().date()
}

pub(crate) fn format_date(day: Date) -> String {
    format!(
        "{:04}-{:02}-{:02}",
        day.year(),
        day.month() as u8,
        day.day()
    )
}

pub(crate) fn parse_date(text: &str) -> Option<Date> {
    let mut parts = text.splitn(3, '-');
    let year = parts.next()?.parse().ok()?;
    let month = Month::try_from(parts.next()?.parse::<u8>().ok()?).ok()?;
    let day = parts.next()?.parse().ok()?;
    Date::from_calendar_date(year, month, day).ok()
}

fn first_of_month(day: Date) -> Date {
    day.replace_day(1).unwrap_or(day)
}

fn add_months(month: Date, delta: i32) -> Date {
    let index = month.year() * 12 + month.month() as i32 - 1 + delta;
    let year = index.div_euclid(12);
    let number = (index.rem_euclid(12) + 1) as u8;
    Month::try_from(number)
        .ok()
        .and_then(|m| Date::from_calendar_date(year, m, 1).ok())
        .unwrap_or(month)
}

fn short_date(day: Date) -> String {
    format!(
        "{} {} {}",
        weekday_short(day.weekday()),
        day.day(),
        &month_name(day.month())[..3]
    )
}

pub(crate) fn month_name(month: Month) -> &'static str {
    match month {
        Month::January => "January",
        Month::February => "February",
        Month::March => "March",
        Month::April => "April",
        Month::May => "May",
        Month::June => "June",
        Month::July => "July",
        Month::August => "August",
        Month::September => "September",
        Month::October => "October",
        Month::November => "November",
        Month::December => "December",
    }
}

pub(crate) fn weekday_short(day: Weekday) -> &'static str {
    match day {
        Weekday::Monday => "Mon",
        Weekday::Tuesday => "Tue",
        Weekday::Wednesday => "Wed",
        Weekday::Thursday => "Thu",
        Weekday::Friday => "Fri",
        Weekday::Saturday => "Sat",
        Weekday::Sunday => "Sun",
    }
}

pub(crate) fn weekday_key(day: Weekday) -> &'static str {
    match day {
        Weekday::Monday => "mon",
        Weekday::Tuesday => "tue",
        Weekday::Wednesday => "wed",
        Weekday::Thursday => "thu",
        Weekday::Friday => "fri",
        Weekday::Saturday => "sat",
        Weekday::Sunday => "sun",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(text: &str) -> Date {
        parse_date(text).unwrap()
    }

    #[test]
    fn the_view_reads_the_server_shape() {
        let view: AttendanceView = serde_json::from_str(
            r#"{"generatedAt":"2026-11-04T18:00:00.000Z","available":true,"raidDays":["wed","thu"],"raidTime":"19:30",
            "raidNights":["2026-11-05","2026-11-07"],"members":[{"userId":"1","absences":[{"kind":"late","from":"2026-11-05","to":"2026-11-05","note":"20:00"}]}]}"#,
        )
        .unwrap();
        assert!(view.available);
        assert_eq!(view.raid_nights.as_deref().map(<[String]>::len), Some(2));
        assert_eq!(view.absences("1")[0].cell(), "Late · 20:00");
        assert!(view.absences("2").is_empty());
        let saved = serde_json::to_value(&view.absences("1")[0]).unwrap();
        assert_eq!(
            saved,
            serde_json::json!({"kind":"late","from":"2026-11-05","to":"2026-11-05","note":"20:00"})
        );
    }

    #[test]
    fn the_grid_starts_at_this_weeks_reset_and_shows_every_day() {
        let days = grid_days(day("2026-11-10"));
        assert_eq!(format_date(days[0]), "2026-11-04");
        assert_eq!(format_date(days[3]), "2026-11-07");
        assert_eq!(days.len(), 84);
        assert_eq!(format_date(grid_days(day("2026-11-04"))[0]), "2026-11-04");
        let raid = vec!["wed".to_string(), "thu".to_string()];
        assert!(is_raid_night(&raid, day("2026-11-05")));
        assert!(!is_raid_night(&raid, day("2026-11-07")));
    }

    #[test]
    fn an_absence_shows_as_one_bar_across_its_days() {
        let absence = |kind, from: &str, to: &str| Absence {
            kind,
            from: from.into(),
            to: to.into(),
            note: String::new(),
        };
        let absences = vec![
            absence(Kind::Out, "2026-11-05", "2026-11-08"),
            absence(Kind::Late, "2026-11-06", "2026-11-06"),
            absence(Kind::Late, "2026-11-10", "2026-11-10"),
        ];
        let keys: Vec<String> = grid_days(day("2026-11-04"))
            .into_iter()
            .map(format_date)
            .collect();
        let spans: Vec<(usize, usize, Kind)> = runs(&absences, &keys)
            .into_iter()
            .map(|(first, last, absence)| (first, last, absence.kind))
            .collect();
        assert_eq!(spans, vec![(1, 4, Kind::Out), (6, 6, Kind::Late)]);
    }

    #[test]
    fn out_wins_over_late_on_the_same_night() {
        let absences = vec![
            Absence {
                kind: Kind::Late,
                from: "2026-11-05".into(),
                to: "2026-11-05".into(),
                note: String::new(),
            },
            Absence {
                kind: Kind::Out,
                from: "2026-11-01".into(),
                to: "2026-11-12".into(),
                note: "Holiday".into(),
            },
        ];
        assert_eq!(
            first_absence(&absences, "2026-11-05").unwrap().kind,
            Kind::Out
        );
        assert!(first_absence(&absences, "2026-11-13").is_none());
        assert_eq!(absences[1].cell(), "Out · Holiday");
    }

    fn absence(kind: Kind, from: &str, to: &str) -> Absence {
        Absence {
            kind,
            from: from.into(),
            to: to.into(),
            note: String::new(),
        }
    }

    fn view(members: &[(&str, Vec<Absence>)]) -> AttendanceView {
        AttendanceView {
            available: true,
            raid_days: vec!["wed".into()],
            raid_nights: None,
            members: members
                .iter()
                .map(|(user_id, absences)| MemberAbsences {
                    user_id: (*user_id).into(),
                    absences: absences.clone(),
                })
                .collect(),
        }
    }

    fn member(user_id: &str, raid_role: Option<RaidRole>) -> RosterMember {
        RosterMember {
            user_id: user_id.into(),
            name: format!("Member {user_id}"),
            avatar: None,
            raid_role,
            role: "raider".into(),
            online: false,
            last_seen_at: None,
            app_version: None,
            platform: None,
        }
    }

    #[test]
    fn the_lookup_answers_as_a_search_from_the_front() {
        let raw = view(&[
            ("1", vec![absence(Kind::Out, "2026-11-05", "2026-11-06")]),
            ("2", vec![]),
            // A repeated member: the first entry is the one that counts.
            ("1", vec![absence(Kind::Late, "2026-11-07", "2026-11-07")]),
            ("3", vec![absence(Kind::Late, "2026-11-05", "2026-11-05")]),
        ]);
        let mut loaded = Loaded::new(raw.clone());
        for id in ["1", "2", "3", "4", ""] {
            assert_eq!(loaded.absences(id), raw.absences(id), "member {id}");
        }

        // A save moves the member to the end, or drops them when nothing is left.
        let before = loaded.revision();
        let saved = vec![absence(Kind::Out, "2026-11-10", "2026-11-10")];
        loaded.set_member("2", saved.clone());
        assert_ne!(loaded.revision(), before);
        assert_eq!(loaded.absences("2"), saved.as_slice());
        assert_eq!(loaded.absences("3"), raw.absences("3"));
        let before = loaded.revision();
        loaded.set_member("1", Vec::new());
        assert_ne!(loaded.revision(), before);
        assert!(loaded.absences("1").is_empty());
        for id in ["1", "2", "3", "4"] {
            assert_eq!(
                loaded.absences(id),
                loaded.view().absences(id),
                "member {id}"
            );
        }
        assert_ne!(
            Loaded::new(raw.clone()).revision(),
            Loaded::new(raw).revision()
        );
    }

    #[test]
    fn the_grid_counts_every_member_and_is_rebuilt_when_anything_changes() {
        let today = day("2026-11-04");
        let mut loaded = Loaded::new(view(&[
            ("1", vec![absence(Kind::Out, "2026-11-05", "2026-11-06")]),
            ("2", vec![absence(Kind::Late, "2026-11-05", "2026-11-05")]),
            // Not on the roster: never counted.
            ("9", vec![absence(Kind::Out, "2026-11-05", "2026-11-05")]),
            // Your own entry on the server gives way to your edits.
            ("me", vec![absence(Kind::Out, "2026-11-04", "2026-11-04")]),
        ]));
        let roster = [member("1", None), member("2", None), member("me", None)];
        let members: Vec<&RosterMember> = roster.iter().collect();
        let mine = vec![
            absence(Kind::Late, "2026-11-06", "2026-11-06"),
            absence(Kind::Out, "2026-11-06", "2026-11-06"),
        ];

        let grid = Grid::build(today, &loaded, "me", &mine, &members);
        assert_eq!(grid.days, grid_days(today));
        assert_eq!(grid.keys.len(), 84);
        assert_eq!(grid.keys[1], "2026-11-05");
        assert_eq!(&grid.totals[..4], &[(0, 0), (1, 1), (2, 0), (0, 0)]);
        // Wednesdays are the raid nights here.
        assert_eq!(
            &grid.raid[..8],
            &[true, false, false, false, false, false, false, true]
        );
        // The same totals as counting member by member, day by day.
        for (key, total) in grid.keys.iter().zip(&grid.totals) {
            let counted = members.iter().fold((0, 0), |(out, late), member| {
                let absences = if member.user_id == "me" {
                    mine.as_slice()
                } else {
                    loaded.view().absences(&member.user_id)
                };
                match first_absence(absences, key).map(|absence| absence.kind) {
                    Some(Kind::Out) => (out + 1, late),
                    Some(Kind::Late) => (out, late + 1),
                    None => (out, late),
                }
            });
            assert_eq!(*total, counted, "{key}");
        }

        assert!(grid.current(today, &loaded, "me", &mine, &members));
        assert!(!grid.current(day("2026-11-05"), &loaded, "me", &mine, &members));
        assert!(!grid.current(today, &loaded, "1", &mine, &members));
        let mut edited = mine.clone();
        edited[0].note = "20:00".into();
        assert!(!grid.current(today, &loaded, "me", &edited, &members));
        assert!(!grid.current(today, &loaded, "me", &mine[..1], &members));
        assert!(!grid.current(today, &loaded, "me", &mine, &members[..2]));
        let swapped = [members[1], members[0], members[2]];
        assert!(!grid.current(today, &loaded, "me", &mine, &swapped));
        loaded.set_member("2", Vec::new());
        assert!(!grid.current(today, &loaded, "me", &mine, &members));
        let rebuilt = Grid::build(today, &loaded, "me", &mine, &members);
        assert_eq!(&rebuilt.totals[..4], &[(0, 0), (1, 0), (2, 0), (0, 0)]);
    }

    #[test]
    fn roles_without_members_get_no_heading() {
        let roster = [
            member("1", Some(RaidRole::Dps)),
            member("2", None),
            member("3", Some(RaidRole::Tank)),
            member("4", Some(RaidRole::Dps)),
        ];
        let members: Vec<&RosterMember> = roster.iter().collect();
        let lines: Vec<String> = grouped(&members)
            .iter()
            .map(|line| match line {
                Line::Header => "header".to_owned(),
                Line::Summary => "summary".to_owned(),
                Line::Group(label) => (*label).to_owned(),
                Line::Member(member) => member.user_id.clone(),
            })
            .collect();
        assert_eq!(
            lines,
            ["header", "summary", "TANKS", "3", "DPS", "1", "4", "NO ROLE", "2"]
        );
        assert_eq!(grouped(&[]).len(), 2);
    }

    #[test]
    fn a_save_in_flight_is_not_polled_for() {
        let ctx = egui::Context::default();
        let mut ui = AttendanceUi::default();
        let (_tx, rx) = mpsc::channel();
        ui.save_rx = Some(rx);
        ui.dirty_at = Some(Instant::now());
        let mut delay = Duration::ZERO;
        for _ in 0..5 {
            let output = ctx.run_ui(egui::RawInput::default(), |_| ui.poll(&ctx));
            delay = output.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        }
        // The worker wakes egui when the save ends; nothing else is scheduled.
        assert_eq!(delay, Duration::MAX);
        assert!(ui.save_rx.is_some());
        assert!(ui.dirty_at.is_some());

        // With no save in flight, an edit waits out its delay and no longer.
        ui.save_rx = None;
        ui.dirty_at = Some(Instant::now());
        let output = ctx.run_ui(egui::RawInput::default(), |_| ui.poll(&ctx));
        let delay = output.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        assert!(delay <= SAVE_DELAY);
        assert!(delay >= Duration::from_millis(100));
        assert!(ui.dirty_at.is_some());
    }

    #[test]
    fn dates_round_trip_and_months_wrap() {
        assert_eq!(format_date(day("2026-02-28")), "2026-02-28");
        assert!(parse_date("2026-02-30").is_none());
        assert_eq!(format_date(add_months(day("2026-12-01"), 1)), "2027-01-01");
        assert_eq!(format_date(add_months(day("2026-01-01"), -1)), "2025-12-01");
        assert_eq!(short_date(day("2026-11-04")), "Wed 4 Nov");
    }
}
