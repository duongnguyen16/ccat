//! The Settings window: its own process (`ccat --ccat-settings [page]`), opened from the launcher, the tray menu and
//! the usage popup. A search box and grouped pages on the left, the page on the right; every change is saved the
//! frame it is made, so running ccat sessions follow within seconds, and what another process saves shows up here.
//! One window at a time: asking again brings the open one to the front (`open_settings`).

mod glyph;
mod insights;
pub(crate) mod providers;

use crate::providers::{antigravity, chatgpt, claude, endpoint, gemini_web, kiro, ollama, Kind};
use crate::{orchestrator, pal, popup_frame, switch, usage, Config, Disk, TierEditor};
use glyph::Glyph;
use eframe::egui::{self, vec2, Align, Align2, FontId, Key, Layout, RichText, Sense, Stroke, TextEdit};
use providers::ProvidersEditor;
use type_scale as ty;

pub(crate) mod type_scale {
    pub const CAPTION: f32 = 12.0;
    pub const DETAIL: f32 = 13.0;
    pub const BODY: f32 = 14.0;
    pub const LABEL: f32 = 15.0;
    pub const SECTION: f32 = 16.0;
    pub const METRIC: f32 = 20.0;
    pub const TITLE: f32 = 24.0;
    pub const MONO: f32 = 13.0;
}

use std::{path::PathBuf, time::Duration};

/// The window's title, which is also how a second request finds the first (see `win::raise`).
pub(crate) const TITLE: &str = "ccat Settings";
/// The title of this process's window.
pub(crate) fn window_title() -> String {
    TITLE.to_string()
}
const NAV_W: f32 = 232.0;
/// The window's top strip, free of content: it drags the window, and the close button sits in its corner.
const TOP_STRIP: f32 = 48.0;
const CLOSE: f32 = 30.0;
/// Kept free at the pane's right, so switches and percentages never touch the scrollbar.
const SCROLL_GAP: f32 = 7.0;

#[derive(Clone, Debug, PartialEq)]
enum Page {
    Models,
    Projects,
    Orchestrator,
    Routing,
    /// ccat's tiers served to other apps (see `gateway`).
    Gateway,
    /// Automatic 5-hour quota warm-up scheduler (see `warmup`).
    Schedule,
    Tokens,
    Display,
    Backup,
    About,
    Dashboard,
    Analytics,
    History,
    Claude,
    Antigravity,
    ChatGpt,
    Ollama,
    GeminiWeb,
    Kiro,
    OpenCode(usize),
    /// A custom endpoint: its index in `Config::providers`.
    Endpoint(usize),
    /// Not a page: the sidebar's "Add endpoint", which makes one and goes to it.
    Add,
}

#[derive(Clone, Copy, PartialEq)]
enum Group {
    General,
    Insights,
    Providers,
}

/// One sidebar entry.
struct Item {
    group: Group,
    page: Page,
    label: String,
    glyph: Glyph,
    /// The provider is turned off.
    off: bool,
}

/// The sidebar's entries for `cfg`: the settings pages, then Claude, the built-in providers and each endpoint.
fn items(cfg: &Config) -> Vec<Item> {
    let item = |group, page, label: &str, glyph, off| Item { group, page, label: label.into(), glyph, off };
    let general = |page, label: &str, glyph| item(Group::General, page, label, glyph, false);
    let mut v = vec![
        general(Page::Models, "Models & tiers", Glyph::Sliders),
        general(Page::Projects, "Projects", Glyph::Folder),
        general(Page::Orchestrator, "Orchestrator", Glyph::Route),
        general(Page::Routing, "Routing", Glyph::Route),
        general(Page::Gateway, "Gateway", Glyph::Link),
        general(Page::Schedule, "Quota schedule", Glyph::Clock),
        general(Page::Tokens, "Token saving", Glyph::Leaf),
        general(Page::Display, "Display", Glyph::Monitor),
        general(Page::Backup, "Backup & restore", Glyph::Clock),
        general(Page::About, "About", Glyph::Info),
        item(Group::Insights, Page::Dashboard, "Dashboard", Glyph::Dashboard, false),
        item(Group::Insights, Page::Analytics, "Analytics", Glyph::Bars, false),
        item(Group::Insights, Page::History, "History", Glyph::Clock, false),
    ];
    let provider = |page, label: &str, glyph, off| item(Group::Providers, page, label, glyph, off);
    let mut provs = vec![provider(Page::Claude, "Claude", Glyph::Claude, cfg.claude_off)];
    for (kind, page, glyph) in [
        (Kind::Antigravity, Page::Antigravity, Glyph::Antigravity),
        (Kind::ChatGpt, Page::ChatGpt, Glyph::ChatGpt),
        (Kind::Ollama, Page::Ollama, Glyph::Ollama),
        (Kind::GeminiWeb, Page::GeminiWeb, Glyph::GeminiWeb),
        (Kind::Kiro, Page::Kiro, Glyph::Kiro),
    ] {
        if let Some(p) = cfg.providers.iter().find(|p| p.kind() == kind) {
            provs.push(provider(page, crate::providers::label(&p.name), glyph, p.disabled));
        }
    }
    for (i, p) in cfg.providers.iter().enumerate().filter(|(_, p)| p.kind() == Kind::OpenCode) {
        provs.push(provider(Page::OpenCode(i), &p.name, Glyph::Terminal, p.disabled));
    }
    for (i, p) in cfg.providers.iter().enumerate().filter(|(_, p)| p.kind() == Kind::Endpoint) {
        provs.push(provider(Page::Endpoint(i), &p.name, Glyph::Link, p.disabled));
    }
    provs.sort_by_key(|it| it.off);
    v.extend(provs);
    v.push(provider(Page::Add, "Add endpoint", Glyph::Plus, false));
    v
}

/// The entries whose label has `query` in it, whatever the case; all of them for an empty query.
fn filter<'a>(items: &'a [Item], query: &str) -> Vec<&'a Item> {
    let q = query.trim().to_lowercase();
    items.iter().filter(|i| q.is_empty() || i.label.to_lowercase().contains(&q)).collect()
}

impl Page {
    /// The page a command-line argument names: a sidebar label, or its first word ("models", "token").
    fn parse(arg: &str, cfg: &Config) -> Option<Page> {
        let a = arg.trim().to_lowercase();
        let a = match a.as_str() {
            "chatgpt" => "codex".to_string(), // the page's old name
            "schedule" | "5h" => "quota".to_string(),
            _ => a,
        };
        items(cfg).into_iter().filter(|i| i.page != Page::Add).find(|i| {
            let label = i.label.to_lowercase();
            label == a || label.split_whitespace().next() == Some(a.as_str())
        }).map(|i| i.page)
    }
}

// ---------------------------------------------------------------- widgets

/// The Settings look, for `ui` and what it holds: buttons and fields are borderless rounded fills (a field shows a blue
/// outline only while it has focus), and bigger than the launcher's. Dropdown panels are their own layer, so they call
/// this themselves.
pub(crate) fn style(ui: &mut egui::Ui) {
    let p = pal(ui);
    let style = ui.style_mut();
    style.spacing.button_padding = vec2(11.0, 5.0);
    style.spacing.interact_size.y = 31.0;
    use egui::TextStyle;
    for (kind, size) in [
        (TextStyle::Heading, ty::TITLE),
        (TextStyle::Body, ty::BODY),
        (TextStyle::Button, ty::BODY),
        (TextStyle::Small, ty::CAPTION),
    ] {
        style.text_styles.insert(kind, FontId::proportional(size));
    }
    style.text_styles.insert(TextStyle::Monospace, FontId::monospace(ty::MONO));
    let v = &mut style.visuals;
    v.extreme_bg_color = p.field;
    // The line egui draws between the side panel and the central panel.
    v.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, p.vsep);
    v.selection.stroke = egui::Stroke::new(1.0, p.blue.gamma_multiply(0.75));
    let hover = p.btn_hover;
    for (w, fill) in [(&mut v.widgets.inactive, p.btn), (&mut v.widgets.hovered, hover), (&mut v.widgets.active, hover), (&mut v.widgets.open, hover)] {
        w.bg_fill = fill;
        w.weak_bg_fill = fill;
        w.bg_stroke = egui::Stroke::NONE;
        w.corner_radius = egui::CornerRadius::same(8);
    }
}

/// Draws a disclosure arrow that stays available with any UI font.
pub(crate) fn chevron(ui: &egui::Ui, center: egui::Pos2, points_right: bool) {
    let points = if points_right {
        [vec2(-2.0, -4.0), vec2(2.0, 0.0), vec2(-2.0, 4.0)]
    } else {
        [vec2(-4.0, -2.0), vec2(0.0, 2.0), vec2(4.0, -2.0)]
    };
    ui.painter().add(egui::Shape::line(
        points.map(|point| center + point).to_vec(),
        Stroke::new(1.4, pal(ui).muted),
    ));
}

/// A regular text button: a grey rounded fill, no border.
pub(crate) fn button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    ui.add(egui::Button::new(RichText::new(text).size(ty::BODY)))
}

/// The page's main action: the same button on a stronger fill.
pub(crate) fn primary_button(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let p = pal(ui);
    ui.scope(|ui| {
        let w = &mut ui.visuals_mut().widgets;
        w.inactive.weak_bg_fill = p.strong;
        w.hovered.weak_bg_fill = p.strong.lerp_to_gamma(p.fg, 0.12);
        w.active.weak_bg_fill = w.hovered.weak_bg_fill;
        button(ui, text)
    })
    .inner
}

/// Set while a `select` is open, and read (and cleared) once a frame: Esc then closes the list before the window.
const SELECT_OPEN: &str = "settings-select-open";

/// Whether a `select` was open in the last frame (see `SELECT_OPEN`).
fn select_open(ctx: &egui::Context) -> bool {
    ctx.data_mut(|d| d.remove_temp::<bool>(egui::Id::new(SELECT_OPEN))).unwrap_or(false)
}

