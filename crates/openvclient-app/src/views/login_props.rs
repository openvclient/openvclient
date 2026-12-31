//! Login properties dialog (SSMS "Login Properties"): General, Server Roles,
//! User Mapping and Status pages with a script preview. Engine specifics come
//! from [`SqlSession::login_props`] / [`SqlSession::login_script`].

use std::sync::Arc;

use egui::RichText;
use egui_material_icons::icons::*;
use openvclient_core::Result;
use openvclient_core::sql::{DbMapping, LoginProps, ScriptStep, SqlSession};

use crate::app::AppCtx;
use crate::bg::{Job, poll};
use crate::theme::{self, ico};

#[derive(Clone, Copy, PartialEq)]
enum Page {
    General,
    ServerRoles,
    UserMapping,
    Status,
}

impl Page {
    const ALL: [(Page, &'static str); 4] = [(Page::General, "General"), (Page::ServerRoles, "Server roles"), (Page::UserMapping, "User mapping"), (Page::Status, "Status")];
}

pub enum Outcome {
    Open,
    Closed,
    Saved,
}

pub struct LoginDialog {
    creating: bool,
    original: Option<LoginProps>,
    props: Option<LoginProps>,
    confirm: String,
    page: Page,
    sel_db: usize,
    show_script: bool,
    load: Option<Job<Result<LoginProps>>>,
    save: Option<Job<Result<()>>>,
}

impl LoginDialog {
    /// `name` of an existing login to edit, or `None` to create one.
    pub fn new(cx: &mut AppCtx, s: &Arc<dyn SqlSession>, name: Option<String>) -> Self {
        let s2 = s.clone();
        let creating = name.is_none();
        let load = cx.bg.spawn("Loading login", async move { s2.login_props(name.as_deref()).await });
        Self { creating, original: None, props: None, confirm: String::new(), page: Page::General, sel_db: 0, show_script: false, load: Some(load), save: None }
    }

    pub fn show(&mut self, ctx: &egui::Context, cx: &mut AppCtx, s: &Arc<dyn SqlSession>) -> Outcome {
        if let Some(r) = poll(&mut self.load) {
            match r {
                Ok(p) => {
                    if !self.creating {
                        self.original = Some(p.clone());
                    }
                    self.props = Some(p);
                }
                Err(e) => {
                    cx.toasts.error("Could not load login", &e);
                    return Outcome::Closed;
                }
            }
        }
        if let Some(r) = poll(&mut self.save) {
            match r {
                Ok(()) => {
                    cx.toasts.ok("Login saved");
                    return Outcome::Saved;
                }
                Err(e) => cx.toasts.error("Could not save login", &e),
            }
        }
        let mut close = false;
        let mut save = false;
        let busy = self.save.is_some();
        egui::Modal::new(egui::Id::unique("login_props")).show(ctx, |ui| {
            let t = theme::tokens(ui);
            ui.set_width(720.0_f32.min(ctx.content_rect().width() - 48.0));
            let title = match (&self.props, self.creating) {
                (_, true) => "New login".to_string(),
                (Some(p), _) => format!("Login properties — {}", p.name),
                _ => "Login properties".to_string(),
            };
            ui.horizontal(|ui| {
                ui.label(RichText::new(String::from(ICON_PERSON)).color(t.accent).size(22.0));
                ui.heading(title);
            });
            ui.add_space(theme::space::SM);
            let Some(props) = &mut self.props else {
                crate::views::busy(ui, "Loading…");
                if ui.button("Cancel").clicked() {
                    close = true;
                }
                return;
            };
            ui.add_enabled_ui(!busy, |ui| {
                ui.horizontal_top(|ui| {
                    ui.vertical(|ui| {
                        ui.set_width(130.0);
                        for (p, label) in Page::ALL {
                            if ui.selectable_label(self.page == p, label).clicked() {
                                self.page = p;
                            }
                        }
                    });
                    ui.separator();
                    ui.vertical(|ui| {
                        ui.set_min_width(520.0);
                        ui.set_min_height(300.0);
                        match self.page {
                            Page::General => general(ui, props, &mut self.confirm, self.creating),
                            Page::ServerRoles => server_roles(ui, props),
                            Page::UserMapping => user_mapping(ui, props, &mut self.sel_db),
                            Page::Status => status(ui, props),
                        }
                    });
                });
            });
            if self.show_script {
                ui.add_space(theme::space::SM);
                let text = match s.login_script(self.original.as_ref(), props, true) {
                    Ok(steps) if steps.is_empty() => "-- No changes".to_string(),
                    Ok(steps) => ScriptStep::render(&steps),
                    Err(e) => format!("-- {}", e.message),
                };
                egui::ScrollArea::vertical().max_height(150.0).id_salt("login_script").show(ui, |ui| {
                    let mut shown = text.as_str();
                    ui.add(egui::TextEdit::multiline(&mut shown).font(egui::TextStyle::Monospace).desired_width(f32::INFINITY).desired_rows(4));
                });
                if ui.button(ico(ICON_CONTENT_COPY, "Copy script")).clicked() {
                    ui.ctx().copy_text(text);
                }
            }
            ui.add_space(theme::space::MD);
            ui.horizontal(|ui| {
                if ui.button(ico(ICON_CODE, if self.show_script { "Hide script" } else { "Script" })).clicked() {
                    self.show_script = !self.show_script;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        close = true;
                    }
                    save = ui.add_enabled(!busy, egui::Button::new(if self.creating { "Create" } else { "Save" })).clicked();
                });
            });
        });
        if save {
            self.submit(cx, s);
        }
        if close { Outcome::Closed } else { Outcome::Open }
    }

