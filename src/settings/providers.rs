//! What the provider pages share: one `ProvidersEditor` holds the background work (model fetches, sign-ins, account
//! checks) and the rename being typed, whichever page is showing; the pages themselves live with their providers
//! (`providers::<x>::page`). Renames and deletes also rewrite the profile files (see `rename_provider`,
//! `delete_provider`); everything else just edits `Config`, and the Settings window saves it.

use crate::settings::type_scale as ty;
use crate::{antigravity, chatgpt, check_rename, delete_provider, fetch_models, icon_btn, pal, profiles, rename_provider, Config, Icon, Provider};
use eframe::egui::{self, vec2, Align, Align2, Color32, FontId, Layout, RichText, Sense, TextEdit};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    time::{Duration, Instant},
};

const ROW: f32 = 28.0;

/// A model list: the ids, and (ChatGPT only) what is known of each.
type Fetched = Result<(Vec<String>, Vec<chatgpt::ChatgptModel>, Vec<crate::kiro::KiroModel>), String>;

/// A sign-in running in the background (the browser round-trip).
pub(crate) struct LoginJob<T> {
    pub(crate) url: String,
    pub(crate) cancel: Arc<AtomicBool>,
    pub(crate) rx: mpsc::Receiver<Result<T, String>>,
}

#[derive(Clone, Copy)]
pub(crate) enum LoginAction {
    OpenBrowser,
    CopyLink,
}

impl LoginAction {
    pub(crate) fn dispatch(self, ui: &egui::Ui, url: &str) {
        match self {
            Self::OpenBrowser => crate::open_browser(url),
            Self::CopyLink => ui.ctx().copy_text(url.to_owned()),
        }
    }
}

pub(crate) fn login_menu(ui: &mut egui::Ui, label: &str, tip: &str) -> Option<LoginAction> {
    browser_menu(ui, label, tip, "Open in default browser")
}

pub(crate) fn browser_menu(ui: &mut egui::Ui, label: &str, tip: &str, open_label: &str) -> Option<LoginAction> {
    let button = egui::Button::new((
        RichText::new(label).size(ty::BODY),
        egui::Atom::custom(egui::Id::new("login-menu-chevron"), vec2(10.0, 10.0)),
    )).atom_ui(ui);
    if let Some((_, rect)) = button.custom_rects().next() {
        super::chevron(ui, rect.center(), false);
    }
    let choice = egui::Popup::menu(&button.response).show(|ui| {
        super::style(ui);
        ui.set_width(200.0);
        for (label, action) in [(open_label, LoginAction::OpenBrowser), ("Copy link", LoginAction::CopyLink)] {
            if ui.add(egui::Button::new(label).frame(false).min_size(vec2(ui.available_width(), 30.0))).clicked() {
                ui.close();
                return Some(action);
            }
        }
        None
    });
    button.response.on_hover_text(tip);
    choice.and_then(|popup| popup.inner)
}

impl<T> LoginJob<T> {
    pub(crate) fn show(&self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(RichText::new("Waiting for browser sign-in…").family(crate::anthropic_italic()).size(ty::DETAIL).color(pal(ui).muted));
            if let Some(action) = login_menu(ui, "Sign-in link", "Open or copy the current sign-in link.") {
                action.dispatch(ui, &self.url);
            }
            if super::button(ui, "Cancel").clicked() {
                self.cancel.store(true, Ordering::Relaxed);
            }
        });
    }
}

pub(crate) fn report_sign_in<T>(provider: &str, result: &Result<T, String>) {
    match result {
        Ok(_) => crate::common::notify(provider, "Sign-in complete."),
        Err(error) if matches!(error.as_str(), "Sign-in cancelled." | "Login canceled by user") => {}
        Err(_) => crate::common::notify(provider, "Sign-in failed. See Settings for details."),
    }
}