/// A choice field: a rounded fill showing the current option's label with a chevron; a click opens a floating panel
/// under it, right-aligned, whose rows are the `options` (the current one on a lighter fill with a blue check). Esc and a
/// click elsewhere close it. Returns the option picked this frame.
pub(crate) fn select<T: PartialEq + Clone>(ui: &mut egui::Ui, id: &str, width: f32, options: &[(String, T)], cur: &T) -> Option<T> {
    let p = pal(ui);
    let open_id = ui.make_persistent_id(("select", id));
    let mut open = ui.data(|d| d.get_temp::<bool>(open_id)).unwrap_or(false);
    let label = options.iter().find(|(_, v)| v == cur).map_or("", |(l, _)| l.as_str());
    let resp = crate::field_btn(ui, width, label, false, false);
    if resp.clicked() {
        open = !open;
    }
    let mut chosen = None;
    if open {
        ui.ctx().data_mut(|d| d.insert_temp(egui::Id::new(SELECT_OPEN), true));
        let panel_w = width.max(130.0);
        let area = egui::Area::new(open_id.with("panel"))
            .order(egui::Order::Foreground)
            .fixed_pos(resp.rect.right_bottom() + vec2(0.0, 4.0))
            .pivot(Align2::RIGHT_TOP)
            .constrain(true)
            .show(ui.ctx(), |ui| {
                popup_frame(p).show(ui, |ui| {
                    style(ui);
                    ui.set_width(panel_w - 16.0);
                    ui.spacing_mut().item_spacing.y = 2.0;
                    for (label, v) in options {
                        if crate::pick_row(ui, v == cur, label, false, "").clicked() {
                            chosen = Some(v.clone());
                        }
                    }
                });
            });
        let outside = ui.input(|i| i.pointer.any_click() && i.pointer.interact_pos().is_some_and(|at| !area.response.rect.contains(at) && !resp.rect.contains(at)));
        if outside || chosen.is_some() || ui.input(|i| i.key_pressed(Key::Escape)) {
            open = false;
        }
    }
    ui.data_mut(|d| d.insert_temp(open_id, open));
    chosen.filter(|v| v != cur)
}

/// A page or provider name, big: what the headings are made of.
pub(crate) fn title(text: &str) -> RichText {
    RichText::new(text).family(crate::anthropic_display()).size(ty::TITLE)
}

fn heading(ui: &mut egui::Ui, text: &str) {
    ui.label(title(text));
    ui.add_space(8.0);
}

/// Groups related rows on the same surface, with a thin divider between adjacent rows.
pub(crate) fn group<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui, &mut Cards) -> R) -> R {
    let mut cards = Cards { any: false };
    let result = ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        add(ui, &mut cards)
    }).inner;
    if cards.any {
        ui.add_space(12.0);
    }
    result
}

pub(crate) struct Cards {
    any: bool,
}

impl Cards {
    pub(crate) fn item<R>(&mut self, ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
        if self.any {
            let (divider, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
            ui.painter().hline(divider.x_range(), divider.center().y, Stroke::new(1.0, pal(ui).hsep));
        }
        self.any = true;
        egui::Frame::new().inner_margin(egui::Margin::symmetric(0, 6)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 4.0;
            add(ui)
        }).inner
    }

    pub(crate) fn setting(&mut self, ui: &mut egui::Ui, title: &str, desc: &str, control: impl FnOnce(&mut egui::Ui)) {
        self.setting_w(ui, title, desc, SETTING_W, control);
    }

    pub(crate) fn setting_w(&mut self, ui: &mut egui::Ui, title: &str, desc: &str, control_w: f32, control: impl FnOnce(&mut egui::Ui)) {
        self.item(ui, |ui| setting_row(ui, title, desc, control_w, control));
    }
}

/// A titled paragraph of grey text under the rows.
fn paragraph(ui: &mut egui::Ui, head: &str, text: &str) {
    let p = pal(ui);
    ui.add_space(6.0);
    if !head.is_empty() {
        ui.label(RichText::new(head).size(ty::SECTION).color(p.fg));
        ui.add_space(3.0);
    }
    ui.add(egui::Label::new(RichText::new(text).size(ty::DETAIL).color(p.subtle)).wrap());
}

/// The usual width of a setting's control column.
pub(crate) const SETTING_W: f32 = 200.0;

/// One setting's row: its title and a grey description on the left, the control right-aligned in a `control_w` column.
fn setting_row(ui: &mut egui::Ui, title: &str, desc: &str, control_w: f32, control: impl FnOnce(&mut egui::Ui)) {
    let p = pal(ui);
    let w = ui.available_width();
    if w < control_w + 180.0 {
        ui.label(RichText::new(title).size(ty::LABEL).color(p.fg));
        if !desc.is_empty() {
            ui.label(RichText::new(desc).size(ty::DETAIL).color(p.muted));
        }
        ui.with_layout(Layout::right_to_left(Align::Center), control);
        return;
    }
    let text_w = w - control_w - 24.0;
    let t = ui.painter().layout(title.to_string(), FontId::proportional(ty::LABEL), p.fg, text_w);
    let d = (!desc.is_empty()).then(|| ui.painter().layout(desc.to_string(), FontId::proportional(ty::DETAIL), p.muted, text_w));
    let (th, dh) = (t.size().y, d.as_ref().map_or(0.0, |d| d.size().y + 3.0));
    let (rect, _) = ui.allocate_exact_size(vec2(w, (th + dh).max(32.0)), Sense::hover());
    ui.painter().galley(rect.min + vec2(0.0, 0.0), t, p.fg);
    if let Some(d) = d {
        ui.painter().galley(rect.min + vec2(0.0, th + 3.0), d, p.subtle);
    }
    let at = egui::Rect::from_min_max(egui::pos2(rect.right() - control_w, rect.top()), rect.right_bottom());
    ui.scope_builder(egui::UiBuilder::new().max_rect(at).layout(Layout::right_to_left(Align::Center)), control);
}

/// A sidebar row: the selected one is a filled, rounded row.
fn nav_item(ui: &mut egui::Ui, logos: &mut glyph::Logos, text: &str, glyph: Glyph, selected: bool, off: bool) -> egui::Response {
    let p = pal(ui);
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::click());
    if selected {
        ui.painter().rect_filled(rect, 7.0, p.hover);
    } else if resp.hovered() {
        ui.painter().rect_filled(rect, 7.0, p.hover.gamma_multiply(0.5));
    }
    let color = if selected || !off { p.fg } else { p.muted };
    let right = if off { 38.0 } else { 10.0 };
    // The icon and the label share the row's centre line, whatever the font's metrics.
    let at = rect.left_center() + vec2(20.0, 0.0);
    if !logos.paint(ui, at, 18.0, glyph, color, if selected || !off { 1.0 } else { 0.45 }) {
        glyph::paint(ui.painter(), at, glyph, color);
    }
    ui.painter().with_clip_rect(rect.with_max_x(rect.right() - right)).text(rect.left_center() + vec2(40.0, 0.0), Align2::LEFT_CENTER, text, FontId::proportional(ty::BODY), color);
    if off {
        ui.painter().text(rect.right_center() - vec2(10.0, 0.0), Align2::RIGHT_CENTER, "off", FontId::proportional(ty::CAPTION), p.subtle);
    }
    resp
}

// ---------------------------------------------------------------- the window

struct Settings {
    cfg: Config,
    /// The config file as this window last read or wrote it, so `save` writes back only what this window changed.
    loaded: serde_json::Value,
    disk: Disk,
    page: Page,
    sidebar_backdrop: bool,
    query: String,
    no_effort_input: String,
    tiers: TierEditor,
    providers: ProvidersEditor,
    /// `usage.json` as the provider pages' limits blocks show it.
    feed: usage::Feed,
    /// The Dashboard, Analytics and History pages' log and filters.
    insights: insights::Insights,
    /// The logo at the top of the sidebar, loaded on first draw.
    logo: Option<egui::TextureHandle>,
    /// The providers' logos in the sidebar.
    logos: glyph::Logos,
    backup_msg: String,
    backup_err: bool,
    pending_import: Option<PathBuf>,
    pending_files: usize,
    imported: bool,
    warmup_time_input: String,
    warmup_msg: String,
    warmup_err: bool,
    warmup_rx: Option<std::sync::mpsc::Receiver<Vec<(String, Result<String, String>)>>>,
}

impl Settings {
    fn new(cfg: Config, loaded: serde_json::Value, sidebar_backdrop: bool) -> Self {
        Self { cfg, loaded, disk: Disk::new(), page: Page::Models, sidebar_backdrop, query: String::new(), no_effort_input: String::new(), tiers: TierEditor::default(), providers: ProvidersEditor::default(), feed: usage::Feed::new(), insights: insights::Insights::new(), logo: None, logos: Default::default(), backup_msg: String::new(), backup_err: false, pending_import: None, pending_files: 0, imported: false, warmup_time_input: String::new(), warmup_msg: String::new(), warmup_err: false, warmup_rx: None }
    }

    /// Takes in what another process saved (the launcher, a second Settings, a session's model switch), unless
    /// something is being edited here: then it waits.
    fn sync(&mut self, busy: bool) {
        if self.disk.changed(busy) {
            if let Some((cfg, loaded)) = crate::reload(&self.cfg, &self.loaded) {
                (self.cfg, self.loaded) = (cfg, loaded);
            }
        }
    }

    fn save(&mut self) {
        crate::profiles::sync(&crate::profiles::dir(), &self.cfg);
        if let Err(e) = crate::save(&self.cfg, &self.loaded) {
            eprintln!("ccat: could not save settings: {e}");
        }
        // What's on disk now: the next save only writes what changes after this.
        self.loaded = serde_json::to_value(&self.cfg).unwrap_or_default();
    }

    fn go(&mut self, page: Page) {
        self.tiers.pick = None; // a picker left open would keep Esc from closing the window
        self.page = match page {
            Page::Add => Page::Endpoint(self.providers.add(&mut self.cfg)),
            p => p,
        };
    }

