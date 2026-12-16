//! Settings → Codex: multi-account & dual-route cards where every account owns its own settings:
//! - Per-account 5h / weekly usage bars (via Login via Codex)
//! - Route selection (`Codex` vs `Official API`) + automatic intra-account route fallback
//! - Fast Mode (`service_tier: "priority"`)
//! - Login via Codex (required to see usage & smart quota scheduling)
//! - Login via Official API (optional, encouraged as OpenAI officially supports it)

use crate::settings::type_scale as ty;
use super::{
    disconnect_codex, disconnect_official, sign_out_account, ChatgptAccount, Login, LoginOutcome,
    SlotState, CODEX, OFFICIAL, USAGE_PAGE,
};
use crate::settings::providers::{
    badge, count, head, login_menu, name, note, reload, row, trash, LoginAction, LoginJob,
    ProvidersEditor,
};
use crate::settings::{button, group};
use crate::usage::segmented;
use crate::{model_count, open_browser, pal, profiles, switch, Config};
use eframe::egui::{self, vec2, Align, Color32, FontId, Layout, RichText, Sense};
use std::sync::{
    atomic::AtomicBool,
    mpsc, Arc,
};

const CODEX_WARN: &str = "Signs in with Codex's OAuth client (required to read 5h/weekly usage). May sign Codex CLI out on other devices.";
const OFFICIAL_TIP: &str = "Signs in with OpenAI's documented Sign in with ChatGPT flow (recommended for official OpenAI support and newest models).";

fn start_login(
    ctx: &egui::Context,
    again: Option<&ChatgptAccount>,
    codex: bool,
) -> Result<LoginJob<LoginOutcome>, String> {
    let login = Login::start(again, codex)?;
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let (url, stop, ctx) = (login.url.clone(), cancel.clone(), ctx.clone());
    std::thread::spawn(move || {
        let _ = tx.send(login.finish(&stop));
        ctx.request_repaint();
    });
    Ok(LoginJob { url, cancel, rx })
}

fn link(ui: &mut egui::Ui, text: &str, tip: &str, url: &str) {
    let p = pal(ui);
    let label = egui::Label::new(RichText::new(text).size(ty::CAPTION).color(p.subtle).underline())
        .sense(Sense::click());
    if ui
        .add(label)
        .on_hover_text(tip)
        .clicked()
    {
        open_browser(url);
    }
}

/// Small status pill with a custom color (`Connected` = green, `Expired` = danger, `Optional` = subtle).
fn pill(ui: &mut egui::Ui, text: &str, color: Color32, fade: f32) {
    if text.is_empty() {
        return;
    }
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), FontId::proportional(ty::CAPTION), color);
    let (rect, _) = ui.allocate_exact_size(galley.size() + vec2(10.0, 4.0), Sense::hover());
    ui.painter()
        .rect_filled(rect, 8.0, color.gamma_multiply(0.15 * fade));
    ui.painter().galley_with_override_text_color(
        rect.center() - galley.size() / 2.0,
        galley,
        color.gamma_multiply(fade),
    );
}

#[allow(clippy::too_many_arguments)]
fn login_slot_row(
    ui: &mut egui::Ui,
    title: &str,
    desc: &str,
    state: SlotState,
    optional_hint: &str,
    can_disconnect: bool,
    free: bool,
    btn_tip: &str,
    extra_link: Option<(&str, &str)>,
    on_acc: bool,
    on_signin: &mut Option<LoginAction>,
    on_disconnect: &mut bool,
) {
    let p = pal(ui);
    let fade = if on_acc { 1.0 } else { 0.55 };
    let green = profiles::green(ui);
    ui.horizontal(|ui| {
        let right_w = if can_disconnect && state != SlotState::Missing {
            240.0
        } else {
            142.0
        };
        let left_w = (ui.available_width() - right_w - 12.0).max(108.0);
        ui.allocate_ui_with_layout(vec2(left_w, 24.0), Layout::top_down(Align::LEFT), |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(title).size(ty::BODY).color(if on_acc {
                    p.fg
                } else {
                    p.muted
                }));
                match state {
                    SlotState::Connected => pill(ui, "Connected", green, fade),
                    SlotState::Expired => pill(ui, "Expired", p.danger, fade),
                    SlotState::NotGranted => pill(ui, "Plan not granted", p.danger, fade),
                    SlotState::Missing => pill(ui, optional_hint, p.subtle, fade),
                }
            });
            ui.add(egui::Label::new(RichText::new(desc).size(ty::CAPTION).color(p.subtle)).wrap());
            if let Some((l_txt, l_url)) = extra_link {
                link(ui, l_txt, l_url, l_url);
            }
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if can_disconnect && state != SlotState::Missing {
                if button(ui, "Disconnect")
                    .on_hover_text("Remove only this login from this account")
                    .clicked()
                {
                    *on_disconnect = true;
                }
            }
            ui.add_enabled_ui(free, |ui| {
                let label = match state {
                    SlotState::Missing => "Sign in",
                    SlotState::Expired | SlotState::NotGranted => "Sign in again",
                    SlotState::Connected => "Re-login",
                };
                *on_signin = login_menu(ui, label, btn_tip);
            });
        });
    });
}