#[derive(Default)]
pub struct ProvidersEditor {
    /// The endpoint being renamed (index in `Config::providers`) and the text so far; `focus` grabs the keyboard once.
    pub(crate) rename: Option<(usize, String)>,
    pub(crate) focus: bool,
    pub(crate) rename_err: String,
    /// Model-list fetches in flight, by provider name, and the last error per provider.
    fetches: Vec<(String, mpsc::Receiver<Fetched>)>,
    /// Antigravity model scans in flight: `(None = all enabled accounts, Some(email) = single account, results)`.
    ag_scans: Vec<(Option<String>, mpsc::Receiver<Vec<(String, Result<Vec<String>, String>)>>)>,
    /// Antigravity per-account full checks in flight (plan + models + quota), by email.
    pub(crate) ag_checks: HashMap<String, mpsc::Receiver<Result<(Result<String, String>, Result<Vec<String>, String>), String>>>,
    /// Antigravity accounts whose per-model toggle list is expanded in Settings → Providers.
    pub(crate) ag_expanded: HashSet<String>,
    pub(crate) fetch_errs: HashMap<String, String>,
    pub(crate) login: Option<LoginJob<antigravity::Account>>,
    pub(crate) login_err: String,
    pub(crate) gpt_login: Option<LoginJob<chatgpt::LoginOutcome>>,
    pub(crate) gpt_err: String,
    pub(crate) gpt_note: String,
    pub(crate) kiro_login: Option<LoginJob<crate::kiro::KiroAccount>>,
    pub(crate) kiro_err: String,
    pub(crate) kiro_import: String,
    pub(crate) kiro_import_rx: Option<mpsc::Receiver<Result<crate::kiro::KiroAccount, String>>>,
    pub(crate) kiro_auto_rx: Option<mpsc::Receiver<Result<Vec<crate::kiro::KiroAccount>, String>>>,
    pub(crate) kiro_checks: HashMap<String, mpsc::Receiver<Result<crate::kiro::KiroAccount, String>>>,
    pub(crate) kiro_check_errs: HashMap<String, String>,
    kiro_signed_in: bool,
    /// Cached `(codex_slot, official_slot)` states per `ChatgptAccount::key` (refreshed every 3s so UI stays 60 FPS).
    gpt_state: HashMap<String, (Instant, chatgpt::SlotState, chatgpt::SlotState)>,
    /// A ChatGPT sign-in finished since `take_gpt_signed_in` was last asked: its usage is to be fetched again.
    gpt_signed_in: bool,
    /// Accounts being looked up again (Antigravity by email: its plan; ChatGPT by key), and the answer to come.
    pub(crate) checking: HashMap<String, mpsc::Receiver<Result<String, String>>>,
}

/// What an endpoint's page asks for; `ProvidersEditor::apply` carries it out.
pub(crate) enum Act {
    Delete(usize),
    Rename(usize, String),
}

/// A model-list request on its own thread. Antigravity asks with its first account that's on.
fn start_fetch(ctx: &egui::Context, p: &Provider) -> Result<mpsc::Receiver<Fetched>, String> {
    if p.gemini_web {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Ok((crate::providers::gemini_web::default_models(), Vec::new(), Vec::new())));
            ctx.request_repaint();
        });
        return Ok(rx);
    }
    if p.kiro {
        let (tx, rx) = mpsc::channel();
        let (ctx, accounts, key) = (ctx.clone(), p.kiro_accounts.clone(), p.key.clone());
        std::thread::spawn(move || {
            let _ = tx.send(crate::kiro::list_models_from_provider(&accounts, &key).map(|m| (m.iter().map(|x| x.id.clone()).collect(), Vec::new(), m)));
            ctx.request_repaint();
        });
        return Ok(rx);
    }
    if p.ollama {
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        let url = p.url.clone();
        let key = (!p.key.trim().is_empty()).then(|| p.key.clone());
        std::thread::spawn(move || {
            let _ = tx.send(crate::ollama::list_models(&url, key.as_deref()).map(|ids| (ids, Vec::new(), Vec::new())));
            ctx.request_repaint();
        });
        return Ok(rx);
    }
    if p.chatgpt {
        if !p.chatgpt_accounts.iter().any(|a| a.usable()) {
            return Err("Sign in to at least one Codex account (and turn it on) first.".into());
        }
        let accounts = p.chatgpt_accounts.clone();
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(chatgpt::list_models_for_accounts(&accounts).map(|m| (m.iter().map(|x| x.slug.clone()).collect(), m, Vec::new())));
            ctx.request_repaint();
        });
        return Ok(rx);
    }
    if p.antigravity {
        return Err("Use scan_antigravity_all for Antigravity.".into());
    }
    if p.url.trim().is_empty() {
        return Err("Set a URL first.".into());
    }
    let (tx, rx) = mpsc::channel();
    let (p, ctx) = (p.clone(), ctx.clone());
    std::thread::spawn(move || {
        let models = match () {
            _ if p.is_opencode() => crate::providers::opencode::fetch_models(&p.url),
            _ if p.openai => crate::providers::openai::fetch_models(&p.url, &p.key),
            _ => fetch_models(&p.url, &p.key),
        }
        .map(|ids| (ids, Vec::new(), Vec::new()));
        let _ = tx.send(models);
        ctx.request_repaint();
    });
    Ok(rx)
}