    fn layout(&mut self, ui: &mut egui::Ui, frame: &eframe::Frame) {
        style(ui);
        let p = pal(ui);
        egui::Panel::top("settings-title")
            .exact_size(TOP_STRIP)
            .resizable(false)
            .frame(egui::Frame::new().fill(p.surface))
            .show(ui, |ui| {
                let (strip, _) = ui.allocate_exact_size(vec2(ui.available_width(), TOP_STRIP), Sense::hover());
                let logo = self.logo.get_or_insert_with(|| usage::icon_texture(ui.ctx()));
                let icon = egui::Rect::from_center_size(strip.left_center() + vec2(28.0, 0.0), vec2(23.0, 23.0));
                egui::Image::new(&*logo).paint_at(ui, icon);
                ui.painter().text(strip.left_center() + vec2(49.0, 0.0), Align2::LEFT_CENTER, "Settings",
                    FontId::new(ty::SECTION, crate::anthropic_display()), p.fg);
                ui.painter().hline(strip.x_range(), strip.bottom() - 0.5, Stroke::new(1.0, p.vsep));
                drag_window(ui, strip.with_max_x(strip.right() - 50.0), "settings-drag");
            });
        let sidebar = if self.sidebar_backdrop {
            egui::Color32::from_rgba_unmultiplied(p.side.r(), p.side.g(), p.side.b(), 148)
        } else {
            p.side
        };
        egui::Panel::left("settings-nav")
            .exact_size(NAV_W)
            .resizable(false)
            .frame(egui::Frame::new().fill(sidebar).inner_margin(egui::Margin { left: 14, right: 14, top: 14, bottom: 8 }))
            .show(ui, |ui| self.sidebar(ui));
        egui::CentralPanel::default().frame(egui::Frame::new().fill(p.content).inner_margin(egui::Margin { left: 28, right: 20, top: 14, bottom: 8 })).show(ui, |ui| {
            self.pane(ui, frame);
        });
        close_button(ui);
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        let p = pal(ui);
        ui.add(TextEdit::singleline(&mut self.query).margin(crate::INPUT_PADDING).hint_text("Search settings").desired_width(f32::INFINITY));
        let all = items(&self.cfg);
        let mut go = None;
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            let shown = filter(&all, &self.query);
            for (group, caption) in [(Group::General, "General"), (Group::Insights, "Insights"), (Group::Providers, "Providers")] {
                let mine: Vec<&&Item> = shown.iter().filter(|i| i.group == group).collect();
                if mine.is_empty() {
                    continue;
                }
                ui.add_space(11.0);
                ui.label(RichText::new(caption).size(ty::CAPTION).color(p.subtle));
                ui.add_space(2.0);
                for it in mine {
                    if nav_item(ui, &mut self.logos, &it.label, it.glyph, it.page == self.page, it.off).clicked() {
                        go = Some(it.page.clone());
                    }
                }
            }
            if shown.is_empty() {
                ui.add_space(14.0);
                ui.label(RichText::new("Nothing matches.").size(ty::CAPTION).color(p.subtle));
            }
        });
        if let Some(page) = go {
            self.go(page);
        }
    }

    fn pane(&mut self, ui: &mut egui::Ui, frame: &eframe::Frame) {
        // A page that no longer exists (an endpoint another window deleted) gives way to the first one.
        if let Page::Endpoint(i) = self.page {
            if self.cfg.providers.get(i).is_none_or(|p| p.kind() != Kind::Endpoint) {
                self.page = Page::Models;
            }
        }
        egui::ScrollArea::vertical().id_salt(format!("{:?}", self.page)).auto_shrink([false, false]).show(ui, |ui| {
            ui.set_width((ui.available_width() - SCROLL_GAP).max(0.0));
            match self.page.clone() {
                Page::Models => self.models(ui, frame),
                Page::Projects => self.projects(ui, frame),
                Page::Orchestrator => self.orchestrator(ui),
                Page::Routing => self.routing(ui),
                Page::Gateway => self.gateway(ui),
                Page::Schedule => self.schedule(ui),
                Page::Tokens => self.tokens(ui),
                Page::Display => {
                    heading(ui, "Display");
                    group(ui, |ui, g| usage::display_block(ui, g, &mut self.cfg));
                }
                Page::Backup => self.backup(ui, frame),
                Page::About => self.about(ui),
                Page::Dashboard => self.insights.dashboard(ui),
                Page::Analytics => self.insights.analytics(ui),
                Page::History => self.insights.history(ui),
                Page::Claude => claude::page(ui, &mut self.cfg, &self.feed),
                Page::Antigravity => antigravity::page(&mut self.providers, ui, &mut self.cfg, &self.feed),
                Page::ChatGpt => chatgpt::page(&mut self.providers, ui, &mut self.cfg, &self.feed),
                Page::Ollama => ollama::page(&mut self.providers, ui, &mut self.cfg, &self.feed),
                Page::GeminiWeb => gemini_web::page(&mut self.providers, ui, &mut self.cfg, &self.feed),
                Page::Kiro => kiro::page(&mut self.providers, ui, &mut self.cfg, &self.feed),
                Page::OpenCode(i) => {
                    if self.cfg.providers.get(i).is_some_and(|p| p.is_opencode()) {
                        endpoint::page(&mut self.providers, ui, &mut self.cfg, &self.feed, i);
                    }
                }
                Page::Endpoint(i) => {
                    if let Some(act) = endpoint::page(&mut self.providers, ui, &mut self.cfg, &self.feed, i) {
                        let deleted = matches!(act, providers::Act::Delete(_));
                        self.providers.apply(&mut self.cfg, act);
                        if deleted {
                            self.page = Page::Claude;
                        }
                    }
                }
                Page::Add => {}
            }
            ui.add_space(20.0);
        });
    }

    fn projects(&mut self, ui: &mut egui::Ui, frame: &eframe::Frame) {
        let p = pal(ui);
        ui.horizontal(|ui| {
            ui.label(title("Projects"));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if button(ui, "Add project…").clicked() {
                    if let Some(d) = rfd::FileDialog::new().set_parent(frame).pick_folder() {
                        let path = d.display().to_string();
                        if !self.cfg.recents.iter().any(|r| crate::same_folder(r, &path)) {
                            self.cfg.recents.push(path.clone());
                        }
                        crate::ensure_project(&mut self.cfg.projects, &path);
                    }
                }
            });
        });
        ui.add_space(4.0);
        paragraph(ui, "", "Customize each project's display name, icon, and color, or pin favorites so they stay near the top of the launcher list.");
        ui.add_space(6.0);

        let paths: Vec<String> = self.cfg.recents.clone();
        for path in &paths {
            if !path.trim().is_empty() {
                crate::ensure_project(&mut self.cfg.projects, path);
            }
        }
        // Keep pinned projects first in Settings too, preserving relative order inside each group.
        self.cfg.projects.sort_by_key(|proj| !proj.pinned);

        if self.cfg.projects.is_empty() {
            paragraph(ui, "", "No projects recorded yet. Launch ccat inside a folder or click Add project… above.");
            return;
        }

        let mut remove_idx = None;
        group(ui, |ui, g| {
            for (idx, proj) in self.cfg.projects.iter_mut().enumerate() {
                let auto_name = crate::project_auto_name(&proj.path);
                let short_path = crate::project_short_path(&proj.path);
                if proj.color == 0 {
                    proj.color = crate::default_project_color(&proj.path);
                }
                if proj.icon.is_empty() {
                    proj.icon = "folder".into();
                }
                g.item(ui, |ui| {
                    ui.horizontal(|ui| {
                        let (icon_rect, icon_resp) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::click());
                        crate::paint_project_badge(ui, icon_rect, &proj.icon, proj.color);
                        if icon_resp.on_hover_text("Click to cycle icon").clicked() {
                            let cur_pos = crate::PROJECT_ICONS.iter().position(|&ic| ic == proj.icon).unwrap_or(0);
                            proj.icon = crate::PROJECT_ICONS[(cur_pos + 1) % crate::PROJECT_ICONS.len()].to_string();
                        }
                        ui.add_space(4.0);
                        ui.add(
                            TextEdit::singleline(&mut proj.name).margin(crate::INPUT_PADDING)
                                .hint_text(&auto_name)
                                .desired_width((ui.available_width() - 140.0).max(120.0)),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if crate::icon_btn(ui, crate::Icon::Delete).on_hover_text("Remove project from list").clicked() {
                                remove_idx = Some(idx);
                            }
                            let pin_btn = egui::Button::new(
                                RichText::new(if proj.pinned { "Pinned" } else { "Pin" })
                                    .size(ty::CAPTION)
                                    .color(if proj.pinned { p.fg } else { p.muted }),
                            )
                            .fill(if proj.pinned { p.strong } else { p.btn })
                            .stroke(Stroke::NONE)
                            .corner_radius(6.0)
                            .min_size(vec2(64.0, 26.0));
                            if ui.add(pin_btn).clicked() {
                                proj.pinned = !proj.pinned;
                            }
                        });
                    });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        for &(rgb, cname) in &crate::PROJECT_COLORS {
                            let (dot, resp) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::click());
                            let c = crate::hex(rgb);
                            ui.painter().circle_filled(dot.center(), 5.5, c);
                            if proj.color == rgb {
                                ui.painter().circle_stroke(dot.center(), 7.2, Stroke::new(1.3, p.fg));
                            }
                            if resp.on_hover_text(cname).clicked() {
                                proj.color = rgb;
                            }
                        }
                        ui.add_space(6.0);
                        ui.add(egui::Label::new(RichText::new(&short_path).size(ty::CAPTION).color(p.subtle)).truncate())
                            .on_hover_text(&proj.path);
                    });
                });
            }
        });
        if let Some(idx) = remove_idx {
            let gone = self.cfg.projects.remove(idx);
            self.cfg.recents.retain(|r| !crate::same_folder(r, &gone.path));
        }
    }

    fn models(&mut self, ui: &mut egui::Ui, frame: &eframe::Frame) {
        let p = pal(ui);
        self.tiers.bar.show(ui, &mut self.cfg, frame, |ui| {
            ui.label(title("Models & tiers"));
        });
        ui.add_space(8.0);
        self.tiers.rows(ui, &mut self.cfg);
        ui.add(egui::Label::new(RichText::new("Changes reach running ccat sessions within seconds, and every next launch. Claude names and context windows stay as each session started. A session launched with every tier on Claude and no fallback runs plain claude: relaunch it to switch.").size(ty::CAPTION).color(p.subtle)).wrap());
    }

    fn routing(&mut self, ui: &mut egui::Ui) {
        heading(ui, "Routing");
        let mut wait = !self.cfg.fail_on_limit;
        let mut compact = self.cfg.compact_window > 0;
        group(ui, |ui, g| {
        g.setting(ui, "Wait out usage limits", "When every route and fallback of a request is at its usage limit or offline, the request waits until one can run, so an agent pauses instead of stopping. Esc in Claude Code still cancels it. Routed sessions only.", |ui| {
            switch(ui, &mut wait, "");
        });
        if wait {
            g.setting(ui, "Longest wait", "How long Claude Code keeps a held request open before giving up (its API_TIMEOUT_MS). Replaces a shorter timeout inherited from your environment or settings.json; \"Keep mine\" leaves that one. Applies to the next launch.", |ui| {
                let mut holds: Vec<(String, u64)> = vec![("Keep mine".into(), 0), ("1 hour".into(), 1), ("3 hours".into(), 3), ("6 hours".into(), 6), ("12 hours".into(), 12), ("1 day".into(), 24), ("3 days".into(), 72), ("7 days".into(), 168), ("30 days".into(), 720)];
                if !holds.iter().any(|(_, v)| *v == self.cfg.hold_hours) {
                    holds.push((format!("{} hours", self.cfg.hold_hours), self.cfg.hold_hours));
                }
                if let Some(v) = select(ui, "hold-hours", 96.0, &holds, &self.cfg.hold_hours) {
                    self.cfg.hold_hours = v;
                }
            });
        }
        g.setting(ui, "Never fall back to a paid API key", "A tier's fallbacks that are custom Anthropic-compatible endpoints (a paid API key) are skipped; a tier's own first choice still runs. Subscription plans (Claude, Antigravity, ChatGPT, Kiro), Ollama and OpenCode Free stay eligible. Routed sessions only.", |ui| {
            switch(ui, &mut self.cfg.no_paid_fallback, "");
        });
        g.setting(ui, "Compact earlier on non-Claude models", "A tier shown to Claude Code under a Claude name gets that model's context window, often 1M, so sessions grow huge and slow before compacting. ccat asks Claude Code to compact at this size instead. Applies to the next launch; the whole session uses it.", |ui| {
            switch(ui, &mut compact, "");
            if compact {
                // ponytail: the field names the saved size even when it is none of the listed ones.
                let mut sizes: Vec<(String, u64)> = [100u64, 128, 160, 200, 256, 272, 320, 400, 500, 600, 800].iter().map(|k| (format!("{k}k"), k * 1000)).collect();
                sizes.push(("1M".into(), 1_000_000));
                if !sizes.iter().any(|(_, v)| *v == self.cfg.compact_window) {
                    sizes.push((format!("{}k", self.cfg.compact_window / 1000), self.cfg.compact_window));
                }
                if let Some(v) = select(ui, "compact-window", 84.0, &sizes, &self.cfg.compact_window) {
                    self.cfg.compact_window = v;
                }
            }
        });
        g.setting(
            ui,
            "Transparent HTTPS proxy mode",
            "Route Claude Code through HTTPS_PROXY + a local CA instead of overriding ANTHROPIC_BASE_URL. Preserves native features like Remote Control; non-Anthropic traffic tunnels untouched. Applies to the next launch.",
            |ui| {
                switch(ui, &mut self.cfg.https_proxy, "");
            },
        );
        if self.cfg.https_proxy {
            g.item(ui, |ui| {
                let p = pal(ui);
                let ca_path = crate::proxy::https::ca_cert_path().display().to_string();
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Local CA").size(ty::CAPTION).color(p.subtle));
                    ui.add(egui::Label::new(RichText::new(&ca_path).monospace().size(ty::MONO)).truncate());
                    if button(ui, "Copy").clicked() {
                        ui.ctx().copy_text(ca_path.clone());
                    }
                });
            });
        }
        });
        self.cfg.fail_on_limit = !wait;
        // ponytail: a saved size outside the listed choices (hand-edited) shows as is until another is picked.
        if compact != (self.cfg.compact_window > 0) {
            self.cfg.compact_window = if compact { 200_000 } else { 0 };
        }
        group(ui, |ui, g| {
            let p = pal(ui);
            g.item(ui, |ui| {
                ui.label(RichText::new("Disable Claude Code effort per model").size(ty::BODY).color(p.fg));
                ui.add_space(2.0);
                ui.add(egui::Label::new(RichText::new("Ignore Claude Code's effort and thinking settings for these models (e.g. gemini-4-hydrogen-sonar when THINKING_LEVEL_XHIGH is unsupported). Adding a base model covers all of its effort variants. Applies live to running sessions and the gateway.").size(ty::CAPTION).color(p.subtle)).wrap());
                ui.add_space(6.0);
                let add_key = |list: &mut Vec<String>, raw: &str| {
                    let key = crate::common::normalize_model_key(raw);
                    if !key.is_empty() && !list.iter().any(|m| crate::common::normalize_model_key(m) == key) {
                        list.push(key);
                        list.sort();
                    }
                };
                ui.horizontal(|ui| {
                    let edit = ui.add(
                        TextEdit::singleline(&mut self.no_effort_input).margin(crate::INPUT_PADDING)
                            .hint_text("e.g. gemini-4-hydrogen-sonar")
                            .desired_width((ui.available_width() - 68.0).max(140.0)),
                    );
                    let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    if button(ui, "Add").clicked() || enter {
                        let raw = std::mem::take(&mut self.no_effort_input);
                        add_key(&mut self.cfg.no_effort_models, &raw);
                    }
                });
                let mut quick: Vec<String> = self
                    .cfg
                    .tiers
                    .iter()
                    .map(|r| crate::common::normalize_model_key(&r.model))
                    .filter(|m| !m.is_empty() && !self.cfg.no_effort_models.iter().any(|x| crate::common::normalize_model_key(x) == *m))
                    .collect();
                quick.sort();
                quick.dedup();
                if !quick.is_empty() {
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("Quick add:").size(ty::CAPTION).color(p.subtle));
                        for m in &quick {
                            if button(ui, &format!("+ {m}")).clicked() {
                                add_key(&mut self.cfg.no_effort_models, m);
                            }
                        }
                    });
                }
            });
            let mut remove_idx = None;
            for (idx, model) in self.cfg.no_effort_models.iter().enumerate() {
                g.item(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(model).monospace().size(ty::MONO).color(p.fg));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if crate::icon_btn(ui, crate::Icon::Delete).on_hover_text("Re-enable Claude Code effort for this model").clicked() {
                                remove_idx = Some(idx);
                            }
                        });
                    });
                });
            }
            if let Some(idx) = remove_idx {
                self.cfg.no_effort_models.remove(idx);
            }
        });
        paragraph(ui, "Circuit breaker", "A provider that fails 3 times in a row with a 5xx error or a timeout is skipped for 30 seconds, so a request goes straight to the tier's next route instead of waiting on a provider that is down. One request then tries it again. If every route is skipped, they are all tried anyway.");
    }

    fn gateway(&mut self, ui: &mut egui::Ui) {
        heading(ui, "Gateway");
        let p = pal(ui);
        let cfg = &mut self.cfg;
        let saved_profiles = crate::profiles::names(&crate::profiles::dir());
        let active_label = if cfg.profile.is_empty() {
            "Follow active profile".to_string()
        } else {
            format!("Follow active ({})", cfg.profile)
        };
        let mut profile_choices: Vec<(String, String)> = vec![(active_label, String::new())];
        for n in &saved_profiles {
            profile_choices.push((n.clone(), n.clone()));
        }
        if !cfg.gateway.profile.is_empty() && !saved_profiles.iter().any(|n| n == &cfg.gateway.profile) {
            profile_choices.push((format!("{} (missing)", cfg.gateway.profile), cfg.gateway.profile.clone()));
        }
        let defaults: Vec<String> = (0..4).map(|t| crate::gateway::default_name(cfg, t)).collect();
        let claude_defaults: Vec<String> = (0..4).map(|t| crate::gateway::claude_name(cfg, t)).collect();
        let tiers = crate::gateway::tiers(cfg);
        let routes: Vec<(bool, String)> = tiers.iter().map(|r| (r.provider.is_empty(), crate::route_text(r))).collect();
        let g = &mut cfg.gateway;
        let base = format!("http://127.0.0.1:{}", g.port);
        group(ui, |ui, c| {
            c.setting(ui, "Serve ccat to other apps", "Other apps and scripts (Cursor, Cline, opencode, your own code) use ccat's tiers through a local URL, OpenAI or Anthropic style, with each tier's fallbacks. The ccat tray runs it.", |ui| {
                switch(ui, &mut g.on, "");
            });
            c.setting(ui, "Port", "On this machine only (127.0.0.1).", |ui| {
                ui.add(egui::DragValue::new(&mut g.port).range(1024..=65535));
            });
            c.setting(ui, "Preferred profile", "Which routing profile the gateway uses, independent of the active profile in ccat sessions.", |ui| {
                if let Some(picked) = select(ui, "gateway-profile", 190.0, &profile_choices, &g.profile) {
                    g.profile = picked;
                }
            });
            if g.on {
                c.item(ui, |ui| {
                    // The tray says how it went; a stale "listening" (tray gone) shows as not running.
                    let said = crate::gateway::status();
                    let up = std::net::TcpStream::connect_timeout(&([127, 0, 0, 1], g.port).into(), Duration::from_millis(150)).is_ok();
                    let (text, color) = match said.strip_prefix("listening on ") {
                        Some(addr) if up && addr.ends_with(&format!(":{}", g.port)) => ("Running".to_string(), p.fg),
                        _ if said.starts_with("cannot") => (said.clone(), p.danger),
                        _ => ("Not running yet: it starts within seconds while the ccat tray runs (tray menu → Restart if it doesn't).".to_string(), p.subtle),
                    };
                    ui.add(egui::Label::new(RichText::new(text).size(ty::DETAIL).color(color)).wrap());
                    for (label, url) in [("OpenAI base URL", format!("{base}/v1")), ("Anthropic base URL", base.clone())] {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(label).size(ty::DETAIL).color(p.subtle));
                            ui.label(RichText::new(&url).monospace().size(ty::MONO));
                            if button(ui, "Copy").clicked() {
                                ui.ctx().copy_text(url.clone());
                            }
                        });
                    }
                });
            }
        });
        group(ui, |ui, c| {
            c.setting(ui, "Accept any API key", "Any key, or none, is let in. Anything on this machine can then spend your plans and keys.", |ui| {
                switch(ui, &mut g.any_key, "");
            });
            if !g.any_key {
                let mut remove = None;
                for (i, key) in g.keys.iter_mut().enumerate() {
                    c.item(ui, |ui| {
                        ui.horizontal(|ui| {
                            let id = egui::Id::new(("gateway-key", i));
                            let masked = !ui.memory(|m| m.has_focus(id));
                            ui.add(TextEdit::singleline(key).margin(crate::INPUT_PADDING).id(id).password(masked).desired_width((ui.available_width() - 130.0).max(120.0)));
                            if button(ui, "Copy").clicked() {
                                ui.ctx().copy_text(key.clone());
                            }
                            if button(ui, "Remove").clicked() {
                                remove = Some(i);
                            }
                        });
                    });
                }
                if let Some(i) = remove {
                    g.keys.remove(i);
                }
                c.item(ui, |ui| {
                    if button(ui, "Add key").clicked() {
                        g.keys.push(crate::gateway::new_key());
                    }
                    if g.keys.is_empty() {
                        ui.label(RichText::new("No key yet: every request is refused.").size(ty::DETAIL).color(p.subtle));
                    }
                });
            }
        });
        group(ui, |ui, c| {
            c.setting(
                ui,
                "Claude Platform simulation API",
                "Emulate Anthropic's Cloud Platform API: requires anthropic-version, emits org/rate-limit headers & normalized SSE error/ping frames, and enables /v1/messages/batches.",
                |ui| {
                    let clicked = if g.claude_platform_sim {
                        primary_button(ui, "Enabled").clicked()
                    } else {
                        button(ui, "Enable").clicked()
                    };
                    if clicked {
                        g.claude_platform_sim = !g.claude_platform_sim;
                    }
                },
            );
            if g.claude_platform_sim {
                c.item(ui, |ui| {
                    ui.label(
                        RichText::new("Active: /v1/models/{id}, strict anthropic-version, anthropic-ratelimit-* & org headers, SSE error/ping frames, and /v1/messages/batches.")
                            .size(ty::CAPTION)
                            .color(p.subtle),
                    );
                });
            }
            c.setting(
                ui,
                "Allow browser SDK access (CORS)",
                "Allow localhost/browser SDKs sending anthropic-dangerous-direct-browser-access: true (API key required; blocked when Accept any API key is on).",
                |ui| {
                    switch(ui, &mut g.allow_browser_cors, "");
                },
            );
        });
        group(ui, |ui, c| {
            for (t, (tier, ..)) in crate::TIERS.iter().enumerate() {
                let (claude, route) = &routes[t];
                let desc = if *claude { format!("Runs on Claude ({route}): not served, the gateway has no Claude Code login.") } else { format!("Runs {route}.") };
                c.setting_w(ui, tier, &desc, 300.0, |ui| {
                    let use_claude = g.claude_names[t];
                    let pill = |ui: &mut egui::Ui, label: &str, active: bool| {
                        let fill = if active { p.strong } else { p.btn };
                        let color = if active { p.fg } else { p.muted };
                        ui.add(egui::Button::new(RichText::new(label).size(ty::CAPTION).color(color)).fill(fill).stroke(Stroke::NONE).corner_radius(6.0).min_size(vec2(52.0, 26.0)))
                    };
                    if pill(ui, "Claude", use_claude).on_hover_text("Expose this tier's default Claude model name").clicked() {
                        g.claude_names[t] = true;
                    }
                    if pill(ui, "Custom", !use_claude).on_hover_text("Expose a custom name (or the underlying model id when left blank)").clicked() {
                        g.claude_names[t] = false;
                    }
                    if g.claude_names[t] {
                        ui.add_sized([ui.available_width(), 26.0], egui::Label::new(RichText::new(&claude_defaults[t]).monospace().size(ty::MONO).color(p.fg)).truncate());
                    } else {
                        ui.add(TextEdit::singleline(&mut g.names[t]).margin(crate::INPUT_PADDING).hint_text(&defaults[t]).desired_width(ui.available_width()));
                    }
                });
            }
        });
        paragraph(ui, "Model names", "For each tier, pick Claude to expose its official Claude model id, display name, and structured capabilities (effort / thinking) without internal @tier suffixes, or Custom to set your own (leave empty for the tier's underlying model id). A tier's key (fable, opus, sonnet, haiku, mythos) always works too, and /v1/models lists the names. Apps that only offer an Ollama provider (JetBrains AI Assistant…): set its instance host to this gateway's URL; they send no key, so turn on Accept any API key.");
    }

    fn orchestrator(&mut self, ui: &mut egui::Ui) {
        heading(ui, "Intelligence orchestrator");
        paragraph(ui, "", "Enable this in the project launcher. Role models use the active profile’s tiers from Models & tiers.");
        let cfg = &mut self.cfg.orchestrator;
        group(ui, |ui, g| {
            g.item(ui, |ui| {
                ui.label("Custom instructions");
                ui.label(RichText::new("Appended after ccat's built-in compact orchestrator prompt on every launched session.").size(ty::CAPTION).color(pal(ui).subtle));
                ui.add_space(4.0);
                ui.add(
                    TextEdit::multiline(&mut cfg.custom_instructions).margin(crate::INPUT_PADDING)
                        .desired_rows(5)
                        .desired_width(f32::INFINITY)
                        .hint_text("Optional extra instructions for the orchestrator (e.g. repo conventions, workflow preferences)…"),
                );
            });
        });
        let options = orchestrator::Model::OPTIONS.map(|(label, model)| (label.to_owned(), model));
        group(ui, |ui, g| {
            for role in &orchestrator::ROLES {
                g.setting(ui, role.label, "", |ui| {
                    if let Some(picked) = select(ui, role.id, ui.available_width(), &options, &cfg.model(role)) {
                        cfg.models.insert(role.id.into(), picked);
                    }
                });
            }
        });
    }

    fn schedule(&mut self, ui: &mut egui::Ui) {
        heading(ui, "Quota schedule");
        let p = pal(ui);
        let now = crate::now();

        let next_txt = if self.cfg.warmup.enabled {
            match crate::warmup::next_scheduled_time(&self.cfg.warmup, now) {
                Some(ts) => {
                    let (_, h, m) = usage::local(ts);
                    let mins_left = ts.saturating_sub(now).div_ceil(60);
                    if mins_left < 60 {
                        format!("Next scheduled run in {mins_left}m ({h:02}:{m:02}).")
                    } else {
                        format!("Next scheduled run at {h:02}:{m:02} (in {}h {}m).", mins_left / 60, mins_left % 60)
                    }
                }
                None => "Pick at least one start time and one active day below.".to_string(),
            }
        } else {
            "Off: 5-hour quota windows start only when you send your first prompt.".to_string()
        };

        let busy = self.warmup_rx.is_some() || crate::warmup::is_running_now();
        let mut trigger_now = false;
        let mut recommend_now = false;

        group(ui, |ui, g| {
            g.setting(
                ui,
                "Auto-start 5-hour limits",
                "Send a minimal 1-token warm-up request at scheduled times so unstarted 5-hour quota windows start ahead of peak coding and reset mid-session.",
                |ui| {
                    switch(ui, &mut self.cfg.warmup.enabled, "");
                },
            );
            g.setting(
                ui,
                "Keep tray active & start at sign-in",
                "Keep the ccat tray running when terminals close and launch it at OS login so morning schedules fire before you open a session.",
                |ui| {
                    switch(ui, &mut self.cfg.warmup.run_at_startup, "");
                },
            );
            g.setting_w(
                ui,
                "Manual trigger",
                &next_txt,
                220.0,
                |ui| {
                    if busy {
                        ui.spinner();
                        ui.label(RichText::new("Warming up…").size(ty::CAPTION).color(p.subtle));
                    } else if primary_button(ui, "Start 5h windows now").clicked() {
                        trigger_now = true;
                    }
                },
            );
        });

        if !self.warmup_msg.is_empty() {
            let col = if self.warmup_err { p.danger } else { crate::profiles::green(ui) };
            providers::note(ui, &self.warmup_msg, col);
            ui.add_space(8.0);
        }

        // Schedule slots + active days + catch-up
        group(ui, |ui, g| {
            g.item(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Start times (local)").size(ty::BODY).color(p.fg));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if button(ui, "Recommend from history")
                            .on_hover_text("Analyse your tokens.jsonl coding hours and compute optimal 5-hour slots")
                            .clicked()
                        {
                            recommend_now = true;
                        }
                        if let Some(&first) = self.cfg.warmup.slots_mins.first() {
                            if button(ui, "+5h chain")
                                .on_hover_text("Fill 4 slots spaced 5 hours apart starting from the earliest time")
                                .clicked()
                            {
                                self.cfg.warmup.slots_mins = crate::warmup::chain_five_hour_slots(first);
                            }
                        }
                    });
                });
                ui.add_space(2.0);
                ui.add(
                    egui::Label::new(
                        RichText::new("Each slot starts any unstarted 5-hour window; windows then reset 5 hours later (e.g. 07:00 → resets 12:00, 12:00 → 17:00, 17:00 → 22:00, 22:00 → 03:00).")
                            .size(ty::CAPTION)
                            .color(p.subtle),
                    )
                    .wrap(),
                );
                ui.add_space(6.0);

                let mut slots = self.cfg.warmup.normalized_slots();
                let mut remove_slot = None;
                ui.horizontal_wrapped(|ui| {
                    for &mins in &slots {
                        let txt = format!("{} → {}  ×", crate::warmup::fmt_hhmm(mins), crate::warmup::fmt_hhmm((mins + 300) % 1440));
                        if button(ui, &txt).on_hover_text("Click to remove this time").clicked() {
                            remove_slot = Some(mins);
                        }
                    }
                    if slots.is_empty() {
                        ui.label(RichText::new("No times configured.").size(ty::CAPTION).color(p.danger));
                    }
                });
                if let Some(rem) = remove_slot {
                    slots.retain(|&m| m != rem);
                    self.cfg.warmup.slots_mins = slots.clone();
                }

                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let edit = ui.add(
                        TextEdit::singleline(&mut self.warmup_time_input).margin(crate::INPUT_PADDING)
                            .hint_text("HH:MM (e.g. 07:00)")
                            .desired_width(140.0),
                    );
                    let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                    if button(ui, "Add time").clicked() || enter {
                        if let Some(m) = crate::warmup::parse_hhmm(&self.warmup_time_input) {
                            if !slots.contains(&m) {
                                slots.push(m);
                                slots.sort_unstable();
                                self.cfg.warmup.slots_mins = slots;
                            }
                            self.warmup_time_input.clear();
                            self.warmup_err = false;
                            if self.warmup_msg.starts_with("Invalid time") {
                                self.warmup_msg.clear();
                            }
                        } else if !self.warmup_time_input.trim().is_empty() {
                            self.warmup_msg = "Invalid time — use 24-hour HH:MM (00:00 to 23:59).".into();
                            self.warmup_err = true;
                        }
                    }
                });
            });

            g.item(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Active days").size(ty::BODY).color(p.fg));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        // Right-to-left layout renders Sun on far right, Mon on far left -> Mon Tue Wed Thu Fri Sat Sun
                        for (wd, label) in [(0usize, "Sun"), (6, "Sat"), (5, "Fri"), (4, "Thu"), (3, "Wed"), (2, "Tue"), (1, "Mon")] {
                            let on = self.cfg.warmup.days[wd];
                            let btn = egui::Button::new(
                                RichText::new(label)
                                    .size(ty::CAPTION)
                                    .color(if on { p.fg } else { p.muted }),
                            )
                            .fill(if on { p.strong } else { p.btn })
                            .stroke(Stroke::NONE)
                            .corner_radius(6.0)
                            .min_size(vec2(38.0, 26.0));
                            if ui.add(btn).clicked() {
                                self.cfg.warmup.days[wd] = !on;
                            }
                        }
                    });
                });
            });

            let catchup_choices: Vec<(String, u16)> = vec![
                ("30 minutes".into(), 30),
                ("1 hour".into(), 60),
                ("2 hours".into(), 120),
                ("3 hours".into(), 180),
            ];
            g.setting(
                ui,
                "Wake catch-up window",
                "If your PC was asleep at a scheduled time, still start the 5h window if it wakes within this window (never inside the last 15m before the next slot).",
                |ui| {
                    if let Some(v) = select(ui, "warmup-catchup", 130.0, &catchup_choices, &self.cfg.warmup.catchup_mins) {
                        self.cfg.warmup.catchup_mins = v;
                    }
                },
            );
        });

        // Multi-account strategy
        let mode_options: Vec<(String, crate::warmup::MultiAccountMode)> = crate::warmup::MultiAccountMode::OPTIONS
            .iter()
            .map(|(l, m)| ((*l).to_string(), *m))
            .collect();
        let mode_desc = match self.cfg.warmup.multi_account {
            crate::warmup::MultiAccountMode::AllAtOnce => "Starts every eligible account at each scheduled slot (3s apart to avoid burst limits). Gives every account all 4 daily windows and resets every used account cleanly together.",
            crate::warmup::MultiAccountMode::TwoWaves => "Splits accounts 50/50: Wave 1 on schedule, Wave 2 at +1 hour. Preserves 4 windows/day on both waves while staggering resets so heavy multi-agent bursts never hit a simultaneous wall.",
            crate::warmup::MultiAccountMode::Staggered => "Spreads N accounts evenly across 5 hours (300 / N min apart). Best for 24/7 continuous daemons; late-staggered accounts trade 1 daytime window for smooth hourly resets.",
        };
        group(ui, |ui, g| {
            g.setting_w(
                ui,
                "Multiple accounts",
                mode_desc,
                220.0,
                |ui| {
                    if let Some(m) = select(ui, "warmup-multi-mode", 205.0, &mode_options, &self.cfg.warmup.multi_account) {
                        self.cfg.warmup.multi_account = m;
                    }
                },
            );
        });

        // Providers & buckets
        group(ui, |ui, g| {
            g.setting(ui, "Claude", "Official Claude Code login (Session 5hr via minimal Haiku ping).", |ui| {
                switch(ui, &mut self.cfg.warmup.claude, "");
            });
            g.setting(ui, "Codex (ChatGPT)", "Enabled ChatGPT / Codex accounts (Session 5hr).", |ui| {
                switch(ui, &mut self.cfg.warmup.chatgpt, "");
            });
            g.setting(ui, "Antigravity · Gemini (5hr)", "Paid Google accounts — Gemini 5-hour quota bucket.", |ui| {
                switch(ui, &mut self.cfg.warmup.ag_gemini, "");
            });
            g.setting(ui, "Antigravity · Claude & GPT (5hr)", "Paid Google accounts — 3rd-party Claude / GPT-OSS 5-hour bucket.", |ui| {
                switch(ui, &mut self.cfg.warmup.ag_claude, "");
            });
            g.setting(ui, "Antigravity · Argon (5hr)", "Paid Google accounts offering Gemini Argon — separate Argon 5-hour bucket.", |ui| {
                switch(ui, &mut self.cfg.warmup.ag_argon, "");
            });
        });

        // Live target preview & recent warm-up state
        let targets = crate::warmup::collect_targets(&self.cfg, &self.feed.usage, now);
        let state = crate::warmup::load_state();
        if !targets.is_empty() {
            ui.add_space(2.0);
            ui.label(RichText::new(format!("Eligible 5h targets ({})", targets.len())).size(ty::BODY).color(p.fg));
            ui.add_space(4.0);
            group(ui, |ui, g| {
                for t in &targets {
                    let st = state.targets.get(&t.id);
                    let active = crate::warmup::target_active(t, &self.feed.usage, st, now, false);
                    let off = crate::warmup::account_offset_mins(self.cfg.warmup.multi_account, t.account_idx, t.account_count);
                    let status = if active {
                        "5h active".to_string()
                    } else if off > 0 {
                        format!("Idle (+{off}m wave)")
                    } else {
                        "Idle · starts on schedule".to_string()
                    };
                    let detail = match st {
                        Some(s) if !s.last_err.is_empty() && s.last_err_at >= s.last_ok_at => format!("Last error ({}): {}", usage::ago(s.last_err_at, now), s.last_err),
                        Some(s) if s.last_ok_at > 0 => format!("Last auto-started {}", usage::ago(s.last_ok_at, now)),
                        _ => String::new(),
                    };
                    g.setting_w(ui, &t.label, &detail, 175.0, |ui| {
                        let col = if active { crate::profiles::green(ui) } else { p.subtle };
                        ui.label(RichText::new(status).size(ty::CAPTION).color(col));
                    });
                }
            });
        } else {
            paragraph(ui, "Targets", "No eligible 5-hour targets match the enabled switches above (free-tier accounts, disabled accounts, and accounts whose weekly quota is 100% used are skipped automatically).");
        }

        if recommend_now {
            let calls = self.insights.calls();
            let (slots, summary) = crate::warmup::recommend_slots_from_calls(calls, now);
            self.cfg.warmup.slots_mins = slots;
            self.warmup_msg = summary;
            self.warmup_err = false;
        }

        if trigger_now && self.warmup_rx.is_none() {
            // Save current toggles first so the background thread reads them from config.json.
            self.save();
            let (tx, rx) = std::sync::mpsc::channel();
            let ctx = ui.ctx().clone();
            std::thread::spawn(move || {
                let res = crate::warmup::run_once(true);
                let _ = tx.send(res);
                ctx.request_repaint();
            });
            self.warmup_rx = Some(rx);
            self.warmup_msg.clear();
        }
    }

    fn tokens(&mut self, ui: &mut egui::Ui) {
        heading(ui, "Token saving");
        group(ui, |ui, g| g.setting(ui, "Compress tool output (third-party models)", "Lossless cleanup of command output (Bash/PowerShell) before it goes to a third-party model: ANSI colours, progress-bar redraws, trailing spaces, runs of identical lines. Never on Claude, never on error results, never on file contents (Read, Grep). Routed sessions only.", |ui| {
            switch(ui, &mut self.cfg.compress_tool_results, "");
        }));
        paragraph(ui, "", "Build logs and test runs (command output) are mostly noise. Cleaning them up before they are sent means fewer tokens used and more room left in the model's context window, without changing what the output says.");
        paragraph(ui, "Prompt cache", "ccat keeps each provider's prompt prefix byte-stable, and Claude request bodies are forwarded exactly as Claude Code sent them, so each provider's own prompt cache keeps hitting. Nothing to set.");
    }

    fn backup(&mut self, ui: &mut egui::Ui, frame: &eframe::Frame) {
        heading(ui, "Backup & restore");
        let p = pal(ui);
        let disabled = self.providers.signing_in();

        group(ui, |ui, g| {
            g.setting(ui, "Export backup", "Save accounts, routing profiles, and preferences to a JSON file.", |ui| {
                if ui.add_enabled_ui(!disabled, |ui| button(ui, "Export...")).inner.clicked() {
                    let file = rfd::FileDialog::new().set_parent(frame)
                        .set_file_name("ccat-backup.json")
                        .add_filter("ccat backup", &["json"])
                        .save_file();
                    if let Some(path) = file {
                        let result = crate::backup::export(&path);
                        crate::common::notify("Backup export", if result.is_ok() { "Backup saved." } else { "Export failed. See Settings for details." });
                        match result {
                            Ok(count) => {
                                self.backup_msg = format!("Exported {count} files to {}.", path.file_name().and_then(|n| n.to_str()).unwrap_or("backup"));
                                self.backup_err = false;
                            }
                            Err(e) => {
                                self.backup_msg = e;
                                self.backup_err = true;
                            }
                        }
                    }
                }
            });
            g.setting(ui, "Restore backup", "Inspect and restore matching saved data from a backup JSON file.", |ui| {
                if ui.add_enabled_ui(!disabled, |ui| button(ui, "Restore...")).inner.clicked() {
                    let file = rfd::FileDialog::new().set_parent(frame)
                        .add_filter("ccat backup", &["json"])
                        .pick_file();
                    if let Some(path) = file {
                        match crate::backup::inspect(&path) {
                            Ok(count) => {
                                self.pending_import = Some(path);
                                self.pending_files = count;
                                self.backup_msg.clear();
                                self.backup_err = false;
                            }
                            Err(e) => {
                                self.backup_msg = e;
                                self.backup_err = true;
                                self.pending_import = None;
                            }
                        }
                    }
                }
            });
        });

        if !self.backup_msg.is_empty() {
            let color = if self.backup_err { p.danger } else { crate::profiles::green(ui) };
            providers::note(ui, &self.backup_msg, color);
            ui.add_space(8.0);
        }

        if self.providers.signing_in() {
            providers::note(ui, "Backup and restore are disabled while a provider is signing in.", p.subtle);
            ui.add_space(6.0);
        }

        providers::note(ui, "Warning: unencrypted backup contains API keys and OAuth tokens; keep private.", p.danger);
        ui.add_space(10.0);

        paragraph(ui, "Scope", "Includes Antigravity, ChatGPT/Codex, Ollama, Kiro accounts/keys and other non-web providers, named routing profiles, and preferences. Gemini Web accounts, cookies and provider settings are excluded and left untouched on restore, including imports from older backups. Also excludes Claude CLI logins, environment secrets, browser profiles, and runtime logs or caches.");
        paragraph(ui, "Sessions", "Close other ccat sessions before restoring; relaunch sessions afterward.");

        if let Some(path) = self.pending_import.clone() {
            let mut do_import = false;
            let mut cancel = false;
            let m = egui::Modal::new(egui::Id::new("backup-restore-modal")).show(ui.ctx(), |ui| {
                ui.set_width(320.0);
                style(ui);
                let p = pal(ui);
                ui.label(RichText::new("Replace matching saved data").family(crate::serif_italic()).size(ty::SECTION));
                ui.add_space(8.0);
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("backup");
                let files_label = if self.pending_files == 1 { "1 file" } else { &format!("{} files", self.pending_files) };
                ui.add(egui::Label::new(RichText::new(format!(
                    "Restoring “{name}” ({files_label}) will replace matching saved files, including account lists and settings. Accounts absent from those lists will no longer appear. Other local files stay in place."
                )).size(ty::CAPTION).color(p.fg)).wrap());
                ui.add_space(6.0);
                ui.add(egui::Label::new(RichText::new("Close other ccat sessions before restoring; relaunch sessions afterward.").size(ty::CAPTION).color(p.subtle)).wrap());
                ui.add_space(12.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let go = egui::Button::new(RichText::new("Import").color(p.bg).strong())
                        .fill(p.fg)
                        .stroke(Stroke::NONE)
                        .min_size(vec2(72.0, 30.0));
                    if ui.add(go).clicked() {
                        do_import = true;
                    }
                    if ui.add(egui::Button::new(RichText::new("Cancel").color(p.muted)).frame(false)).clicked() {
                        cancel = true;
                    }
                });
            });
            if cancel || m.should_close() {
                self.pending_import = None;
            } else if do_import {
                self.pending_import = None;
                let result = crate::backup::import(&path);
                crate::common::notify("Backup restore", if result.is_ok() { "Backup restored." } else { "Restore failed. See Settings for details." });
                match result {
                    Ok(count) => {
                        (self.cfg, self.loaded) = crate::load();
                        self.providers = ProvidersEditor::default();
                        self.tiers = TierEditor::default();
                        self.disk = Disk::new();
                        self.imported = true;
                        self.backup_msg = format!("Restored {count} files. Close other ccat sessions; relaunch sessions afterward.");
                        self.backup_err = false;
                    }
                    Err(e) => {
                        self.backup_msg = e;
                        self.backup_err = true;
                    }
                }
            }
        }
    }

    fn about(&mut self, ui: &mut egui::Ui) {
        heading(ui, "About");
        let latest = &self.cfg.latest;
        let status = if latest.is_empty() {
            "No update check has finished yet.".to_string()
        } else if crate::is_newer(latest, crate::VERSION) {
            format!("{latest} is available.")
        } else {
            format!("Up to date (latest release {latest}).")
        };
        let path = crate::config_path();
        group(ui, |ui, g| {
            g.setting(ui, &format!("ccat {}", crate::VERSION), &status, |ui| {
                if button(ui, "GitHub").on_hover_text(crate::REPO_URL).clicked() {
                    crate::open_browser(crate::REPO_URL);
                }
            });
            g.setting(ui, "Config file", &path.display().to_string(), |ui| {
                if button(ui, "Open folder").clicked() {
                    crate::profiles::reveal(path.parent().unwrap_or(&path));
                }
            });
        });
    }
}

