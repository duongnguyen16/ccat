//! Settings → Antigravity: its on/off switch, the Google accounts that hang under it, and the browser sign-in.

use crate::settings::type_scale as ty;
use super::{load_flags, plan_label, save_flags, sync_provider_models, Account, Login};
use crate::settings::providers::{action_slot, badge, count, head, name, note, reload, row, trash, login_menu, LoginJob, ProvidersEditor};
use crate::settings::group;
use crate::{model_count, pal, switch, Config, Icon};
use eframe::egui::{self, Layout, RichText, Sense};
use std::{
    collections::HashSet,
    sync::{
        atomic::AtomicBool,
        mpsc, Arc,
    },
};

fn start_login(ctx: &egui::Context) -> Result<LoginJob<Account>, String> {
    let login = Login::start()?;
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let (url, stop, ctx) = (login.url.clone(), cancel.clone(), ctx.clone());
    std::thread::spawn(move || {
        let _ = tx.send(login.finish(&stop));
        ctx.request_repaint();
    });
    Ok(LoginJob { url, cancel, rx })
}

pub(crate) fn page(ed: &mut ProvidersEditor, ui: &mut egui::Ui, cfg: &mut Config, feed: &crate::usage::Feed) {
    let p = pal(ui);
    let Some(a) = cfg.providers.iter().position(|p| p.antigravity) else { return };
    let pr = &mut cfg.providers[a];
    let title = pr.name.clone();
    head(ui, |ui| {
        let mut on = !pr.disabled;
        if switch(ui, &mut on, "").on_hover_text("Off: Antigravity is not offered in the pickers and not used for routing.").changed() {
            pr.disabled = !on;
        }
        name(ui, &title, on);
    });
    group(ui, |ui, g| {
        feed.analytics(ui, g, &title);
        g.item(ui, |ui| {
            let mut legacy = pr.ag_legacy;
            if crate::usage::segmented_lg(ui, &mut legacy, &[(false, "agy CLI"), (true, "Legacy")]) {
                pr.ag_legacy = legacy;
            }
            ui.add_space(4.0);
            let text = if legacy {
                "Legacy: Claude Code's own prompt and tools, sent under the Antigravity IDE's name."
            } else {
                "agy CLI: requests shaped like the agy CLI's: its user agent, system prompt, tool names and calls. Running sessions follow this switch."
            };
            note(ui, text, p.subtle);
        });
    });
    let n = model_count(pr);
    row(ui, |ui, _| {
        ed.fetch_btn(ui, pr);
        let free = ed.login.is_none();
        if let Some(action) = ui.add_enabled_ui(free, |ui| login_menu(ui, "Add account", "Sign in with Google.")).inner {
            match start_login(ui.ctx()) {
                Ok(job) => {
                    action.dispatch(ui, &job.url);
                    (ed.login, ed.login_err) = (Some(job), String::new());
                }
                Err(e) => ed.login_err = e,
            }
        }
        count(ui, "Accounts", n);
    });
    if let Some(job) = &ed.login {
        job.show(ui);
    }
    if !ed.login_err.is_empty() {
        note(ui, &ed.login_err, p.danger);
    }
    if let Some(e) = ed.fetch_errs.get(&pr.name) {
        note(ui, e, p.danger);
    }
    let mut remove = None;
    // ponytail: read each frame; the file is a few hundred bytes and Settings repaints about once a second.
    let mut flags = load_flags();
    let mut cleared = false;
    let scanned: Vec<&Account> = pr.accounts.iter().filter(|a| a.has_models()).collect();
    let scanned_count = scanned.len();
    let common: HashSet<String> = if scanned_count > 1 {
        let mut base: HashSet<String> = scanned[0].models.iter().cloned().collect();
        for a in &scanned[1..] {
            base.retain(|m| a.models.contains(m));
        }
        base
    } else {
        HashSet::new()
    };
    group(ui, |ui, g| {
    for (n, acc) in pr.accounts.iter_mut().enumerate() {
        g.item(ui, |ui| {
            row(ui, |ui, hot| {
                let mut on = !acc.disabled;
                if switch(ui, &mut on, "").on_hover_text("Off: the proxy doesn't use this account.").changed() {
                    acc.disabled = !on;
                }
                if trash(ui, hot, "Remove this account") {
                    remove = Some(n);
                }
                if reload(ui, hot, ed.ag_checks.contains_key(&acc.email), "Look this account up again: its plan, models and quota") {
                    ed.check_antigravity_account(ui.ctx(), acc);
                }
                if action_slot(ui, hot, ed.ag_scanning_account(&acc.email), Icon::Fetch, "Scan models from this account and update the model list") {
                    ed.scan_antigravity_account(ui.ctx(), acc);
                }
                ui.with_layout(Layout::left_to_right(egui::Align::Center), |ui| {
                    let alias = acc.email.split('@').next().unwrap_or(&acc.email);
                    ui.label(RichText::new(alias).size(ty::DETAIL).color(if on { p.fg } else { p.muted })).on_hover_text(&acc.email);
                    badge(ui, plan_label(&acc.plan), on);
                    if acc.has_models() {
                        let models: Vec<&String> = acc.models.iter().filter(|m| !crate::common::is_disabled_model(m)).collect();
                        let total = models.len();
                        let enabled_n = models.iter().filter(|m| !acc.model_disabled(m)).count();
                        let extra = if scanned_count > 1 { models.iter().filter(|m| !common.contains(**m)).count() } else { 0 };
                        let expanded = ed.ag_expanded.contains(&acc.email);
                        let arrow = if expanded { "▾" } else { "▸" };
                        let extra_suffix = if extra > 0 { format!(" (+{extra})") } else { String::new() };
                        let label = if enabled_n < total {
                            format!("{arrow} {enabled_n}/{total} model{}{extra_suffix}", if total == 1 { "" } else { "s" })
                        } else {
                            format!("{arrow} {total} model{}{extra_suffix}", if total == 1 { "" } else { "s" })
                        };
                        let color = if enabled_n < total { crate::usage::ORANGE } else { p.subtle };
                        let mut lines: Vec<String> = Vec::with_capacity(total + 1);
                        let fmt_line = |prefix: &str, m: &String| {
                            if acc.model_disabled(m) {
                                format!("{prefix}{m} (off)")
                            } else {
                                format!("{prefix}{m}")
                            }
                        };
                        if extra > 0 {
                            for m in models.iter().filter(|m| !common.contains(**m)) {
                                lines.push(fmt_line("+ ", m));
                            }
                            for m in models.iter().filter(|m| common.contains(**m)) {
                                lines.push(fmt_line("", m));
                            }
                        } else {
                            lines.extend(models.iter().map(|m| fmt_line("", m)));
                        }
                        lines.push("Click to turn specific models on or off.".to_string());
                        let r = ui.add(egui::Label::new(RichText::new(label).size(ty::CAPTION).color(color)).sense(Sense::click()));
                        if r.on_hover_text(lines.join("\n")).clicked() {
                            if expanded {
                                ed.ag_expanded.remove(&acc.email);
                            } else {
                                ed.ag_expanded.insert(acc.email.clone());
                            }
                        }
                    } else {
                        let r = ui.add(egui::Label::new(RichText::new("not scanned").size(ty::CAPTION).color(p.subtle)).sense(Sense::click()));
                        if r.on_hover_text("Click to scan models available on this account").clicked() {
                            ed.scan_antigravity_account(ui.ctx(), acc);
                        }
                    }
                    if let Some(f) = flags.get(&acc.email).filter(|f| !f.is_none()) {
                        let (text, color) = if f.unusable() { ("Unusable", p.danger) } else { ("Unstable", crate::usage::ORANGE) };
                        let when = crate::usage::ago(f.at, crate::now());
                        let skip = if f.unusable() { "Skipped until you clear this." } else { "Tried after the other accounts until you clear this." };
                        let tip = format!("{text} since {when}: {}
{skip}
Click to clear.", f.reason);
                        let r = ui.add(egui::Button::new(RichText::new(text).size(ty::CAPTION).color(color)).small().fill(color.gamma_multiply(0.14)).corner_radius(8.0));
                        if r.on_hover_text(tip).clicked() {
                            flags.remove(&acc.email);
                            cleared = true;
                        }
                    }
                });
            });
            // This account's own quota, every model group.
            let source = feed.usage.antigravity.get(&acc.email);
            let bars = source.map_or_else(Vec::new, |s| crate::usage::ag_bars(&[(&*acc, s)], ""));
            crate::usage::account_limits(ui, &bars, source.map_or("", |s| &s.error), acc.disabled);
            if acc.has_models() && ed.ag_expanded.contains(&acc.email) {
                ui.add_space(6.0);
                let (sep, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), Sense::hover());
                ui.painter().rect_filled(sep, 0.0, p.hsep);
                ui.add_space(4.0);
                let acc_on = !acc.disabled;
                let enabled_n = acc.models.iter().filter(|m| !acc.model_disabled(m)).count();
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Models for this account").size(ty::CAPTION).color(p.subtle));
                    ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                        if enabled_n > 0
                            && ui
                                .add(egui::Label::new(RichText::new("Disable all").size(ty::CAPTION).color(p.subtle)).sense(Sense::click()))
                                .clicked()
                        {
                            acc.disabled_models = acc.models.clone();
                            acc.disabled_models.sort();
                            acc.disabled_models.dedup();
                        }
                        if !acc.disabled_models.is_empty()
                            && ui
                                .add(egui::Label::new(RichText::new("Enable all").size(ty::CAPTION).color(p.accent)).sense(Sense::click()))
                                .clicked()
                        {
                            acc.disabled_models.clear();
                        }
                    });
                });
                let models: Vec<String> = acc.models.iter().filter(|m| !crate::common::is_disabled_model(m)).cloned().collect();
                for m in models {
                    let mut model_on = !acc.model_disabled(&m);
                    ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), 24.0), Layout::right_to_left(egui::Align::Center), |ui| {
                        if switch(ui, &mut model_on, "").on_hover_text("Off: do not route this model to this account.").changed() {
                            acc.set_model_enabled(&m, model_on);
                        }
                        ui.with_layout(Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.add(egui::Label::new(RichText::new(&m).monospace().size(ty::MONO).color(if model_on && acc_on { p.fg } else { p.muted })).truncate());
                            if scanned_count > 1 && !common.contains(&m) {
                                badge(ui, "extra", model_on && acc_on);
                            }
                        });
                    });
                }
            }
        });
    }
    });
    if cleared {
        save_flags(&flags);
    }
    if let Some(n) = remove {
        let gone = pr.accounts.remove(n);
        ed.ag_expanded.remove(&gone.email);
        if pr.accounts.is_empty() {
            pr.models.clear();
        } else {
            sync_provider_models(&mut pr.models, &pr.accounts);
        }
    }
    if pr.accounts.is_empty() && ed.login.is_none() {
        note(ui, "No Google accounts yet. Use + to add one.", p.subtle);
    }
    note(ui, "Fetch scans models across all enabled accounts; click an account's model count to turn specific models on or off, or hover to scan it alone. Routing sends each model only to accounts where it is supported and enabled. Picking a base model (tagged effort) in the tier picker follows Claude Code's effort across enabled variants.", p.subtle);
}