impl<T> Drop for LoginJob<T> {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Drop for ProvidersEditor {
    fn drop(&mut self) {
        if let Some(job) = &self.login {
            job.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(job) = &self.gpt_login {
            job.cancel.store(true, Ordering::Relaxed);
        }
        if let Some(job) = &self.kiro_login {
            job.cancel.store(true, Ordering::Relaxed);
        }
    }
}

/// A provider page's header, 40 high: `add` lays out the controls on the right first (right to left: its on/off
/// switch, rename, delete), then the provider's `name`.
pub(crate) fn head(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    let w = ui.available_width();
    ui.allocate_ui_with_layout(vec2(w, 40.0), Layout::right_to_left(Align::Center), |ui| {
        ui.set_min_size(vec2(w, 40.0));
        add(ui);
    });
    ui.add_space(4.0);
}

/// The provider's name as the page's heading, greyed while it is off.
pub(crate) fn name(ui: &mut egui::Ui, text: &str, on: bool) {
    let p = pal(ui);
    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
        ui.add(egui::Label::new(super::title(text).color(if on { p.fg } else { p.muted })).truncate());
    });
}

/// The section header's left end: its title, then how many models the provider offers in grey.
pub(crate) fn count(ui: &mut egui::Ui, title: &str, n: usize) {
    let p = pal(ui);
    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
        ui.label(RichText::new(title).size(ty::SECTION).color(p.fg));
        let text = if n == 0 { "· No models yet — fetch the list".to_string() } else { format!("· {n} model{}", if n == 1 { "" } else { "s" }) };
        ui.label(RichText::new(text).size(ty::CAPTION).color(p.subtle));
    });
}

/// One row of `ROW` height. `add` lays out the right-hand controls first (right to left), then a left-to-right
/// layout takes what's left; `hot` says the pointer is over the row, which is when a trash icon shows.
pub(crate) fn row(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui, bool)) {
    let w = ui.available_width();
    let hot = ui.rect_contains_pointer(egui::Rect::from_min_size(ui.cursor().min, vec2(w, ROW)));
    ui.allocate_ui_with_layout(vec2(w, ROW), Layout::right_to_left(Align::Center), |ui| {
        ui.set_min_size(vec2(w, ROW));
        add(ui, hot);
    });
}

/// The row's trash slot: the icon while hovered, else the same space left empty so nothing shifts.
pub(crate) fn trash(ui: &mut egui::Ui, hot: bool, tip: &str) -> bool {
    if hot {
        icon_btn(ui, Icon::Delete).on_hover_text(tip).clicked()
    } else {
        ui.allocate_space(vec2(28.0, 28.0));
        false
    }
}

/// One icon slot on a row: a spinner while busy, an icon button while hovered, else blank space so nothing shifts.
pub(crate) fn action_slot(ui: &mut egui::Ui, hot: bool, busy: bool, icon: Icon, tip: &str) -> bool {
    if busy {
        ui.add_sized([28.0, 28.0], egui::Spinner::new().size(13.0));
        false
    } else if hot {
        icon_btn(ui, icon).on_hover_text(tip).clicked()
    } else {
        ui.allocate_space(vec2(28.0, 28.0));
        false
    }
}

