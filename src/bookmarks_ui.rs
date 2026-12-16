//! Streams › Bookmarks: every bookmark a member saved, in their lists, and
//! the row and edit form the VOD and RWF Guilds views share with it.

use crate::bookmarks::{clock, Book, Bookmark, List, Sent, Store, MAX_LIST_NAME, MAX_NAME};
use crate::competitors::StreamRole;
use crate::stream_widgets::{ACCENT, MUTED, TEXT};
use eframe::egui::{self, Color32, RichText};

/// The colour of a bookmark's time and of its mark on a seek bar.
pub const MARK: Color32 = Color32::from_rgb(94, 168, 224);
const PANEL: Color32 = Color32::from_rgb(29, 32, 38);
const HEADER: Color32 = Color32::from_rgb(35, 39, 47);
const EDITING: Color32 = Color32::from_rgb(29, 48, 62);
const SELECTED: Color32 = Color32::from_rgb(62, 32, 36);
const HOVER: Color32 = Color32::from_rgb(35, 39, 47);
const SOFT_TEXT: Color32 = Color32::from_rgb(183, 194, 208);
const ERROR: Color32 = Color32::from_rgb(237, 82, 93);
const LISTS_WIDTH: f32 = 300.0;

fn role_of(bookmark: &Bookmark) -> Option<StreamRole> {
    match bookmark.role.as_deref()? {
        "guild" => Some(StreamRole::Guild),
        "tank" => Some(StreamRole::Tank),
        "healer" => Some(StreamRole::Healer),
        "dps" => Some(StreamRole::Dps),
        _ => None,
    }
}

pub fn role_name(role: StreamRole) -> &'static str {
    match role {
        StreamRole::Guild => "guild",
        StreamRole::Tank => "tank",
        StreamRole::Healer => "healer",
        StreamRole::Dps => "dps",
    }
}

/// Whose video it is: the role icon, the raider, and the guild they play in.
fn raider(ui: &mut egui::Ui, bookmark: &Bookmark) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;
        if let Some(role) = role_of(bookmark) {
            ui.add(
                egui::Image::new(&crate::competitors_ui::role_texture(ui.ctx(), role))
                    .fit_to_exact_size(egui::vec2(14.0, 14.0)),
            );
        }
        ui.label(RichText::new(&bookmark.raider).color(TEXT));
        let from = if bookmark.is_rwf() {
            format!("{} · RWF", bookmark.guild_name)
        } else {
            "Our guild".to_string()
        };
        ui.label(RichText::new(from).small().color(SOFT_TEXT));
    });
}

fn pull_line(bookmark: &Bookmark) -> String {
    if bookmark.result.is_empty() {
        format!("Pull {}", bookmark.pull_number)
    } else {
        format!("Pull {} · {}", bookmark.pull_number, bookmark.result)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowAction {
    Open,
    Edit,
    Remove,
}

/// The "•••" button of a row, with Edit and Remove behind it.
fn more(ui: &mut egui::Ui, bookmark: &Bookmark) -> Option<RowAction> {
    let mut action = None;
    let button = ui
        .add(
            egui::Button::new(RichText::new("•••").strong().color(SOFT_TEXT))
                .frame_when_inactive(false),
        )
        .on_hover_text("Edit or remove");
    egui::Popup::menu(&button)
        .id(ui.id().with(("bookmark-more", bookmark.id)))
        .close_behavior(egui::PopupCloseBehavior::CloseOnClick)
        .show(|ui| {
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
            if ui.button("Edit").clicked() {
                action = Some(RowAction::Edit);
            }
            if ui.button("Remove").clicked() {
                action = Some(RowAction::Remove);
            }
        });
    action
}

/// A row that is one click target: anywhere on it opens the bookmark, and
/// the "•••" button drawn by `contents` sits above it.
fn clickable_row(
    ui: &mut egui::Ui,
    bookmark: &Bookmark,
    selected: bool,
    margin: egui::Margin,
    contents: impl FnOnce(&mut egui::Ui) -> Option<RowAction>,
) -> Option<RowAction> {
    let background = ui.painter().add(egui::Shape::Noop);
    let mut action = None;
    let response = ui
        .scope_builder(
            egui::UiBuilder::new()
                .id_salt(("bookmark-row", bookmark.id))
                .sense(egui::Sense::click()),
            |ui| {
                egui::Frame::new().inner_margin(margin).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    action = contents(ui);
                });
            },
        )
        .response
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let rect = response.rect;
    if selected || response.hovered() {
        ui.painter().set(
            background,
            egui::Shape::rect_filled(rect, 0.0, if selected { SELECTED } else { HOVER }),
        );
    }
    if selected {
        ui.painter().rect_filled(
            egui::Rect::from_min_size(rect.min, egui::vec2(3.0, rect.height())),
            0.0,
            ACCENT,
        );
    }
    if action.is_none() && response.clicked() {
        action = Some(RowAction::Open);
    }
    action
}