    fn submit(&mut self, cx: &mut AppCtx, s: &Arc<dyn SqlSession>) {
        let Some(p) = &self.props else { return };
        if !p.windows_auth && p.password != self.confirm {
            cx.toasts.error("Cannot save", &openvclient_core::Error::invalid("Password and confirmation do not match"));
            return;
        }
        match s.login_script(self.original.as_ref(), p, true) {
            Err(e) => cx.toasts.error("Cannot save", &e),
            Ok(steps) if steps.is_empty() => cx.toasts.ok("No changes to save"),
            Ok(_) => {
                let (s2, orig, new) = (s.clone(), self.original.clone(), p.clone());
                self.save = Some(cx.bg.spawn("Saving login", async move { s2.apply_login(orig.as_ref(), &new).await }));
            }
        }
    }
}

fn toggle(list: &mut Vec<String>, name: &str, on: bool) {
    list.retain(|r| r != name);
    if on {
        list.push(name.to_string());
    }
}

fn general(ui: &mut egui::Ui, p: &mut LoginProps, confirm: &mut String, creating: bool) {
    egui::Grid::new("login_general").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
        ui.label("Login name");
        ui.add_enabled(creating, egui::TextEdit::singleline(&mut p.name).desired_width(280.0));
        ui.end_row();
        ui.label("Authentication");
        ui.add_enabled_ui(creating, |ui| {
            ui.horizontal(|ui| {
                ui.radio_value(&mut p.windows_auth, false, "SQL Server");
                ui.radio_value(&mut p.windows_auth, true, "Windows");
            });
        });
        ui.end_row();
        if !p.windows_auth {
            ui.label("Password");
            ui.add(egui::TextEdit::singleline(&mut p.password).password(true).hint_text(if creating { "" } else { "Leave blank to keep" }).desired_width(280.0));
            ui.end_row();
            ui.label("Confirm password");
            ui.add(egui::TextEdit::singleline(confirm).password(true).desired_width(280.0));
            ui.end_row();
            ui.label("");
            ui.vertical(|ui| {
                if ui.checkbox(&mut p.check_policy, "Enforce password policy").changed() && !p.check_policy {
                    p.check_expiration = false;
                    p.must_change = false;
                }
                ui.add_enabled_ui(p.check_policy, |ui| {
                    if ui.checkbox(&mut p.check_expiration, "Enforce password expiration").changed() && !p.check_expiration {
                        p.must_change = false;
                    }
                });
                ui.add_enabled(p.check_policy && p.check_expiration, egui::Checkbox::new(&mut p.must_change, "User must change password at next login"));
            });
            ui.end_row();
        }
        ui.label("Default database");
        combo_or_text(ui, "login_db", &mut p.default_database, &p.database_options);
        ui.end_row();
        ui.label("Default language");
        combo_or_text(ui, "login_lang", &mut p.default_language, &p.language_options);
        ui.end_row();
    });
}