impl eframe::App for Settings {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0; 4]
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // The file is looked at once a second, and sign-ins and fetches report back through `poll`.
        ctx.request_repaint_after(Duration::from_secs(1));
        let select_open = select_open(&ctx) || egui::Popup::is_any_open(&ctx);
        let editing = self.providers.active() || self.providers.signing_in() || self.tiers.active() || ctx.egui_wants_keyboard_input();
        self.sync(editing);
        self.feed.poll();
        let before = serde_json::to_value(&self.cfg).unwrap_or_default();
        let warmup_startup_before = self.cfg.warmup.enabled && self.cfg.warmup.run_at_startup;
        let warmup_enabled_before = self.cfg.warmup.enabled;
        let gpt_usage_state = |c: &Config| -> Vec<(String, String, bool)> {
            c.providers
                .iter()
                .filter(|p| p.chatgpt)
                .flat_map(|p| p.chatgpt_accounts.iter().map(|a| (a.key.clone(), a.eff_codex_key().to_string(), a.disabled || p.disabled)))
                .collect()
        };
        let prev_gpt = gpt_usage_state(&self.cfg);
        self.providers.poll(&mut self.cfg);
        if let Some(rx) = &self.warmup_rx {
            if let Ok(results) = rx.try_recv() {
                self.warmup_rx = None;
                let started = results.iter().filter(|(_, r)| r.as_deref() == Ok("Started 5h window")).count();
                let active = results.iter().filter(|(_, r)| r.as_deref() == Ok("Already active")).count();
                let errs: Vec<String> = results.iter().filter_map(|(k, r)| r.as_ref().err().map(|e| format!("{k}: {e}"))).collect();
                let failed = errs.len();
                let summary = if results.is_empty() {
                    "No eligible targets.".to_owned()
                } else {
                    format!("{started} started, {active} already active, {failed} failed.")
                };
                crate::common::notify("Quota warm-up", &summary);
                if !errs.is_empty() {
                    self.warmup_msg = format!("Started {started}, {active} already active; {} failed ({})", errs.len(), errs[0]);
                    self.warmup_err = true;
                } else if results.is_empty() {
                    self.warmup_msg = "No eligible 5-hour targets to start.".into();
                    self.warmup_err = false;
                } else {
                    self.warmup_msg = format!("Started {started} 5-hour window(s) ({active} already active).");
                    self.warmup_err = false;
                }
            }
        }
        // Esc belongs to a rename or a picker first, then to the search box, then it closes the window.
        if !self.providers.active() && !self.tiers.active() && !select_open && ui.input(|i| i.key_pressed(Key::Escape)) {
            if self.pending_import.is_some() {
                self.pending_import = None;
            } else if self.query.is_empty() {
                ui.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                self.query.clear();
            }
        }
        // The desktop backdrop is exposed by the sidebar only. The title and content stay opaque.
        egui::CentralPanel::default().frame(egui::Frame::new()).show(ui, |ui| self.layout(ui, frame));
        crate::outline(ui);
        resize_zones(ui);
        if self.imported {
            self.imported = false;
        } else if serde_json::to_value(&self.cfg).unwrap_or_default() != before {
            self.save();
            let startup_now = self.cfg.warmup.enabled && self.cfg.warmup.run_at_startup;
            if startup_now != warmup_startup_before {
                crate::warmup::sync_startup(startup_now);
            }
            if self.cfg.warmup.enabled && !warmup_enabled_before {
                usage::ensure_tray();
            }
        }
        // A finished ChatGPT sign-in or an account/Codex-login toggle refreshes per-account and aggregated usage at once.
        if self.providers.take_gpt_signed_in() | (gpt_usage_state(&self.cfg) != prev_gpt) {
            std::thread::spawn(|| {
                usage::refresh_chatgpt();
            });
        }
        if self.providers.take_kiro_signed_in() {
            std::thread::spawn(|| {
                usage::refresh_kiro();
            });
        }
    }
}