/// A bookmark being edited: nothing is saved until Save.
#[derive(Clone, Debug, PartialEq)]
pub struct Editor {
    pub id: u64,
    name: String,
    time: String,
    /// The bookmark's own time and how the form first showed it. The text
    /// holds whole seconds, so saving it untouched must not move the time.
    at_ms: i64,
    shown: String,
    lists: Vec<u64>,
    new_list: Option<String>,
    error: bool,
    /// Put the cursor in the name box when the form first shows.
    focus: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditorAction {
    Saved,
    Cancelled,
    /// The bookmark was deleted from its own form.
    Removed,
    /// Show this time of the pull, so the member sees what they picked.
    Seek(i64),
}

impl Editor {
    pub fn open(bookmark: &Bookmark) -> Self {
        Self {
            id: bookmark.id,
            name: bookmark.name.clone(),
            time: clock(bookmark.at_ms),
            at_ms: bookmark.at_ms,
            shown: clock(bookmark.at_ms),
            lists: bookmark.lists.clone(),
            new_list: None,
            error: false,
            focus: true,
        }
    }

    /// The time in the form, when it reads as one.
    pub fn at_ms(&self) -> Option<i64> {
        if self.time == self.shown {
            return Some(self.at_ms);
        }
        crate::boss_timeline::parse_clock(&self.time)
    }

    /// The form's time when it is inside a pull of `length_ms`. A pull that
    /// ends partway through a second still takes that second.
    fn time_in(&self, length_ms: i64) -> Option<i64> {
        let length = length_ms.max(0);
        self.at_ms()
            .filter(|at| *at / 1000 <= length / 1000)
            .map(|at| at.min(length))
    }

    pub fn set_ms(&mut self, at_ms: i64) {
        self.time = clock(at_ms);
        self.at_ms = at_ms;
        self.shown.clone_from(&self.time);
        self.error = false;
    }