/// The row's reload slot, left of the trash: while hovered (or busy), else the same space left empty.
pub(crate) fn reload(ui: &mut egui::Ui, hot: bool, busy: bool, tip: &str) -> bool {
    action_slot(ui, hot, busy, Icon::Reload, tip)
}

/// The plan, small and rounded with a faint green tint.
pub(crate) fn badge(ui: &mut egui::Ui, text: &str, on: bool) -> Option<egui::Response> {
    if text.is_empty() {
        return None;
    }
    let (green, fade) = (profiles::green(ui), if on { 1.0 } else { 0.5 });
    let galley = ui.painter().layout_no_wrap(text.to_string(), FontId::proportional(ty::CAPTION), green);
    let (rect, resp) = ui.allocate_exact_size(galley.size() + vec2(10.0, 4.0), Sense::click());
    ui.painter().rect_filled(rect, 8.0, green.gamma_multiply(0.16 * fade));
    ui.painter().galley_with_override_text_color(rect.center() - galley.size() / 2.0, galley, green.gamma_multiply(fade));
    Some(resp)
}

/// A line of small text under a row or a card, on the same left edge as what it sits in.
pub(crate) fn note(ui: &mut egui::Ui, text: &str, color: Color32) {
    ui.add(egui::Label::new(RichText::new(text).size(ty::CAPTION).color(color)).wrap());
}

/// `label` and a text field; a secret shows as dots unless it has the keyboard.
pub(crate) fn field(ui: &mut egui::Ui, label: &str, text: &mut String, id: egui::Id, secret: bool, hint: &str) {
    let p = pal(ui);
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(vec2(52.0, 24.0), Sense::hover());
        ui.painter().text(rect.left_center(), Align2::LEFT_CENTER, label, FontId::proportional(ty::CAPTION), p.subtle);
        let masked = secret && !ui.memory(|m| m.has_focus(id));
        ui.add(TextEdit::singleline(text).margin(crate::INPUT_PADDING).id(id).password(masked).hint_text(hint).desired_width(ui.available_width()));
    });
}

impl ProvidersEditor {
    /// A rename is being typed: Esc and Enter belong to it.
    pub fn active(&self) -> bool {
        self.rename.is_some()
    }

    /// A sign-in is waiting on the browser, which takes focus away from the window.
    pub fn signing_in(&self) -> bool {
        self.login.is_some() || self.gpt_login.is_some() || self.kiro_login.is_some()
    }

    /// `(codex_slot, official_slot)` states of a ChatGPT account, looked up on disk at most every 3 seconds.
    pub(crate) fn gpt_slots(&mut self, acc: &chatgpt::ChatgptAccount) -> (chatgpt::SlotState, chatgpt::SlotState) {
        let sig = format!("{}:{}:{}:{}", acc.key, acc.eff_codex_key(), acc.eff_official_key(), acc.granted);
        let fresh = self.gpt_state.get(&sig).filter(|(at, ..)| at.elapsed() < Duration::from_secs(3));
        match fresh {
            Some((_, cx, of)) => (*cx, *of),
            None => {
                let v = chatgpt::account_slots(acc);
                self.gpt_state.insert(sig, (Instant::now(), v.0, v.1));
                v
            }
        }
    }

    pub(crate) fn clear_gpt_slots(&mut self) {
        self.gpt_state.clear();
    }

    pub(crate) fn ag_scanning_all(&self) -> bool {
        self.ag_scans.iter().any(|(scope, _)| scope.is_none())
    }

    pub(crate) fn ag_scanning_account(&self, email: &str) -> bool {
        self.ag_scans.iter().any(|(scope, _)| scope.as_deref() == Some(email))
    }