/// `rect` drags the window (the title bar's job, which Settings does not have).
fn drag_window(ui: &mut egui::Ui, rect: egui::Rect, id: &str) {
    if ui.interact(rect, ui.id().with(id), Sense::drag()).drag_started() {
        ui.send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }
}

/// The close button: a round target with a thin X, floating at the window's top-right corner over whatever scrolls
/// under it.
fn close_button(ui: &mut egui::Ui) {
    let p = pal(ui);
    let area = egui::Area::new(egui::Id::new("settings-close")).order(egui::Order::Foreground).anchor(Align2::RIGHT_TOP, vec2(-10.0, (TOP_STRIP - CLOSE) / 2.0)).show(ui.ctx(), |ui| {
        let (rect, resp) = ui.allocate_exact_size(vec2(CLOSE, CLOSE), Sense::click());
        if resp.hovered() {
            ui.painter().circle_filled(rect.center(), CLOSE / 2.0, p.hover);
        }
        let (c, d, color) = (rect.center(), 4.5, if resp.hovered() { p.fg } else { p.muted });
        let stroke = egui::Stroke::new(1.2, color);
        ui.painter().line_segment([c + vec2(-d, -d), c + vec2(d, d)], stroke);
        ui.painter().line_segment([c + vec2(d, -d), c + vec2(-d, d)], stroke);
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Close"));
        resp
    });
    if area.inner.clicked() {
        ui.send_viewport_cmd(egui::ViewportCommand::Close);
    }
}