    fn save(&mut self, store: &Store, length_ms: i64) -> bool {
        let Some(at_ms) = self.time_in(length_ms) else {
            self.error = true;
            return false;
        };
        // What was saved is the time the text now stands for.
        self.at_ms = at_ms;
        self.shown.clone_from(&self.time);
        let (id, name, lists) = (self.id, self.name.clone(), self.lists.clone());
        store.change(|book| {
            book.rename(id, &name);
            book.set_time(id, at_ms);
            let all: Vec<u64> = book.lists.iter().map(|list| list.id).collect();
            for list in all {
                book.set_in_list(id, list, lists.contains(&list));
            }
        });
        true
    }
}

/// The edit form. `now_ms` is the time the video is at in this bookmark's
/// pull, when it is the one playing.
pub fn editor(
    ui: &mut egui::Ui,
    editor: &mut Editor,
    bookmark: &Bookmark,
    store: &Store,
    now_ms: Option<i64>,
) -> Option<EditorAction> {
    let mut action = None;
    let lists = store.read(|book| book.lists.clone()).unwrap_or_default();
    let frame = egui::Frame::new()
        .fill(EDITING)
        .inner_margin(egui::Margin::symmetric(8, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 6.0;
            raider(ui, bookmark);
            ui.label(RichText::new(pull_line(bookmark)).small().color(SOFT_TEXT));
            let name = ui.add(
                crate::stream_widgets::field(ui, egui::TextEdit::singleline(&mut editor.name))
                    .id_salt(("bookmark-name", editor.id))
                    .hint_text("Name (optional)")
                    .char_limit(MAX_NAME)
                    .desired_width(f32::INFINITY),
            );
            if std::mem::take(&mut editor.focus) {
                name.request_focus();
            }
            let mut enter =
                name.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            ui.horizontal(|ui| {
                let time = ui.add(
                    crate::stream_widgets::field(ui, egui::TextEdit::singleline(&mut editor.time))
                        .id_salt(("bookmark-time", editor.id))
                        .hint_text("1:20")
                        .desired_width(52.0)
                        .horizontal_align(egui::Align::Center),
                );
                if time.changed() {
                    editor.error = false;
                }
                if time.lost_focus() {
                    enter |= ui.input(|input| input.key_pressed(egui::Key::Enter));
                    if let Some(at) = editor.time_in(bookmark.length_ms) {
                        action = Some(EditorAction::Seek(at));
                    }
                }
                if ui
                    .add_enabled(now_ms.is_some(), egui::Button::new("Now"))
                    .on_hover_text("Use the time the video is at")
                    .clicked()
                {
                    if let Some(now) = now_ms {
                        editor.set_ms(now.clamp(0, bookmark.length_ms.max(0)));
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let save = ui.add(
                        egui::Button::new(
                            RichText::new("Save")
                                .strong()
                                .color(Color32::from_rgb(22, 18, 12)),
                        )
                        .fill(ACCENT),
                    );
                    if (save.clicked() || enter) && editor.save(store, bookmark.length_ms) {
                        action = Some(EditorAction::Saved);
                    }
                    if ui.button("Cancel").clicked()
                        || ui.input(|input| input.key_pressed(egui::Key::Escape))
                    {
                        action = Some(EditorAction::Cancelled);
                    }
                });
            });
            if editor.error {
                ui.label(
                    RichText::new("Enter a time like 1:20.")
                        .small()
                        .color(ERROR),
                );
            }
            if !lists.is_empty() {
                ui.label(RichText::new("In lists").small().color(SOFT_TEXT));
            }
            for list in &lists {
                let mut on = editor.lists.contains(&list.id);
                if ui.checkbox(&mut on, &list.name).changed() {
                    editor.lists.retain(|id| *id != list.id);
                    if on {
                        editor.lists.push(list.id);
                    }
                }
            }
            match &mut editor.new_list {
                None => {
                    if ui.button("+ New list").clicked() {
                        editor.new_list = Some(String::new());
                    }
                }
                Some(text) => {
                    let mut add = false;
                    let mut close = false;
                    ui.horizontal(|ui| {
                        let button = ui.button("Add list");
                        let cancel = ui.button("Cancel");
                        let field = ui.add(
                            crate::stream_widgets::field(ui, egui::TextEdit::singleline(text))
                                .id_salt(("bookmark-new-list", editor.id))
                                .hint_text("List name")
                                .char_limit(MAX_LIST_NAME)
                                .desired_width(f32::INFINITY),
                        );
                        add = button.clicked()
                            || (field.lost_focus()
                                && ui.input(|input| input.key_pressed(egui::Key::Enter)));
                        close = cancel.clicked();
                    });
                    if add {
                        let name = text.clone();
                        if let Some(id) = store.change(|book| book.add_list(&name)).flatten() {
                            editor.lists.push(id);
                            editor.new_list = None;
                        }
                    } else if close {
                        editor.new_list = None;
                    }
                }
            }
        });
    let rect = frame.response.rect;
    ui.painter().rect_filled(
        egui::Rect::from_min_size(rect.min, egui::vec2(3.0, rect.height())),
        0.0,
        MARK,
    );
    action
}

/// The form of a bookmark that was just made, in one strip under the video.
/// The bookmark is already saved, so the strip only offers Done and Remove.
pub fn strip(
    ui: &mut egui::Ui,
    editor: &mut Editor,
    bookmark: &Bookmark,
    store: &Store,
    now_ms: Option<i64>,
) -> Option<EditorAction> {
    let mut action = None;
    let lists = store.read(|book| book.lists.clone()).unwrap_or_default();
    let frame = egui::Frame::new()
        .fill(EDITING)
        .corner_radius(5.0)
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.horizontal(|ui| {
                let time = ui.add(
                    crate::stream_widgets::field(ui, egui::TextEdit::singleline(&mut editor.time))
                        .id_salt(("bookmark-time", editor.id))
                        .hint_text("1:20")
                        .desired_width(52.0)
                        .horizontal_align(egui::Align::Center),
                );
                if time.changed() {
                    editor.error = false;
                }
                let mut enter = false;
                if time.lost_focus() {
                    enter = ui.input(|input| input.key_pressed(egui::Key::Enter));
                    if let Some(at) = editor.time_in(bookmark.length_ms) {
                        action = Some(EditorAction::Seek(at));
                    }
                }
                if ui
                    .add_enabled(now_ms.is_some(), egui::Button::new("Now"))
                    .on_hover_text("Use the time the video is at")
                    .clicked()
                {
                    if let Some(now) = now_ms {
                        editor.set_ms(now.clamp(0, bookmark.length_ms.max(0)));
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let done = ui.add(
                        egui::Button::new(
                            RichText::new("Done")
                                .strong()
                                .color(Color32::from_rgb(22, 18, 12)),
                        )
                        .fill(ACCENT),
                    );
                    let remove = ui.button("Remove").clicked();
                    let name = ui.add(
                        crate::stream_widgets::field(
                            ui,
                            egui::TextEdit::singleline(&mut editor.name),
                        )
                        .id_salt(("bookmark-name", editor.id))
                        .hint_text("Name (optional)")
                        .char_limit(MAX_NAME)
                        .desired_width(f32::INFINITY),
                    );
                    if std::mem::take(&mut editor.focus) {
                        name.request_focus();
                    }
                    enter |=
                        name.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
                    if remove {
                        let id = editor.id;
                        store.change(|book| book.remove(id));
                        action = Some(EditorAction::Removed);
                    } else if (done.clicked() || enter) && editor.save(store, bookmark.length_ms) {
                        action = Some(EditorAction::Saved);
                    } else if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
                        action = Some(EditorAction::Cancelled);
                    }
                });
            });
            if editor.error || !lists.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    if editor.error {
                        ui.label(
                            RichText::new("Enter a time like 1:20.")
                                .small()
                                .color(ERROR),
                        );
                    }
                    if !lists.is_empty() {
                        ui.label(RichText::new("In lists").small().color(SOFT_TEXT));
                    }
                    for list in &lists {
                        let mut on = editor.lists.contains(&list.id);
                        if ui.checkbox(&mut on, &list.name).changed() {
                            editor.lists.retain(|id| *id != list.id);
                            if on {
                                editor.lists.push(list.id);
                            }
                        }
                    }
                });
            }
        });
    let rect = frame.response.rect;
    ui.painter().rect_filled(
        egui::Rect::from_min_size(rect.min, egui::vec2(3.0, rect.height())),
        0.0,
        MARK,
    );
    action
}