    /// Scans `fetchAvailableModels` across every enabled Google account in parallel.
    pub(crate) fn scan_antigravity_all(&mut self, ctx: &egui::Context, p: &Provider) {
        if self.ag_scanning_all() {
            return;
        }
        if p.accounts.is_empty() {
            self.fetch_errs.insert(p.name.clone(), "Add a Google account first.".into());
            return;
        }
        let enabled: Vec<antigravity::Account> = p.accounts.iter().filter(|a| !a.disabled).cloned().collect();
        if enabled.is_empty() {
            self.fetch_errs.insert(p.name.clone(), "Turn on a Google account first.".into());
            return;
        }
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(antigravity::scan_models(&enabled));
            ctx.request_repaint();
        });
        self.ag_scans.push((None, rx));
        self.fetch_errs.remove(&p.name);
    }

    /// Scans `fetchAvailableModels` for a single Google account and updates the provider's model list.
    pub(crate) fn scan_antigravity_account(&mut self, ctx: &egui::Context, acc: &antigravity::Account) {
        if self.ag_scanning_account(&acc.email) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let (a, ctx) = (acc.clone(), ctx.clone());
        std::thread::spawn(move || {
            let email = a.email.clone();
            let _ = tx.send(vec![(email, antigravity::list_models(&a))]);
            ctx.request_repaint();
        });
        self.ag_scans.push((Some(acc.email.clone()), rx));
        self.fetch_errs.remove(crate::AG_NAME);
    }

    /// Refreshes a single Google account's plan, enabled models, and quota.
    pub(crate) fn check_antigravity_account(&mut self, ctx: &egui::Context, acc: &antigravity::Account) {
        if self.ag_checks.contains_key(&acc.email) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let (a, ctx) = (acc.clone(), ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(antigravity::inspect(&a));
            crate::usage::refresh(false, true, false, false, false, false);
            ctx.request_repaint();
        });
        self.ag_checks.insert(acc.email.clone(), rx);
        self.fetch_errs.remove(crate::AG_NAME);
    }

    /// Starts a model-list fetch for `p`; its answer lands in `poll`, an error in `fetch_errs`.
    pub(crate) fn fetch(&mut self, ctx: &egui::Context, p: &Provider) {
        if p.antigravity {
            self.scan_antigravity_all(ctx, p);
            return;
        }
        match start_fetch(ctx, p) {
            Ok(rx) => {
                self.fetches.push((p.name.clone(), rx));
                self.fetch_errs.remove(&p.name);
            }
            Err(e) => {
                self.fetch_errs.insert(p.name.clone(), e);
            }
        }
    }

    /// Whether a ChatGPT sign-in finished since the last call.
    pub(crate) fn take_gpt_signed_in(&mut self) -> bool {
        std::mem::take(&mut self.gpt_signed_in)
    }

    /// Whether a Kiro account was added/checked since the last call.
    pub(crate) fn take_kiro_signed_in(&mut self) -> bool {
        std::mem::take(&mut self.kiro_signed_in)
    }

    pub(crate) fn start_kiro_auto_import(&mut self, ctx: &egui::Context) {
        if self.kiro_auto_rx.is_some() {
            return;
        }
        self.kiro_err.clear();
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(crate::kiro::auto_import_accounts());
            ctx.request_repaint();
        });
        self.kiro_auto_rx = Some(rx);
    }

    pub(crate) fn start_kiro_import(&mut self, ctx: &egui::Context) {
        if self.kiro_import_rx.is_some() || self.kiro_import.trim().is_empty() {
            return;
        }
        self.kiro_err.clear();
        let raw = self.kiro_import.clone();
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(crate::kiro::import_token_or_key(&raw));
            ctx.request_repaint();
        });
        self.kiro_import_rx = Some(rx);
    }

    pub(crate) fn check_kiro_account(&mut self, ctx: &egui::Context, acc: crate::kiro::KiroAccount) {
        let id = acc.stable_id();
        if self.kiro_checks.contains_key(&id) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let mut next = acc;
            let res = if !next.is_api_key() {
                match crate::kiro::refresh_account(&next, None) {
                    Ok(r) => {
                        next = r;
                        crate::kiro::fetch_account_usage(&mut next).map(|_| next)
                    }
                    Err(e) => Err(e.failure().message),
                }
            } else {
                Ok(next)
            };
            let _ = tx.send(res);
            crate::usage::refresh(false, false, false, false, false, true);
            ctx.request_repaint();
        });
        self.kiro_checks.insert(id, rx);
    }

    pub fn poll(&mut self, cfg: &mut Config) {
        // Accounts looked up again: ChatGPT (unused plan string) and Antigravity (plan + models).
        let mut plans = Vec::new();
        self.checking.retain(|who, rx| match rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) => true,
            Ok(r) => {
                plans.push((who.clone(), r));
                false
            }
            Err(_) => false,
        });
        for (who, r) in plans {
            match r {
                Ok(plan) => {
                    if let Some(a) = cfg.providers.iter_mut().filter(|p| p.antigravity).flat_map(|p| p.accounts.iter_mut()).find(|a| a.email == who) {
                        a.plan = plan;
                    }
                }
                Err(e) => {
                    self.fetch_errs.insert(crate::AG_NAME.to_string(), format!("{}: {e}", who.split('@').next().unwrap_or(&who)));
                }
            }
        }
        let mut ag_checked = Vec::new();
        self.ag_checks.retain(|who, rx| match rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) => true,
            Ok(r) => {
                ag_checked.push((who.clone(), r));
                false
            }
            Err(_) => false,
        });
        if !ag_checked.is_empty() {
            let mut errs = Vec::new();
            let mut models_updated = false;
            if let Some(p) = cfg.providers.iter_mut().find(|p| p.antigravity) {
                for (who, r) in ag_checked {
                    let alias = who.split('@').next().unwrap_or(&who);
                    match r {
                        Ok((plan_res, models_res)) => {
                            if let Some(a) = p.accounts.iter_mut().find(|a| a.email == who) {
                                match plan_res {
                                    Ok(plan) => a.plan = plan,
                                    Err(e) => errs.push(format!("{alias}: {e}")),
                                }
                                match models_res {
                                    Ok(models) => {
                                        a.models = models;
                                        models_updated = true;
                                    }
                                    Err(e) => errs.push(format!("{alias}: {e}")),
                                }
                            }
                        }
                        Err(e) => errs.push(format!("{alias}: {e}")),
                    }
                }
                if models_updated {
                    antigravity::sync_provider_models(&mut p.models, &p.accounts);
                }
            }
            if errs.is_empty() {
                self.fetch_errs.remove(crate::AG_NAME);
            } else {
                self.fetch_errs.insert(crate::AG_NAME.to_string(), errs.join(" · "));
            }
        }
        let mut ag_done = Vec::new();
        self.ag_scans.retain(|(_, rx)| match rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) => true,
            Ok(r) => {
                ag_done.push(r);
                false
            }
            Err(_) => false,
        });
        for results in ag_done {
            let mut errs = Vec::new();
            let mut any_ok = false;
            if let Some(p) = cfg.providers.iter_mut().find(|p| p.antigravity) {
                for (email, res) in results {
                    let alias = email.split('@').next().unwrap_or(&email);
                    match res {
                        Ok(models) => {
                            if let Some(a) = p.accounts.iter_mut().find(|a| a.email == email) {
                                a.models = models;
                                any_ok = true;
                            }
                        }
                        Err(e) => errs.push(format!("{alias}: {e}")),
                    }
                }
                if any_ok {
                    antigravity::sync_provider_models(&mut p.models, &p.accounts);
                }
            }
            if errs.is_empty() {
                self.fetch_errs.remove(crate::AG_NAME);
                if any_ok {
                    crate::common::notify("Antigravity", "Model scan complete.");
                }
            } else {
                crate::common::notify("Antigravity", "Some accounts could not be scanned. See Settings for details.");
                self.fetch_errs.insert(crate::AG_NAME.to_string(), errs.join(" · "));
            }
        }
        let mut done = Vec::new();
        self.fetches.retain(|(name, rx)| match rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) => true,
            Ok(r) => {
                done.push((name.clone(), r));
                false
            }
            Err(_) => false,
        });
        for (name, r) in done {
            match (r, cfg.providers.iter_mut().find(|p| p.name == name)) {
                (Ok((mut models, meta, kiro_meta)), Some(p)) => {
                    if p.free_only && !p.is_opencode() {
                        models.retain(|m| crate::providers::openai::is_free(m));
                    }
                    p.models = models;
                    if p.kiro {
                        p.kiro_models = kiro_meta;
                    }
                    if p.chatgpt {
                        // What the answer leaves out (the official `/models` may carry no names or levels) stays as the last fetch knew it.
                        let old = std::mem::replace(&mut p.chatgpt_models, meta);
                        for m in &mut p.chatgpt_models {
                            if let Some(o) = old.iter().find(|o| o.slug == m.slug) {
                                if m.name.is_empty() {
                                    m.name = o.name.clone();
                                }
                                if m.default_effort.is_empty() {
                                    m.default_effort = o.default_effort.clone();
                                }
                                if m.efforts.is_empty() {
                                    m.efforts = o.efforts.clone();
                                }
                                if m.fast.is_none() {
                                    m.fast = o.fast;
                                }
                                if m.on_codex.is_none() {
                                    m.on_codex = o.on_codex;
                                }
                                if m.on_official.is_none() {
                                    m.on_official = o.on_official;
                                }
                            }
                        }
                    }
                    self.fetch_errs.remove(&name);
                    crate::common::notify("Model catalog", &format!("{} models available.", p.models.len()));
                }
                (Err(e), _) => {
                    crate::common::notify("Model catalog", "Fetch failed. See Settings for details.");
                    self.fetch_errs.insert(name, e);
                }
                _ => {}
            }
        }
        if let Some(r) = self.login.as_ref().and_then(|j| j.rx.try_recv().ok()) {
            report_sign_in("Antigravity", &r);
            match r {
                Ok(acc) => {
                    if let Some(p) = cfg.providers.iter_mut().find(|p| p.antigravity) {
                        // Signing in again refreshes that account (and keeps its switch) instead of duplicating it.
                        match p.accounts.iter_mut().find(|a| a.email == acc.email) {
                            Some(a) => {
                                let models = if acc.models.is_empty() { std::mem::take(&mut a.models) } else { acc.models };
                                let disabled_models = std::mem::take(&mut a.disabled_models);
                                *a = antigravity::Account { disabled: a.disabled, models, disabled_models, ..acc };
                            }
                            None => p.accounts.push(acc),
                        }
                        antigravity::sync_provider_models(&mut p.models, &p.accounts);
                    }
                }
                Err(e) => self.login_err = e,
            }
            self.login = None;
        }
        if let Some(r) = self.gpt_login.as_ref().and_then(|j| j.rx.try_recv().ok()) {
            report_sign_in("Codex", &r);
            match r {
                Ok(out) => {
                    if let Some(p) = cfg.providers.iter_mut().find(|p| p.chatgpt) {
                        self.gpt_note = chatgpt::apply_login(&mut p.chatgpt_accounts, out).unwrap_or_default();
                    }
                    self.gpt_state.clear();
                    self.gpt_signed_in = true;
                    self.gpt_err.clear();
                    if cfg.chatgpt_note == 0 {
                        cfg.chatgpt_note = 1;
                    }
                }
                Err(e) => self.gpt_err = e,
            }
            self.gpt_login = None;
        }
        if let Some(r) = self.kiro_login.as_ref().and_then(|j| j.rx.try_recv().ok()) {
            report_sign_in("Kiro", &r);
            match r {
                Ok(acc) => {
                    upsert_kiro_account(cfg, acc);
                    self.kiro_signed_in = true;
                    self.kiro_err.clear();
                }
                Err(e) => self.kiro_err = e,
            }
            self.kiro_login = None;
        }
        if let Some(r) = self.kiro_import_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            crate::common::notify("Kiro import", if r.is_ok() { "Account imported." } else { "Import failed. See Settings for details." });
            match r {
                Ok(acc) => {
                    upsert_kiro_account(cfg, acc);
                    self.kiro_import.clear();
                    self.kiro_signed_in = true;
                    self.kiro_err.clear();
                }
                Err(e) => self.kiro_err = e,
            }
            self.kiro_import_rx = None;
        }
        if let Some(r) = self.kiro_auto_rx.as_ref().and_then(|rx| rx.try_recv().ok()) {
            match r {
                Ok(list) => {
                    for acc in list {
                        upsert_kiro_account(cfg, acc);
                    }
                    self.kiro_signed_in = true;
                    self.kiro_err.clear();
                }
                Err(e) => self.kiro_err = e,
            }
            self.kiro_auto_rx = None;
        }
        let mut kiro_done = Vec::new();
        self.kiro_checks.retain(|id, rx| match rx.try_recv() {
            Err(mpsc::TryRecvError::Empty) => true,
            Ok(r) => {
                kiro_done.push((id.clone(), r));
                false
            }
            Err(_) => false,
        });
        for (id, r) in kiro_done {
            match r {
                Ok(acc) => {
                    self.kiro_check_errs.remove(&id);
                    upsert_kiro_account(cfg, acc);
                }
                Err(e) => {
                    self.kiro_check_errs.insert(id, e);
                }
            }
        }
    }

    /// The fetch button of a provider's toolbar, or a spinner while its list is coming.
    pub(crate) fn fetch_btn(&mut self, ui: &mut egui::Ui, p: &Provider) {
        let busy = if p.antigravity {
            self.ag_scanning_all()
        } else {
            self.fetches.iter().any(|(n, _)| *n == p.name)
        };
        let tip = if p.antigravity {
            "Scan models across all enabled Google accounts"
        } else {
            "Fetch model list"
        };
        if busy {
            ui.add_sized([28.0, 28.0], egui::Spinner::new().size(14.0));
        } else if icon_btn(ui, Icon::Fetch).on_hover_text(tip).clicked() {
            self.fetch(ui.ctx(), p);
        }
    }

    /// A new endpoint, named and ready to be renamed; its index in `Config::providers`.
    pub fn add(&mut self, cfg: &mut Config) -> usize {
        let names: Vec<String> = cfg.providers.iter().map(|p| p.name.clone()).collect();
        let name = profiles::unique(&names, "Provider");
        cfg.providers.push(Provider { name: name.clone(), ..Default::default() });
        (self.rename, self.focus, self.rename_err) = (Some((cfg.providers.len() - 1, name)), true, String::new());
        cfg.providers.len() - 1
    }

    /// Carries out what an endpoint's page asked for.
    pub fn apply(&mut self, cfg: &mut Config, act: Act) {
        match act {
            Act::Delete(i) => {
                self.fetch_errs.remove(&cfg.providers[i].name);
                delete_provider(cfg, &profiles::dir(), i);
                (self.rename, self.rename_err) = (None, String::new());
            }
            Act::Rename(i, new) => {
                let old = cfg.providers[i].name.clone();
                rename_provider(cfg, &profiles::dir(), i, &new);
                for (n, _) in self.fetches.iter_mut().filter(|(n, _)| *n == old) {
                    *n = new.clone();
                }
                if let Some(e) = self.fetch_errs.remove(&old) {
                    self.fetch_errs.insert(new, e);
                }
                (self.rename, self.rename_err) = (None, String::new());
            }
        }
    }

    /// The rename being typed, as the action that applies it; when it can't be, the reason is kept for `note`.
    pub(crate) fn commit_rename(&mut self, cfg: &Config, i: usize) -> Option<Act> {
        let (_, text) = self.rename.as_ref()?;
        match check_rename(&cfg.providers, i, text) {
            Ok(new) => Some(Act::Rename(i, new)),
            Err(e) => {
                self.rename_err = e;
                None
            }
        }
    }
}

fn upsert_kiro_account(cfg: &mut Config, acc: crate::kiro::KiroAccount) {
    if let Some(p) = cfg.providers.iter_mut().find(|p| p.kiro) {
        if let Some(slot) = p.kiro_accounts.iter_mut().find(|a| a.matches(&acc)) {
            let disabled = slot.disabled;
            *slot = crate::kiro::KiroAccount { disabled, ..acc };
        } else {
            p.kiro_accounts.push(acc);
        }
    }
}