/// Thin hit zones along the borderless window's edges and corners: the matching resize cursor, and a drag hands
/// the resize to the OS. Corners are registered last so they win over the edges they overlap.
/// ponytail: no zone shrinks for the title bar's close button, whose top 5 px resize instead.
fn resize_zones(ui: &mut egui::Ui) {
    use egui::{pos2, CursorIcon as C, Rect, ResizeDirection as D};
    const E: f32 = 5.0;
    let r = ui.ctx().content_rect();
    let (l, t, rt, b) = (r.left(), r.top(), r.right(), r.bottom());
    let zones = [
        (D::North, C::ResizeVertical, Rect::from_min_max(pos2(l, t), pos2(rt, t + E))),
        (D::South, C::ResizeVertical, Rect::from_min_max(pos2(l, b - E), pos2(rt, b))),
        (D::West, C::ResizeHorizontal, Rect::from_min_max(pos2(l, t), pos2(l + E, b))),
        (D::East, C::ResizeHorizontal, Rect::from_min_max(pos2(rt - E, t), pos2(rt, b))),
        (D::NorthWest, C::ResizeNwSe, Rect::from_min_max(pos2(l, t), pos2(l + 2.0 * E, t + 2.0 * E))),
        (D::NorthEast, C::ResizeNeSw, Rect::from_min_max(pos2(rt - 2.0 * E, t), pos2(rt, t + 2.0 * E))),
        (D::SouthWest, C::ResizeNeSw, Rect::from_min_max(pos2(l, b - 2.0 * E), pos2(l + 2.0 * E, b))),
        (D::SouthEast, C::ResizeNwSe, Rect::from_min_max(pos2(rt - 2.0 * E, b - 2.0 * E), pos2(rt, b))),
    ];
    for (n, (dir, cursor, rect)) in zones.into_iter().enumerate() {
        let resp = ui.interact(rect, ui.id().with(("resize", n)), Sense::drag());
        if resp.hovered() || resp.dragged() {
            ui.ctx().set_cursor_icon(cursor);
        }
        if resp.drag_started() {
            ui.send_viewport_cmd(egui::ViewportCommand::BeginResize(dir));
        }
    }
}