fn combo_or_text(ui: &mut egui::Ui, id: &str, value: &mut String, options: &[String]) {
    if options.is_empty() {
        ui.add(egui::TextEdit::singleline(value).desired_width(280.0));
        return;
    }
    egui::ComboBox::from_id_salt(id).width(280.0).selected_text(value.as_str()).show_ui(ui, |ui| {
        for o in options {
            ui.selectable_value(value, o.clone(), o);
        }
    });
}

fn server_roles(ui: &mut egui::Ui, p: &mut LoginProps) {
    ui.label("Server roles this login is a member of:");
    ui.add_space(theme::space::XS);
    let options = p.server_role_options.clone();
    for r in &options {
        let mut on = p.server_roles.contains(r);
        if ui.checkbox(&mut on, r).changed() {
            toggle(&mut p.server_roles, r, on);
        }
    }
    ui.add_enabled(false, egui::Checkbox::new(&mut true, "public"));
}

fn user_mapping(ui: &mut egui::Ui, p: &mut LoginProps, sel: &mut usize) {
    let t = theme::tokens(ui);
    *sel = (*sel).min(p.mappings.len().saturating_sub(1));
    let login = p.name.clone();
    let roles = p.db_role_options.clone();
    ui.label("Users mapped to this login:");
    egui::ScrollArea::vertical().id_salt("map_list").max_height(130.0).show(ui, |ui| {
        for (i, m) in p.mappings.iter_mut().enumerate() {
            ui.horizontal(|ui| {
                let mut mapped = m.user.is_some();
                if ui.checkbox(&mut mapped, "").changed() {
                    if mapped {
                        m.user = Some(login.clone());
                        if m.default_schema.is_empty() {
                            m.default_schema = "dbo".into();
                        }
                    } else {
                        m.user = None;
                    }
                    *sel = i;
                }
                if ui.selectable_label(*sel == i, &m.database).clicked() {
                    *sel = i;
                }
                if let Some(u) = &m.user {
                    ui.label(RichText::new(u).color(t.muted_fg));
                }
            });
        }
    });
    ui.separator();
    let Some(m) = p.mappings.get_mut(*sel) else {
        ui.label(RichText::new("No databases available").color(t.muted_fg));
        return;
    };
    mapping_detail(ui, m, &roles);
}

fn mapping_detail(ui: &mut egui::Ui, m: &mut DbMapping, role_options: &[String]) {
    let t = theme::tokens(ui);
    ui.label(RichText::new(format!("Database: {}", m.database)).strong());
    let Some(user) = &mut m.user else {
        ui.label(RichText::new("Tick the box to map this login to the database.").color(t.muted_fg));
        return;
    };
    egui::Grid::new("map_detail").num_columns(2).spacing([12.0, 6.0]).show(ui, |ui| {
        ui.label("User");
        ui.add(egui::TextEdit::singleline(user).desired_width(220.0));
        ui.end_row();
        ui.label("Default schema");
        ui.add(egui::TextEdit::singleline(&mut m.default_schema).desired_width(220.0));
        ui.end_row();
    });
    ui.label("Database role membership:");
    ui.horizontal_wrapped(|ui| {
        for r in role_options {
            let mut on = m.roles.contains(r);
            if ui.checkbox(&mut on, r).changed() {
                toggle(&mut m.roles, r, on);
            }
        }
        ui.add_enabled(false, egui::Checkbox::new(&mut true, "public"));
    });
}

fn status(ui: &mut egui::Ui, p: &mut LoginProps) {
    egui::Grid::new("login_status").num_columns(2).spacing([12.0, 8.0]).show(ui, |ui| {
        ui.label("Permission to connect to database engine");
        ui.horizontal(|ui| {
            ui.radio_value(&mut p.connect_denied, false, "Grant");
            ui.radio_value(&mut p.connect_denied, true, "Deny");
        });
        ui.end_row();
        ui.label("Login");
        ui.horizontal(|ui| {
            ui.radio_value(&mut p.disabled, false, "Enabled");
            ui.radio_value(&mut p.disabled, true, "Disabled");
        });
        ui.end_row();
    });
}