fn group_header(ui: &mut egui::Ui, boss: &str, count: usize) {
    egui::Frame::new()
        .fill(HEADER)
        .inner_margin(egui::Margin::symmetric(10, 5))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new(boss).strong().color(TEXT));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new(counted(count, "bookmark")).color(MUTED));
                });
            });
        });
}

fn counted(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum From {
    #[default]
    All,
    Guild,
    Rwf,
}

impl From {
    const ALL: [(Self, &'static str); 3] = [
        (Self::All, "All"),
        (Self::Guild, "Our guild"),
        (Self::Rwf, "RWF Guilds"),
    ];

    fn keeps(self, bookmark: &Bookmark) -> bool {
        match self {
            Self::All => true,
            Self::Guild => !bookmark.is_rwf(),
            Self::Rwf => bookmark.is_rwf(),
        }
    }
}

/// A list's name being typed: a new list (`None`) or one being renamed.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ListEdit {
    id: Option<u64>,
    name: String,
    focus: bool,
}

/// The book as the page last copied it, and how many bookmarks each list
/// holds, so neither is worked out again on every frame.
struct Shown {
    revision: u64,
    book: std::rc::Rc<Book>,
    counts: Vec<usize>,
}

#[derive(Default)]
pub struct BookmarksUi {
    /// The list open; `None` shows every bookmark.
    list: Option<u64>,
    from: From,
    editing: Option<Editor>,
    list_edit: Option<ListEdit>,
    confirm_delete: Option<u64>,
    shown: Option<Shown>,
    /// How tall a row drew last frame, for the rows scrolled out of view.
    row_height: Option<f32>,
}

impl BookmarksUi {
    fn keeps(&self, bookmark: &Bookmark) -> bool {
        self.list.is_none_or(|list| bookmark.lists.contains(&list)) && self.from.keeps(bookmark)
    }

    /// Draws the page. Returns the bookmark the member asked to watch.
    pub fn draw(&mut self, ui: &mut egui::Ui, store: &Store) -> Option<Bookmark> {
        if !store.ready() {
            ui.label(RichText::new("Loading bookmarks…").color(MUTED));
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(100));
            return None;
        }
        if let Some((revision, book)) =
            store.newer_than(self.shown.as_ref().map(|shown| shown.revision))
        {
            let counts = book
                .lists
                .iter()
                .map(|list| book.count_in(list.id))
                .collect();
            self.shown = Some(Shown {
                revision,
                book: std::rc::Rc::new(book),
                counts,
            });
        }
        let Some(shown) = &self.shown else {
            return None;
        };
        let (book, counts) = (std::rc::Rc::clone(&shown.book), shown.counts.clone());
        let book = &*book;
        if self
            .list
            .is_some_and(|list| !book.lists.iter().any(|entry| entry.id == list))
        {
            self.list = None;
        }
        let mut watch = None;
        let height = ui.available_height().max(240.0);
        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(LISTS_WIDTH, height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(LISTS_WIDTH);
                    self.draw_lists(ui, store, book, &counts);
                },
            );
            ui.add_space(8.0);
            let width = ui.available_width().max(320.0);
            ui.allocate_ui_with_layout(
                egui::vec2(width, height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(width);
                    watch = self.draw_bookmarks(ui, store, book);
                },
            );
        });
        watch
    }

    fn draw_lists(&mut self, ui: &mut egui::Ui, store: &Store, book: &Book, counts: &[usize]) {
        egui::Frame::new()
            .fill(PANEL)
            .corner_radius(5.0)
            .inner_margin(egui::Margin::same(10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("LISTS").small().strong().color(MUTED));
                if list_row(
                    ui,
                    0,
                    "All bookmarks",
                    book.bookmarks.len(),
                    self.list.is_none(),
                    false,
                ) == Some(ListAction::Open)
                {
                    self.list = None;
                }
                for (index, list) in book.lists.iter().enumerate() {
                    if self.confirm_delete == Some(list.id) {
                        self.draw_delete(ui, store, list);
                        continue;
                    }
                    if self
                        .list_edit
                        .as_ref()
                        .is_some_and(|edit| edit.id == Some(list.id))
                    {
                        self.draw_list_edit(ui, store);
                        continue;
                    }
                    let on = self.list == Some(list.id);
                    let count = counts.get(index).copied().unwrap_or(0);
                    match list_row(ui, list.id, &list.name, count, on, true) {
                        Some(ListAction::Open) => self.list = Some(list.id),
                        Some(ListAction::Rename) => {
                            self.confirm_delete = None;
                            self.list_edit = Some(ListEdit {
                                id: Some(list.id),
                                name: list.name.clone(),
                                focus: true,
                            });
                        }
                        Some(ListAction::Delete) => {
                            self.list_edit = None;
                            self.confirm_delete = Some(list.id);
                        }
                        None => {}
                    }
                }
                if self
                    .list_edit
                    .as_ref()
                    .is_some_and(|edit| edit.id.is_none())
                {
                    self.draw_list_edit(ui, store);
                } else {
                    ui.add_space(4.0);
                    if ui
                        .add_sized(
                            egui::vec2(ui.available_width(), 30.0),
                            egui::Button::new("+ New list"),
                        )
                        .clicked()
                    {
                        self.confirm_delete = None;
                        self.list_edit = Some(ListEdit {
                            id: None,
                            name: String::new(),
                            focus: true,
                        });
                    }
                }
            });
    }

    fn draw_list_edit(&mut self, ui: &mut egui::Ui, store: &Store) {
        let Some(edit) = &mut self.list_edit else {
            return;
        };
        let mut done = false;
        let mut cancel = false;
        // The name, then Cancel and Save at the right, as in a bookmark's form.
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().interact_size.y = 28.0;
                let save = ui.add(
                    egui::Button::new(
                        RichText::new("Save")
                            .strong()
                            .color(Color32::from_rgb(22, 18, 12)),
                    )
                    .fill(ACCENT),
                );
                cancel = ui.button("Cancel").clicked();
                let field = ui.add(
                    crate::stream_widgets::field(ui, egui::TextEdit::singleline(&mut edit.name))
                        .id_salt(("bookmark-list-name", edit.id))
                        .hint_text("List name")
                        .char_limit(MAX_LIST_NAME)
                        .desired_width(f32::INFINITY),
                );
                if std::mem::take(&mut edit.focus) {
                    field.request_focus();
                }
                done = save.clicked()
                    || (field.lost_focus()
                        && ui.input(|input| input.key_pressed(egui::Key::Enter)));
            });
        });
        if done && !edit.name.trim().is_empty() {
            let (id, name) = (edit.id, edit.name.clone());
            let opened = store
                .change(|book| match id {
                    Some(id) => {
                        book.rename_list(id, &name);
                        Some(id)
                    }
                    None => book.add_list(&name),
                })
                .flatten();
            if id.is_none() {
                self.list = opened.or(self.list);
            }
            self.list_edit = None;
        } else if cancel {
            self.list_edit = None;
        }
    }

    /// YouTube asks before it deletes a playlist; so does this.
    fn draw_delete(&mut self, ui: &mut egui::Ui, store: &Store, list: &List) {
        egui::Frame::new()
            .fill(Color32::from_rgb(45, 39, 31))
            .stroke(egui::Stroke::new(1.0_f32, Color32::from_rgb(73, 61, 43)))
            .corner_radius(5.0)
            .inner_margin(egui::Margin::same(8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("Delete \"{}\"? Bookmarks are kept.", list.name))
                            .color(TEXT),
                    )
                    .wrap(),
                );
                ui.horizontal(|ui| {
                    let delete = egui::Button::new(
                        RichText::new("Delete list")
                            .strong()
                            .color(Color32::from_rgb(22, 18, 12)),
                    )
                    .fill(ERROR);
                    if ui.add(delete).clicked() {
                        let id = list.id;
                        store.change(|book| book.delete_list(id));
                        if self.list == Some(id) {
                            self.list = None;
                        }
                        self.confirm_delete = None;
                    }
                    if ui.button("Cancel").clicked() {
                        self.confirm_delete = None;
                    }
                });
            });
    }

    fn draw_bookmarks(
        &mut self,
        ui: &mut egui::Ui,
        store: &Store,
        book: &Book,
    ) -> Option<Bookmark> {
        let title = self
            .list
            .and_then(|id| book.lists.iter().find(|list| list.id == id))
            .map_or("All bookmarks", |list| list.name.as_str());
        let in_list: Vec<&Bookmark> = book
            .bookmarks
            .iter()
            .filter(|bookmark| self.list.is_none_or(|list| bookmark.lists.contains(&list)))
            .collect();
        ui.horizontal(|ui| {
            ui.label(RichText::new(title).size(18.0).strong().color(TEXT));
            let shown = in_list.iter().filter(|b| self.from.keeps(b)).count();
            ui.label(RichText::new(counted(shown, "bookmark")).color(MUTED));
            // Only when a change could not be sent; it is kept on this computer.
            let waiting = match store.sent() {
                Sent::Waiting => Some("Saved on this computer. Brick keeps trying."),
                Sent::Refused => Some(
                    "Saved on this computer. The server did not take it. \
                     Brick sends it again with your next change.",
                ),
                Sent::Settled | Sent::Sending => None,
            };
            if let Some(why) = waiting {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new("Not synced").small().color(MUTED))
                        .on_hover_text(why);
                });
            }
        });
        ui.add_space(4.0);
        egui::Frame::new()
            .fill(PANEL)
            .corner_radius(5.0)
            .inner_margin(egui::Margin::same(2))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    for (choice, label) in From::ALL {
                        let count = in_list.iter().filter(|b| choice.keeps(b)).count();
                        let text = RichText::new(format!("{label} {count}")).small();
                        if ui
                            .add(egui::Button::selectable(self.from == choice, text))
                            .clicked()
                        {
                            self.from = choice;
                        }
                    }
                });
            });
        ui.add_space(6.0);
        let shown: Vec<&Bookmark> = in_list
            .into_iter()
            .filter(|bookmark| self.keeps(bookmark))
            .collect();
        if shown.is_empty() {
            egui::Frame::new()
                .fill(PANEL)
                .corner_radius(5.0)
                .inner_margin(egui::Margin::symmetric(12, 24))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.vertical_centered(|ui| {
                        ui.label(RichText::new("No bookmarks yet.").color(MUTED));
                    });
                });
            return None;
        }
        let mut bosses: Vec<&str> = Vec::new();
        for bookmark in &shown {
            if !bosses.contains(&bookmark.boss.as_str()) {
                bosses.push(&bookmark.boss);
            }
        }
        let mut watch = None;
        let mut row_height = None;
        egui::ScrollArea::vertical()
            .id_salt("bookmarks-page")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for boss in bosses {
                    let rows: Vec<&&Bookmark> = shown.iter().filter(|b| b.boss == boss).collect();
                    egui::Frame::new()
                        .fill(PANEL)
                        .corner_radius(5.0)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = 0.0;
                            group_header(ui, boss, rows.len());
                            for bookmark in rows {
                                let editing =
                                    self.editing.as_mut().filter(|form| form.id == bookmark.id);
                                // A row scrolled out of view only keeps its
                                // place: a long book is not laid out whole.
                                if let (None, Some(height)) = (&editing, self.row_height) {
                                    let place = egui::Rect::from_min_size(
                                        ui.cursor().min,
                                        egui::vec2(ui.available_width(), height),
                                    );
                                    if !ui.is_rect_visible(place) {
                                        ui.allocate_space(place.size());
                                        continue;
                                    }
                                }
                                match editing {
                                    Some(form) => {
                                        if let Some(EditorAction::Saved | EditorAction::Cancelled) =
                                            editor(ui, form, bookmark, store, None)
                                        {
                                            self.editing = None;
                                        }
                                    }
                                    None => {
                                        let top = ui.cursor().min.y;
                                        match wide_row(ui, bookmark, &book.lists) {
                                            Some(RowAction::Open) => {
                                                watch = Some((*bookmark).clone());
                                            }
                                            Some(RowAction::Edit) => {
                                                self.editing = Some(Editor::open(bookmark));
                                            }
                                            Some(RowAction::Remove) => {
                                                let id = bookmark.id;
                                                store.change(|book| book.remove(id));
                                            }
                                            None => {}
                                        }
                                        row_height = Some(ui.cursor().min.y - top);
                                    }
                                }
                            }
                        });
                    ui.add_space(8.0);
                }
            });
        if row_height.is_some() {
            self.row_height = row_height;
        }
        watch
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListAction {
    Open,
    Rename,
    Delete,
}