fn fast_badge(ui: &mut egui::Ui) {
    let p = pal(ui);
    let (rect, resp) = ui.allocate_exact_size(vec2(16.0, 18.0), Sense::hover());
    let c = rect.center();
    let points = [
        vec2(2.0, -7.0),
        vec2(-4.0, 1.0),
        vec2(1.0, 1.0),
        vec2(-2.0, 7.0),
        vec2(5.0, -2.0),
        vec2(0.0, -2.0),
        vec2(2.0, -7.0),
    ];
    ui.painter().add(egui::Shape::line(
        points.map(|point| c + point).to_vec(),
        egui::Stroke::new(1.4, p.accent),
    ));
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Label, true, "Fast mode enabled")
    });
    resp.on_hover_text("Fast mode enabled");
}

enum SlotAction {
    DisconnectCodex(usize),
    DisconnectOfficial(usize),
}

pub(crate) fn page(
    ed: &mut ProvidersEditor,
    ui: &mut egui::Ui,
    cfg: &mut Config,
    feed: &crate::usage::Feed,
) {
    let p = pal(ui);
    let Some(g_idx) = cfg.providers.iter().position(|p| p.chatgpt) else {
        return;
    };
    let pr = &mut cfg.providers[g_idx];
    let title = pr.name.clone();

    head(ui, |ui| {
        let mut on = !pr.disabled;
        if switch(ui, &mut on, "")
            .on_hover_text("Off: Codex is not offered in the pickers and not used for routing.")
            .changed()
        {
            pr.disabled = !on;
        }
        name(ui, crate::providers::label(&title), on);
    });

    let u = &feed.usage;
    group(ui, |ui, g| {
        feed.analytics(ui, g, &title);
    });

    let mut start: Option<(Option<ChatgptAccount>, bool, LoginAction)> = None;
    let free = ed.gpt_login.is_none();
    let n_models = model_count(pr);
    let n_accts = pr.chatgpt_accounts.len();
    let heading_label = if n_accts > 1 {
        format!("Accounts ({n_accts})")
    } else {
        "Accounts".to_string()
    };

    row(ui, |ui, _| {
        ed.fetch_btn(ui, pr);
        ui.add_enabled_ui(free, |ui| {
            if let Some(action) = login_menu(ui, "+ Official API", OFFICIAL_TIP) {
                start = Some((None, false, action));
            }
            if let Some(action) = login_menu(ui, "+ Codex", &format!("Choose a workspace in the browser. Repeat to add another workspace from the same account. {CODEX_WARN}")) {
                start = Some((None, true, action));
            }
        });
        count(ui, &heading_label, n_models);
    });

    if let Some(job) = &ed.gpt_login {
        ui.add_space(4.0);
        job.show(ui);
    }
    if !ed.gpt_err.is_empty() {
        note(ui, &ed.gpt_err, p.danger);
    }
    if !ed.gpt_note.is_empty() {
        note(ui, &ed.gpt_note, p.subtle);
    }
    if let Some(e) = ed.fetch_errs.get(&pr.name) {
        note(ui, e, p.danger);
    }
    ui.add_space(4.0);

    let mut remove = None;
    let mut slot_action: Option<SlotAction> = None;

    for idx in 0..pr.chatgpt_accounts.len() {
        let (cx_state, of_state) = ed.gpt_slots(&pr.chatgpt_accounts[idx]);
        let acc = &mut pr.chatgpt_accounts[idx];
        let acc_on = !acc.disabled && !pr.disabled;
        let cx_ok = cx_state == SlotState::Connected;
        let of_ok = of_state == SlotState::Connected;

        ui.push_id(acc.key.clone(), |ui| {
            let expanded_id = ui.make_persistent_id("account-settings");
            let mut expanded = ui.data(|d| d.get_temp::<bool>(expanded_id)).unwrap_or(false);
            egui::Frame::new().fill(p.card).stroke(egui::Stroke::new(1.0, p.border)).corner_radius(10.0).inner_margin(egui::Margin::symmetric(14, 4)).show(ui, |ui| {
                group(ui, |ui, g| {
                    g.item(ui, |ui| {
                        ui.horizontal(|ui| {
                            let label = RichText::new(acc.display_email())
                                .size(ty::LABEL)
                                .color(if acc_on { p.fg } else { p.muted });
                            let toggle = egui::Button::new((
                                egui::Atom::custom(egui::Id::new("account-chevron"), vec2(10.0, 10.0)),
                                label,
                            )).frame(false).atom_ui(ui);
                            if toggle.response.clicked() {
                                expanded = !expanded;
                                ui.data_mut(|d| d.insert_temp(expanded_id, expanded));
                            }
                            if let Some((_, rect)) = toggle.custom_rects().next() {
                                crate::settings::chevron(ui, rect.center(), !expanded);
                            }
                            toggle.response.on_hover_text(if expanded { "Collapse account settings" } else { "Expand account settings" });
                            if !acc.workspace_id.is_empty() {
                                let short_id: String = acc.workspace_id.chars().take(8).collect();
                                ui.label(RichText::new(format!("Workspace {short_id}")).size(ty::BODY).color(p.subtle))
                                    .on_hover_text(&acc.workspace_id);
                            }
                            if acc.fast {
                                fast_badge(ui);
                            }
                            if acc.disabled {
                                pill(ui, "Off", p.subtle, 1.0);
                            }
                        });
                        if acc.has_codex() {
                            let eu = u.chatgpt_accounts.get(&acc.key);
                            let bars = eu.map_or_else(Vec::new, |e| crate::usage::tidy(&e.source.bars, false));
                            let err = eu.map_or("", |e| e.source.error.as_str());
                            if !bars.is_empty() || !err.is_empty() {
                                ui.add_space(4.0);
                                crate::usage::account_limits(ui, &bars, err, acc.disabled);
                            } else {
                                ui.add_space(2.0);
                                note(ui, "Fetching 5-hour & weekly usage…", p.subtle);
                            }
                        } else {
                            ui.add_space(2.0);
                            note(ui, "Connect Codex to see usage.", p.subtle);
                        }
                    });

                    if !expanded {
                        return;
                    }
                    g.item(ui, |ui| {
                        row(ui, |ui, hot| {
                            let mut on = !acc.disabled;
                            if switch(ui, &mut on, "").on_hover_text("Off: proxy, usage aggregation, and warm-up skip this account.").changed() {
                                acc.disabled = !on;
                            }
                            if trash(ui, hot, "Remove this account from ccat (revokes & deletes its tokens)") {
                                remove = Some(idx);
                            }
                            if acc.has_codex() {
                                let busy = ed.checking.contains_key(&acc.key);
                                if reload(ui, hot, busy, "Refresh this account's 5-hour & weekly usage") {
                                    let (tx, rx) = mpsc::channel();
                                    let ctx = ui.ctx().clone();
                                    let acct_key = acc.key.clone();
                                    std::thread::spawn(move || {
                                        crate::usage::refresh_chatgpt_account(&acct_key);
                                        let _ = tx.send(Ok(String::new()));
                                        ctx.request_repaint();
                                    });
                                    ed.checking.insert(acc.key.clone(), rx);
                                }
                            }
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                ui.label(RichText::new(if on { "Enabled" } else { "Disabled" }).size(ty::BODY).color(p.muted));

                                let raw_plan = u
                                    .chatgpt_accounts
                                    .get(&acc.key)
                                    .map(|e| e.plan.as_str())
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or(&acc.plan);
                                let plan_lbl = raw_plan
                                    .chars()
                                    .next()
                                    .map(|c| c.to_uppercase().chain(raw_plan.chars().skip(1)).collect::<String>())
                                    .unwrap_or_default();
                                badge(ui, &plan_lbl, acc_on);

                                if acc.cli() {
                                    pill(ui, "Legacy CLI import", p.danger, 1.0);
                                } else if cx_ok && of_ok {
                                    pill(ui, "Dual-route", p.blue, if acc_on { 1.0 } else { 0.55 });
                                } else if !cx_ok && !of_ok {
                                    pill(ui, "Sign in needed", p.danger, 1.0);
                                }
                            });
                        });

                    });

                    // 2. Codex / Official API route selection + Auto-fallback
                    let mut prefer_codex = acc.prefers_codex();
                    let chosen_ok = if prefer_codex { cx_ok } else { of_ok };
                    let other_ok = if prefer_codex { of_ok } else { cx_ok };
                    let route_desc = if prefer_codex {
                        if !chosen_ok && other_ok && acc.fallback_route {
                            "Codex is not connected yet — currently running via Official API until Codex is signed in."
                        } else if !chosen_ok && !acc.fallback_route {
                            "Codex is selected, but Login via Codex below is not connected."
                        } else {
                            "Codex: bare function tools, parallel tool calls, and zstd compression (>256 KB)."
                        }
                    } else if !chosen_ok && other_ok && acc.fallback_route {
                        "Official API is not connected yet — currently running via Codex until Official API is signed in."
                    } else if !chosen_ok && !acc.fallback_route {
                        "Official API is selected, but Login via Official API below is not connected."
                    } else {
                        "Official API: documented by OpenAI, serves newest models immediately, respects per-app cap."
                    };

                    g.setting_w(ui, "Route", route_desc, 200.0, |ui| {
                        if segmented(ui, &mut prefer_codex, &[(true, "Codex"), (false, "Official API")]) {
                            acc.route = if prefer_codex { CODEX.into() } else { OFFICIAL.into() };
                        }
                    });

                    g.setting(
                        ui,
                        "Auto-fallback route",
                        "Fail over automatically to the other login on this account if the preferred route hits a model gate, per-app cap, or 5xx error.",
                        |ui| {
                            switch(ui, &mut acc.fallback_route, "");
                        },
                    );

                    // 3. Per-account Fast Mode
                    g.setting(
                        ui,
                        "Fast mode",
                        "Requests OpenAI's priority service tier (1.5x–2x speed, spends plan quota faster) on supported models for this account.",
                        |ui| {
                            switch(ui, &mut acc.fast, "");
                        },
                    );

                    // 4. Login via Codex (required if want to see usages)
                    g.item(ui, |ui| {
                        let mut signin = None;
                        let mut disc = false;
                        login_slot_row(
                            ui,
                            "Login via Codex",
                            "Required to view 5-hour & weekly usage and smart multi-account quota scheduling.",
                            cx_state,
                            "Required for usage",
                            acc.has_official(),
                            free,
                            CODEX_WARN,
                            None,
                            acc_on,
                            &mut signin,
                            &mut disc,
                        );
                        if let Some(action) = signin {
                            start = Some((Some(acc.clone()), true, action));
                        }
                        if disc {
                            slot_action = Some(SlotAction::DisconnectCodex(idx));
                        }
                    });

                    // 5. Login via Official API (unrequired, encouraged as OpenAI supports it more)
                    g.item(ui, |ui| {
                        let mut signin = None;
                        let mut disc = false;
                        let extra = acc.has_official().then_some(("Manage app usage cap", USAGE_PAGE));
                        login_slot_row(
                            ui,
                            "Login via Official API",
                            "Optional, encouraged — officially supported by OpenAI, unlocks newest models immediately, and enables dual-route fallback.",
                            of_state,
                            "Optional · Encouraged",
                            acc.has_codex(),
                            free,
                            OFFICIAL_TIP,
                            extra,
                            acc_on,
                            &mut signin,
                            &mut disc,
                        );
                        if let Some(action) = signin {
                            start = Some((Some(acc.clone()), false, action));
                        }
                        if disc {
                            slot_action = Some(SlotAction::DisconnectOfficial(idx));
                        }
                    });
                });
            });
            ui.add_space(8.0);
        });
    }

    if let Some(act) = slot_action {
        match act {
            SlotAction::DisconnectCodex(i) => {
                let acc = &mut pr.chatgpt_accounts[i];
                let ck = acc.eff_codex_key().to_string();
                acc.codex_key.clear();
                if acc.has_official() {
                    acc.route = OFFICIAL.into();
                }
                ed.clear_gpt_slots();
                std::thread::spawn(move || disconnect_codex(&ck));
            }
            SlotAction::DisconnectOfficial(i) => {
                let acc = &mut pr.chatgpt_accounts[i];
                let ok = acc.eff_official_key().to_string();
                acc.official_key.clear();
                acc.granted = false;
                if acc.has_codex() {
                    acc.route = CODEX.into();
                }
                ed.clear_gpt_slots();
                std::thread::spawn(move || disconnect_official(&ok));
            }
        }
    }

    if let Some((again, codex, action)) = start.filter(|_| ed.gpt_login.is_none()) {
        ed.gpt_note.clear();
        match start_login(ui.ctx(), again.as_ref(), codex) {
            Ok(job) => {
                action.dispatch(ui, &job.url);
                (ed.gpt_login, ed.gpt_err) = (Some(job), String::new());
            }
            Err(e) => ed.gpt_err = e,
        }
    }

    if let Some(n) = remove {
        let gone = pr.chatgpt_accounts.remove(n);
        ed.clear_gpt_slots();
        std::thread::spawn(move || sign_out_account(&gone));
    }

    if pr.chatgpt_accounts.is_empty() && ed.gpt_login.is_none() {
        note(
            ui,
            "No Codex accounts yet. Add one with “+ Codex” (required to see usage) or “+ Official API” (OpenAI's supported sign-in) — you can connect both on each account for full usage visibility and automatic dual-route failover.",
            p.subtle,
        );
    }

    if cfg.chatgpt_note == 1 {
        group(ui, |ui, g| {
            g.item(ui, |ui| {
                note(ui, "You're using your ChatGPT plan — eligible requests count toward your ChatGPT usage.", p.fg);
                ui.add_space(4.0);
                if button(ui, "Got it").clicked() {
                    cfg.chatgpt_note = 2;
                }
            });
        });
    }
}