#[cfg(windows)]
fn apply_sidebar_backdrop(cc: &eframe::CreationContext<'_>) -> bool {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::{
        Graphics::Dwm::{DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMSBT_MAINWINDOW, DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE},
        UI::Controls::MARGINS,
    };
    let Ok(handle) = cc.window_handle() else { return false };
    let RawWindowHandle::Win32(handle) = handle.as_raw() else { return false };
    let hwnd = handle.hwnd.get() as windows_sys::Win32::Foundation::HWND;
    let dark = i32::from(cc.egui_ctx.theme() == egui::Theme::Dark);
    let mica = DWMSBT_MAINWINDOW;
    let margins = MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 };
    // The creation context keeps this HWND alive. DWM reads these initialized values synchronously.
    unsafe {
        DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE as u32, (&dark as *const i32).cast(), 4);
        DwmSetWindowAttribute(hwnd, DWMWA_SYSTEMBACKDROP_TYPE as u32, (&mica as *const i32).cast(), 4) >= 0
            && DwmExtendFrameIntoClientArea(hwnd, &margins) >= 0
    }
}

#[cfg(target_os = "macos")]
fn apply_sidebar_backdrop(cc: &eframe::CreationContext<'_>) -> bool {
    window_vibrancy::apply_vibrancy(cc, window_vibrancy::NSVisualEffectMaterial::Sidebar, None, None).is_ok()
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn apply_sidebar_backdrop(_cc: &eframe::CreationContext<'_>) -> bool {
    false
}

pub fn run(page: Option<String>) {
    #[cfg(windows)]
    if !win::claim() {
        win::raise();
        return;
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(window_title())
            .with_icon(crate::app_icon())
            .with_decorations(false)
            .with_transparent(cfg!(any(target_os = "windows", target_os = "macos")))
            .with_resizable(true)
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([740.0, 500.0]),
        centered: true,
        // The DX12 HWND swapchain is opaque. Glow supplies a transparent backbuffer on Windows.
        #[cfg(windows)]
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    let _ = eframe::run_native(
        &window_title(),
        options,
        Box::new(move |cc| {
            crate::setup(&cc.egui_ctx);
            let (mut cfg, mut loaded) = crate::load();
            // First open after an update: the current tiers become the `Default` configuration, saved right away.
            if crate::profiles::ensure(&crate::profiles::dir(), &mut cfg) {
                let _ = crate::save(&cfg, &loaded);
                loaded = serde_json::to_value(&cfg).unwrap_or_default();
            }
            let mut app = Settings::new(cfg, loaded, apply_sidebar_backdrop(cc));
            if let Some(p) = page.as_deref().and_then(|a| Page::parse(a, &app.cfg)) {
                app.page = p;
            }
            Ok(Box::new(app))
        }),
    );
}

/// Opens Settings, or brings the open one to the front.
pub fn open_settings() {
    open_settings_at("");
}

/// Same, on the page `page` names (`--ccat-settings <page>`); an open window only comes forward.
pub fn open_settings_at(page: &str) {
    #[cfg(windows)]
    if win::raise() {
        return;
    }
    let Ok(exe) = crate::usage::exe_path() else { return };
    let mut cmd = std::process::Command::new(exe);
    cmd.arg(usage::SETTINGS_FLAG);
    if !page.is_empty() {
        cmd.arg(page);
    }
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP: no console, and not killed with the terminal that asked.
        cmd.creation_flags(0x0000_0008 | 0x0000_0200);
        // SAFETY: the caller was just clicked, so it may hand the foreground on to the new window.
        unsafe { windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(u32::MAX) };
    }
    let _ = cmd.spawn();
}

#[cfg(windows)]
mod win {
    use super::window_title;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS},
        System::Threading::CreateMutexW,
        UI::WindowsAndMessaging::{FindWindowW, IsIconic, SetForegroundWindow, ShowWindow, SW_RESTORE},
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    /// Takes the single-instance mutex; `false` when another Settings process holds it. The handle lives until exit.
    pub fn claim() -> bool {
        // SAFETY: a named mutex; the handle is kept for the process lifetime when it's ours, closed when it isn't.
        unsafe {
            let h = CreateMutexW(std::ptr::null(), 0, wide(&format!("Local\\ccat-settings-{}", window_title())).as_ptr());
            if h.is_null() {
                return true; // can't tell: open anyway
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(h);
                return false;
            }
            true
        }
    }

    /// Restores and focuses the open Settings window, if there is one.
    pub fn raise() -> bool {
        // SAFETY: a top-level window found by its title; restoring and focusing it takes no pointers.
        unsafe {
            let hwnd = FindWindowW(std::ptr::null(), wide(&window_title()).as_ptr());
            if hwnd.is_null() {
                return false;
            }
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            }
            SetForegroundWindow(hwnd);
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::CONFIG_FILE;
    use std::{fs, time::Instant};

    fn labels(items: &[&Item]) -> Vec<String> {
        items.iter().map(|i| i.label.clone()).collect()
    }

    #[test]
    fn the_sidebar_filters_by_label_whatever_the_case() {
        let cfg = crate::from_raw(serde_json::json!({ "providers": [{ "name": "OpenRouter" }] })); // the built-ins come with it
        let all = items(&cfg);
        assert_eq!(filter(&all, "").len(), all.len(), "no query: everything");
        assert_eq!(filter(&all, "  ").len(), all.len(), "blanks don't filter");
        assert_eq!(labels(&filter(&all, "OPENrou")), ["OpenRouter"]);
        assert_eq!(labels(&filter(&all, "tier")), ["Models & tiers"]);
        assert_eq!(labels(&filter(&all, "backup")), ["Backup & restore"]);
        assert!(filter(&all, "zzz").is_empty());
        let names: Vec<&str> = all.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(names[..13], ["Models & tiers", "Projects", "Orchestrator", "Routing", "Gateway", "Quota schedule", "Token saving", "Display", "Backup & restore", "About", "Dashboard", "Analytics", "History"]);
        assert_eq!(names[13..], ["Claude", "Antigravity", "Codex", "Ollama", "Gemini Web", "Kiro", "OpenCode Free", "OpenRouter", "Add endpoint"], "Claude, the built-ins, then endpoints by name");
        assert_eq!((Page::parse("codex", &cfg), Page::parse("ChatGPT", &cfg)), (Some(Page::ChatGpt), Some(Page::ChatGpt)), "the old page name still opens it");
        assert_eq!((Page::parse("quota", &cfg), Page::parse("schedule", &cfg), Page::parse("5h", &cfg)), (Some(Page::Schedule), Some(Page::Schedule), Some(Page::Schedule)));
        assert_eq!(Page::parse("models", &cfg), Some(Page::Models), "the first word of a label is enough");
        assert_eq!(Page::parse("orchestrator", &cfg), Some(Page::Orchestrator));
        assert_eq!(Page::parse("backup", &cfg), Some(Page::Backup));
        assert_eq!(Page::parse("backup & restore", &cfg), Some(Page::Backup));
        assert_eq!((Page::parse("analytics", &cfg), Page::parse("History", &cfg)), (Some(Page::Analytics), Some(Page::History)));
        assert_eq!(Page::parse("dashboard", &cfg), Some(Page::Dashboard), "--ccat-settings dashboard");
        assert_eq!(Page::parse("openrouter", &cfg), Some(Page::Endpoint(5)), "after the five built-ins");
        assert_eq!(Page::parse("kiro", &cfg), Some(Page::Kiro));
        assert_eq!(Page::parse("add", &cfg), None);
    }

    #[test]
    fn off_providers_move_to_the_bottom_of_the_provider_list() {
        let mut cfg = crate::from_raw(serde_json::json!({ "providers": [
            { "name": "Antigravity", "antigravity": true, "disabled": true },
            { "name": "OpenRouter" }
        ] }));
        cfg.claude_off = true;
        let prov_names: Vec<String> = items(&cfg)
            .into_iter()
            .filter(|i| i.group == Group::Providers)
            .map(|i| i.label)
            .collect();
        assert_eq!(
            prov_names,
            ["Codex", "Ollama", "Gemini Web", "Kiro", "OpenCode Free", "OpenRouter", "Claude", "Antigravity", "Add endpoint"]
        );
    }

    #[test]
    fn every_migrated_opencode_provider_remains_visible() {
        let cfg = crate::from_raw(serde_json::json!({ "providers": [
            { "name": "Free A", "url": "https://opencode.ai/inference/openai/v1" },
            { "name": "Free B", "url": "https://opencode.ai/inference/openai/v1" }
        ] }));
        let all = items(&cfg);
        assert_eq!(labels(&filter(&all, "Free")), ["Free A", "Free B"]);
        assert!(all.iter().filter(|i| i.label.starts_with("Free ")).all(|i| matches!(i.page, Page::OpenCode(_))));
    }

    /// Only the four built-in providers carry a logo: the white marks are tinted, the brand ones keep their colours; every
    /// other item (pages, endpoints, "Add endpoint") stays a drawn glyph. The embedded files decode.
    #[test]
    fn provider_items_use_their_logo_and_the_rest_keep_the_glyph() {
        let cfg = crate::from_raw(serde_json::json!({ "providers": [{ "name": "OpenRouter" }] }));
        let logo = |label: &str| {
            let it = items(&cfg).into_iter().find(|i| i.label == label).unwrap();
            glyph::art(it.glyph).map(|a| (a.file, a.mono))
        };
        assert_eq!(logo("Claude"), Some(("claude-code.png", false)));
        assert_eq!(logo("Antigravity"), Some(("google-antigravity.png", false)));
        assert_eq!(logo("Codex"), Some(("openai-chatgpt.png", true)), "stored as ChatGPT, shown as Codex");
        assert_eq!(logo("Ollama"), Some(("ollama-dark.png", true)));
        for plain in ["Models & tiers", "Routing", "Quota schedule", "Token saving", "Display", "Backup & restore", "About", "Dashboard", "Analytics", "History", "Gemini Web", "OpenRouter", "Add endpoint"] {
            assert_eq!(logo(plain), None, "{plain}");
        }
        for g in [Glyph::Claude, Glyph::Antigravity, Glyph::ChatGpt, Glyph::Ollama] {
            let icon = eframe::icon_data::from_png_bytes(glyph::art(g).unwrap().png).unwrap();
            assert_eq!((icon.width, icon.height), (96, 96), "{g:?}");
            // The decoded mark paints through a real context without a window.
            let ctx = egui::Context::default();
            let mut out = ctx.run_ui(Default::default(), |ui| {
                let mut logos = glyph::Logos::default();
                assert!(logos.paint(ui, egui::pos2(20.0, 20.0), 18.0, g, egui::Color32::WHITE, 0.5), "{g:?}");
                assert!(!logos.paint(ui, egui::pos2(20.0, 20.0), 18.0, Glyph::Link, egui::Color32::WHITE, 1.0));
            });
            out.textures_delta.clear();
        }
    }

    /// The two windows share one file: what another process wrote is picked up, an edit not yet saved survives it, and
    /// a later save leaves the fields it didn't change as the other process left them.
    #[test]
    fn reload_does_not_clobber_and_a_save_keeps_what_it_did_not_change() {
        let _files = CONFIG_FILE.lock().unwrap_or_else(|e| e.into_inner());
        let path = crate::config_path();
        let _ = fs::remove_dir_all(path.parent().unwrap());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"recents":["a"]}"#).unwrap();
        let (cfg, loaded) = crate::load();
        let mut s = Settings::new(cfg, loaded, false);
        let other_process = |json: &str| {
            std::thread::sleep(Duration::from_millis(30)); // a new modified time
            fs::write(&path, json).unwrap();
        };
        let poll = |s: &mut Settings, busy| {
            s.disk.polled = Instant::now() - Duration::from_secs(2);
            s.sync(busy);
        };

        other_process(r#"{"recents":["a"],"bypass":true}"#);
        poll(&mut s, true);
        assert!(!s.cfg.bypass, "mid-edit: the change waits");
        poll(&mut s, false);
        assert!(s.cfg.bypass, "picked up once nothing is being edited");

        s.cfg.recents = vec!["mine".into()];
        other_process(r#"{"recents":["a"],"bypass":true,"fail_on_limit":true}"#);
        poll(&mut s, false);
        assert!(s.cfg.fail_on_limit && s.cfg.bypass, "their newer fields come in");
        assert_eq!(s.cfg.recents, ["mine"], "an edit not saved yet isn't overwritten by the reload");

        s.cfg.no_paid_fallback = true;
        s.save();
        let disk: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!((disk["no_paid_fallback"].as_bool(), disk["bypass"].as_bool(), disk["fail_on_limit"].as_bool()), (Some(true), Some(true), Some(true)), "this save keeps theirs");
        assert_eq!(disk["recents"], serde_json::json!(["mine"]));

        // Unreadable file: what is in memory stays, and the file is not moved aside.
        other_process("{ not json");
        poll(&mut s, false);
        assert!(s.cfg.no_paid_fallback && path.exists());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