/// A list in the side column. Every list the member made has Rename and
/// Delete behind its "•••" button.
fn list_row(
    ui: &mut egui::Ui,
    id: u64,
    name: &str,
    count: usize,
    selected: bool,
    editable: bool,
) -> Option<ListAction> {
    let mut action = None;
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 32.0), egui::Sense::click());
    crate::stream_widgets::member_background(ui, rect, &response, selected);
    let mut inner = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect.shrink2(egui::vec2(8.0, 0.0)))
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    if editable {
        let button = inner
            .add(
                egui::Button::new(RichText::new("•••").strong().color(SOFT_TEXT))
                    .frame_when_inactive(false),
            )
            .on_hover_text("Rename or delete");
        egui::Popup::menu(&button)
            .id(inner.id().with(("list-more", id)))
            .close_behavior(egui::PopupCloseBehavior::CloseOnClick)
            .show(|ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                if ui.button("Rename").clicked() {
                    action = Some(ListAction::Rename);
                }
                if ui.button("Delete").clicked() {
                    action = Some(ListAction::Delete);
                }
            });
    }
    inner.label(RichText::new(count.to_string()).color(MUTED));
    inner.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.add(egui::Label::new(RichText::new(name).color(TEXT)).truncate());
    });
    if action.is_none() && response.clicked() {
        action = Some(ListAction::Open);
    }
    action
}

/// One bookmark across the Bookmarks page.
fn wide_row(ui: &mut egui::Ui, bookmark: &Bookmark, lists: &[List]) -> Option<RowAction> {
    clickable_row(ui, bookmark, false, egui::Margin::symmetric(12, 7), |ui| {
        let mut action = None;
        ui.style_mut().interaction.selectable_labels = false;
        ui.horizontal(|ui| {
            ui.add_sized(
                egui::vec2(40.0, 18.0),
                egui::Label::new(RichText::new(clock(bookmark.at_ms)).strong().color(MARK)),
            );
            // The columns are as wide on every row, whichever lists a
            // bookmark is in, so the raiders line up down the page.
            let rest = ui.available_width();
            let half = (rest * 0.5).max(120.0);
            let lists_width = (rest * 0.2).max(60.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                action = more(ui, bookmark);
                let names: Vec<&str> = lists
                    .iter()
                    .filter(|list| bookmark.lists.contains(&list.id))
                    .map(|list| list.name.as_str())
                    .collect();
                if !names.is_empty() {
                    ui.add_space(8.0);
                    ui.allocate_ui_with_layout(
                        egui::vec2(lists_width, 18.0),
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(names.join(", ")).small().color(SOFT_TEXT),
                                )
                                .truncate(),
                            )
                            .on_hover_text(names.join(", "));
                        },
                    );
                }
                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(half, 34.0),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_width(half);
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.add(
                                egui::Label::new(RichText::new(bookmark.label()).color(TEXT))
                                    .truncate(),
                            );
                            ui.label(RichText::new(pull_line(bookmark)).small().color(MUTED));
                        },
                    );
                    raider(ui, bookmark);
                });
            });
        });
        action
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bookmarks::sample;

    fn texts(ctx: &egui::Context, draw: impl FnMut(&mut egui::Ui)) -> Vec<String> {
        placed(ctx, draw)
            .into_iter()
            .map(|(text, _)| text)
            .collect()
    }

    /// Every text drawn, with where its left edge is.
    fn placed(ctx: &egui::Context, mut draw: impl FnMut(&mut egui::Ui)) -> Vec<(String, f32)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, f32)>) {
            match shape {
                egui::Shape::Text(text) => out.push((text.galley.text().to_owned(), text.pos.x)),
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| walk(shape, out)),
                _ => {}
            }
        }
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 900.0),
            )),
            ..Default::default()
        };
        let output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show_inside(ui, |ui| draw(ui));
        });
        let mut out = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut out);
        }
        out
    }

    fn store() -> (Store, u64, u64) {
        let store = Store::in_memory();
        let (list, id) = store
            .change(|book| {
                let list = book.add_list("Ula'tek phase 3").unwrap();
                let id = book.add(sample("Phase 2 transition", 134_000)).unwrap();
                book.set_in_list(id, list, true);
                let mut ours = sample("", 0);
                ours.guild_name.clear();
                ours.raider = "Penkek".into();
                ours.role = Some("healer".into());
                ours.source = crate::bookmarks::Source::Guild {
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
                    user_id: "7".into(),
                    provider: "twitch".into(),
                    recording_id: "99".into(),
                };
                book.add(ours);
                (list, id)
            })
            .unwrap();
        (store, list, id)
    }

    #[test]
    fn the_page_shows_every_bookmark_with_its_raider_and_lists() {
        let (store, _, _) = store();
        let mut page = BookmarksUi::default();
        let ctx = egui::Context::default();
        let seen = texts(&ctx, |ui| {
            page.draw(ui, &store);
        });
        for text in [
            "All bookmarks",
            "Ula'tek phase 3",
            "+ New list",
            "Phase 2 transition",
            "Pull 296 at 0:00",
            "Guild stream",
            "Liquid · RWF",
            "Penkek",
            "Our guild",
            "All 2",
            "Our guild 1",
            "RWF Guilds 1",
            "2 bookmarks",
            "•••",
        ] {
            assert!(
                seen.iter().any(|seen| seen == text),
                "missing {text}: {seen:?}"
            );
        }
    }

    #[test]
    fn raiders_line_up_down_the_page_whichever_lists_a_bookmark_is_in() {
        // One bookmark is in a list and shows its name; the other is in none.
        let (store, _, _) = store();
        let mut page = BookmarksUi::default();
        let ctx = egui::Context::default();
        let mut seen = Vec::new();
        for _ in 0..3 {
            seen = placed(&ctx, |ui| {
                page.draw(ui, &store);
            });
        }
        let left = |wanted: &str| {
            seen.iter()
                .find(|(text, _)| text == wanted)
                .map(|(_, x)| *x)
                .unwrap_or_else(|| panic!("missing {wanted}: {seen:?}"))
        };
        assert!((left("Guild stream") - left("Penkek")).abs() <= 0.5);
    }

    #[test]
    fn a_click_anywhere_on_a_row_opens_it_and_the_menu_button_does_not() {
        let bookmark = sample("Phase 2 transition", 83_000);
        let ctx = egui::Context::default();
        // The menu button's glyph is in Brick's fonts.
        let _ = ctx.run_ui(Default::default(), |_| {});
        assert!(ctx.fonts_mut(|fonts| fonts.has_glyphs(&egui::FontId::proportional(13.0), "•••")));
        let more_at = std::cell::Cell::new(egui::Pos2::ZERO);
        let frame = |events: Vec<egui::Event>| {
            let mut action = None;
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 400.0),
                )),
                events,
                ..Default::default()
            };
            let output = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show_inside(ui, |ui| {
                    action = wide_row(ui, &bookmark, &[]);
                });
            });
            for clipped in &output.shapes {
                if let egui::Shape::Text(text) = &clipped.shape {
                    if text.galley.text() == "•••" {
                        more_at
                            .set(egui::Rect::from_min_size(text.pos, text.galley.size()).center());
                    }
                }
            }
            action
        };
        let click = |pos| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Default::default(),
                },
            ]
        };
        frame(vec![]);
        frame(vec![]);
        // On the text, not on a button.
        frame(vec![egui::Event::PointerMoved(egui::pos2(120.0, 30.0))]);
        assert_eq!(frame(click(egui::pos2(120.0, 30.0))), Some(RowAction::Open));
        let more_at = more_at.get();
        assert!(more_at != egui::Pos2::ZERO);
        frame(vec![egui::Event::PointerMoved(more_at)]);
        assert_eq!(frame(click(more_at)), None);
    }

    #[test]
    fn saving_a_form_as_it_opened_leaves_the_bookmark_where_it_was() {
        let store = Store::in_memory();
        let mut moment = sample("", 83_600);
        moment.length_ms = 83_700;
        let id = store.change(|book| book.add(moment).unwrap()).unwrap();
        let read = || store.read(|book| book.get(id).cloned()).flatten().unwrap();
        // The form shows whole seconds; the bookmark keeps its exact time.
        let mut form = Editor::open(&read());
        assert_eq!(form.time, "1:23");
        assert!(form.save(&store, 83_700));
        assert_eq!(read().at_ms, 83_600);
        // A typed time moves it, and the pull's last second is inside the pull.
        form.time = "1:20".into();
        assert!(form.save(&store, 83_700));
        assert_eq!(read().at_ms, 80_000);
        form.time = "1:23".into();
        assert!(form.save(&store, 83_700));
        assert_eq!(read().at_ms, 83_000);
        form.time = "1:24".into();
        assert!(!form.save(&store, 83_700));
        assert!(form.error);
        assert_eq!(read().at_ms, 83_000);
        // "Now" and a dragged mark set the exact moment.
        form.set_ms(41_250);
        assert!(form.save(&store, 83_700));
        assert_eq!(read().at_ms, 41_250);
    }

    #[test]
    fn a_long_book_lays_out_only_the_rows_in_view() {
        let store = Store::in_memory();
        store.change(|book| {
            for index in 0..300 {
                book.add(sample(&format!("Moment {index}"), index * 1000));
            }
        });
        let mut page = BookmarksUi::default();
        let ctx = egui::Context::default();
        let names = |seen: &[String]| {
            seen.iter()
                .filter(|text| text.starts_with("Moment "))
                .count()
        };
        // The first frame measures a row; from the next one the rest only keep their place.
        texts(&ctx, |ui| {
            page.draw(ui, &store);
        });
        let seen = texts(&ctx, |ui| {
            page.draw(ui, &store);
        });
        assert!(names(&seen) > 5 && names(&seen) < 40, "{}", names(&seen));
        assert!(seen.iter().any(|text| text == "300 bookmarks"));
        // The book is copied when it changes, not on every frame.
        let copied = page.shown.as_ref().unwrap().revision;
        texts(&ctx, |ui| {
            page.draw(ui, &store);
        });
        assert_eq!(page.shown.as_ref().unwrap().revision, copied);
        store.change(|book| book.add(sample("One more", 0)));
        let seen = texts(&ctx, |ui| {
            page.draw(ui, &store);
        });
        assert!(seen.iter().any(|text| text == "301 bookmarks"));
    }

    #[test]
    fn the_strip_of_a_new_bookmark_offers_done_and_remove() {
        let (store, _, id) = store();
        let bookmark = store.read(|book| book.get(id).cloned()).flatten().unwrap();
        let mut form = Editor::open(&bookmark);
        let ctx = egui::Context::default();
        let seen = texts(&ctx, |ui| {
            assert_eq!(strip(ui, &mut form, &bookmark, &store, Some(5_000)), None);
        });
        for text in ["Now", "Remove", "Done", "In lists", "Ula'tek phase 3"] {
            assert!(
                seen.iter().any(|seen| seen == text),
                "missing {text}: {seen:?}"
            );
        }
        // The bookmark was saved when it was made, so nothing offers Cancel.
        assert!(!seen.iter().any(|seen| seen == "Cancel" || seen == "Save"));
    }

    #[test]
    fn an_open_list_and_the_source_filter_narrow_the_page() {
        let (store, list, _) = store();
        let mut page = BookmarksUi {
            list: Some(list),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let seen = texts(&ctx, |ui| {
            page.draw(ui, &store);
        });
        assert!(seen.iter().any(|text| text == "Phase 2 transition"));
        assert!(!seen.iter().any(|text| text == "Pull 296 at 0:00"));
        page.from = From::Guild;
        let seen = texts(&ctx, |ui| {
            page.draw(ui, &store);
        });
        assert!(seen.iter().any(|text| text == "No bookmarks yet."));
        // A deleted list falls back to every bookmark.
        store.change(|book| book.delete_list(list));
        page.from = From::All;
        texts(&ctx, |ui| {
            page.draw(ui, &store);
        });
        assert_eq!(page.list, None);
    }

    #[test]
    fn the_form_saves_the_name_time_and_lists_and_refuses_a_bad_time() {
        let (store, list, id) = store();
        let bookmark = store.snapshot().get(id).unwrap().clone();
        let mut form = Editor::open(&bookmark);
        assert_eq!(form.at_ms(), Some(134_000));
        form.name = "Stack point".into();
        form.time = "9:99".into();
        assert!(!form.save(&store, bookmark.length_ms));
        assert!(form.error);
        form.time = "7:30".into();
        assert!(
            !form.save(&store, bookmark.length_ms),
            "past the pull's end"
        );
        form.set_ms(45_000);
        form.lists.clear();
        assert!(form.save(&store, bookmark.length_ms));
        let saved = store.snapshot().get(id).unwrap().clone();
        assert_eq!((saved.name.as_str(), saved.at_ms), ("Stack point", 45_000));
        assert!(saved.lists.is_empty());
        assert_eq!(store.snapshot().count_in(list), 0);
    }
}
