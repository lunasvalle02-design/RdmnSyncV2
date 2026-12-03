//! Asistente de sincronización: análisis, resolución de dudas, creación de issues y envío.

use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{Duration, Local};
use egui::{Align, Layout, Margin, RichText, TextEdit, Ui, vec2};
use egui_extras::{Column, TableBuilder};

use rdmnsync_core::dates;
use rdmnsync_core::issue_sync::{self, IssueDiff};
use rdmnsync_core::matching::{self, Confidence};
use rdmnsync_core::redmine::{Issue, TimeEntry};
use rdmnsync_core::store::{IssueLink, LedgerEntry, LinkOrigin, ProjectLink, pair_key};
use rdmnsync_core::sync::{
    self, ExecItem, IssueState, Plan, PlanInput, ProjectSuggestion, Readiness, RowSync, SyncData,
};

use crate::app::{App, Msg, ToastKind, weak};
use crate::theme::{self, icon};
use crate::ui::issue_widgets::{self, Applied, PendingChoices, PendingSummary};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Preset {
    ThisWeek,
    LastWeek,
    ThisMonth,
    LastMonth,
    Custom,
}

pub struct SyncState {
    src: Option<String>,
    dst: Option<String>,
    preset: Preset,
    from: String,
    to: String,
    src_project: Option<u32>,
    seq: u64,
    loading: bool,
    error: Option<String>,
    plan: Option<Plan>,
    exec: Option<ExecProgress>,
    only_pending: bool,
    /// Sugerencias de proyecto descartadas en este análisis.
    dismissed_projects: HashSet<u32>,
    /// Issues de origen cuyo issue de destino NO se actualizará en este envío.
    issue_skip: HashSet<u32>,
    choices: PendingChoices,
}

struct ExecProgress {
    batch: String,
    total: usize,
    done: usize,
    ok: usize,
    failed: usize,
    hours: f64,
    issues_ok: usize,
    /// Avisos de issues: errores o campos que Redmine no aplicó.
    issue_warnings: Vec<String>,
    finished: bool,
}

impl Default for SyncState {
    fn default() -> Self {
        let (from, to) = dates::week_of(dates::today());
        Self {
            src: None,
            dst: None,
            preset: Preset::ThisWeek,
            from: dates::iso(from),
            to: dates::iso(to),
            src_project: None,
            seq: 0,
            loading: false,
            error: None,
            plan: None,
            exec: None,
            only_pending: false,
            dismissed_projects: HashSet::new(),
            issue_skip: HashSet::new(),
            choices: PendingChoices::default(),
        }
    }
}

impl SyncState {
    pub fn set_range(&mut self, from: chrono::NaiveDate, to: chrono::NaiveDate) {
        self.preset = Preset::Custom;
        self.from = dates::iso(from);
        self.to = dates::iso(to);
    }

    fn apply_preset(&mut self, preset: Preset) {
        self.preset = preset;
        let today = dates::today();
        let range = match preset {
            Preset::ThisWeek => dates::week_of(today),
            Preset::LastWeek => dates::week_of(today - Duration::days(7)),
            Preset::ThisMonth => dates::month_of(today),
            Preset::LastMonth => dates::month_of(dates::month_of(today).0 - Duration::days(1)),
            Preset::Custom => return,
        };
        self.from = dates::iso(range.0);
        self.to = dates::iso(range.1);
    }
}

// ---- Mensajes ---------------------------------------------------------------

pub fn on_plan(app: &mut App, seq: u64, result: Result<SyncData, String>) {
    if seq != app.sync.seq {
        return;
    }
    app.sync.loading = false;
    let (Some(src), Some(dst)) = (app.sync.src.clone(), app.sync.dst.clone()) else { return };
    let data = match result {
        Ok(d) => d,
        Err(e) => {
            app.sync.error = Some(e);
            return;
        }
    };
    let (Some(s), Some(d)) = (app.sessions.get(&src), app.sessions.get(&dst)) else { return };
    let mappings = app.store.pair(&src, &dst);
    let key = pair_key(&src, &dst);
    let ledger = app.store.synced_map(&key);
    let plan = Plan::build(
        data,
        PlanInput {
            src_id: &src,
            src_base: s.client.base_url(),
            dst_base: d.client.base_url(),
            dst_user_id: d.user.id,
            dst_projects: &d.projects,
            mappings: &mappings,
            ledger: &ledger,
            settings: &app.store.settings,
        },
    );
    // Persistir los mapeos de actividades con nombre idéntico (no requieren confirmación).
    let new_same: Vec<(String, String)> = plan
        .activities
        .iter()
        .filter(|(_, a)| a.confirmed && a.is_new)
        .filter_map(|(k, a)| a.dst.clone().map(|d| (k.clone(), d)))
        .collect();
    if !new_same.is_empty() {
        let pair = app.store.pair_mut(&src, &dst);
        for (s, d) in new_same {
            pair.set_activity(&s, &d);
        }
        app.save();
    }
    app.sync.plan = Some(plan);
    #[cfg(debug_assertions)]
    if std::env::var("RDMNSYNC_DEV_CREATE").is_ok() {
        let first = app.sync.plan.as_ref().and_then(|p| {
            p.issues.iter().find(|(_, r)| matches!(r.state, IssueState::Pending(Confidence::NotFound))).map(|(id, _)| *id)
        });
        if let Some(id) = first {
            open_create(app, id);
        }
    }
}

pub fn on_manual_issue(app: &mut App, src_issue: u32, result: Result<Issue, String>) {
    match result {
        Ok(issue) => {
            confirm_link(app, src_issue, &issue, LinkOrigin::Confirmed);
            app.toast(ToastKind::Success, format!("Enlazado con #{} {}", issue.id, issue.subject));
        }
        Err(e) => app.toast(ToastKind::Error, format!("No se pudo leer el issue: {e}")),
    }
}

pub fn on_pushed(app: &mut App, item: ExecItem, result: Result<TimeEntry, String>) {
    let (Some(src), Some(dst)) = (app.sync.src.clone(), app.sync.dst.clone()) else { return };
    let Some(exec) = app.sync.exec.as_mut() else { return };
    exec.done += 1;
    let Some(plan) = app.sync.plan.as_mut() else { return };
    match result {
        Ok(created) => {
            exec.ok += 1;
            exec.hours += created.hours;
            let batch = exec.batch.clone();
            if let Some(row) = plan.rows.get_mut(item.row) {
                row.sync = RowSync::Done { dst_entry_id: created.id };
                row.include = false;
            }
            plan.data.dst_entries.push(created.clone());
            // Los enlaces automáticos usados con éxito se guardan para la próxima vez.
            let auto_link = item.src_issue_id.and_then(|sid| match plan.issues.get(&sid).map(|r| (&r.state, &r.src)) {
                Some((IssueState::Linked { dst_id, subject, project_id, origin: LinkOrigin::Auto, .. }, src_issue)) => {
                    Some((sid, IssueLink {
                        src_subject: src_issue.subject.clone(),
                        dst_id: *dst_id,
                        dst_subject: subject.clone(),
                        dst_project_id: *project_id,
                        origin: LinkOrigin::Auto,
                        synced: Default::default(),
                    }))
                }
                _ => None,
            });
            if let Some((sid, link)) = auto_link {
                app.store.pair_mut(&src, &dst).issues.entry(sid).or_insert(link);
            }
            app.store.ledger.push(LedgerEntry {
                pair: pair_key(&src, &dst),
                batch,
                src_entry_id: item.src_entry_id,
                dst_entry_id: created.id,
                src_issue_id: item.src_issue_id,
                dst_issue_id: item.new.issue_id,
                hours: created.hours,
                spent_on: created.spent_on,
                activity: item.activity_name,
                synced_at: Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
                undone: false,
            });
        }
        Err(e) => {
            exec.failed += 1;
            if let Some(row) = plan.rows.get_mut(item.row) {
                row.sync = RowSync::Failed(e);
            }
        }
    }
}

pub fn on_exec_finished(app: &mut App) {
    app.save();
    let Some(exec) = app.sync.exec.as_mut() else { return };
    exec.finished = true;
    let (ok, failed, hours, issues_ok) = (exec.ok, exec.failed, exec.hours, exec.issues_ok);
    let warnings = exec.issue_warnings.clone();
    let mut parts = Vec::new();
    if ok + failed > 0 {
        parts.push(format!("{ok} imputaciones creadas ({})", theme::hours(hours)));
    }
    if issues_ok > 0 {
        parts.push(plural(issues_ok, "issue de destino actualizado", "issues de destino actualizados"));
    }
    let text = parts.join(" · ");
    if failed == 0 && warnings.is_empty() {
        app.toast(ToastKind::Success, text);
    } else {
        if failed > 0 {
            app.toast(ToastKind::Warning, format!("{text}. {failed} imputaciones con error: revisa la tabla."));
        }
        for w in warnings {
            app.toast(ToastKind::Warning, w);
        }
    }
}

pub fn on_issue_updated(
    app: &mut App,
    src_issue: u32,
    snapshot: BTreeMap<String, String>,
    auto_versions: Vec<(u32, String, u32, String)>,
    result: Result<(Issue, Vec<String>), String>,
) {
    let (Some(src), Some(dst)) = (app.sync.src.clone(), app.sync.dst.clone()) else { return };
    let (Some(exec), Some(plan)) = (app.sync.exec.as_mut(), app.sync.plan.as_mut()) else { return };
    exec.done += 1;
    let (issue, ignored) = match result {
        Ok(ok) => ok,
        Err(e) => {
            exec.issue_warnings.push(format!("No se pudo actualizar el issue de destino de #{src_issue}: {e}"));
            return;
        }
    };
    exec.issues_ok += 1;
    if let Some(slot) = plan.data.dst_pool.iter_mut().find(|i| i.id == issue.id) {
        *slot = issue.clone();
    }
    let res = plan.issues.get(&src_issue);
    let applied = Applied {
        src_issue,
        src_subject: res.map(|r| r.src.subject.clone()).unwrap_or_default(),
        origin: match res.map(|r| &r.state) {
            Some(IssueState::Linked { origin, .. }) => *origin,
            _ => LinkOrigin::Auto,
        },
        snapshot,
        auto_versions,
    };
    let warning = issue_widgets::remember_update(app, &src, &dst, applied, &issue, &ignored);
    if let (Some(w), Some(exec)) = (warning, app.sync.exec.as_mut()) {
        exec.issue_warnings.push(w);
    }
}

/// Diferencias entre cada issue de origen enlazado y su issue de destino.
/// Pide en segundo plano las versiones de destino que falten.
fn issue_diffs(app: &mut App) -> Vec<IssueDiff> {
    if !app.store.settings.update_issues {
        return vec![];
    }
    let (Some(src), Some(dst)) = (app.sync.src.clone(), app.sync.dst.clone()) else { return vec![] };
    let Some(plan) = &app.sync.plan else { return vec![] };
    let pairs = plan.issues.values().filter_map(|res| match &res.state {
        IssueState::Linked { dst_id, .. } => Some((&res.src, plan.data.dst_pool.iter().find(|i| i.id == *dst_id)?)),
        _ => None,
    });
    let diffs = issue_widgets::diffs(app, &src, &dst, pairs);
    issue_widgets::request_versions(app, &dst, &diffs);
    diffs
}

pub(crate) fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn confirm_link(app: &mut App, src_issue: u32, issue: &Issue, origin: LinkOrigin) {
    let (Some(src), Some(dst)) = (app.sync.src.clone(), app.sync.dst.clone()) else { return };
    let Some(plan) = app.sync.plan.as_mut() else { return };
    let src_subject = plan.issues.get(&src_issue).map(|r| r.src.subject.clone()).unwrap_or_default();
    plan.link_issue(src_issue, issue, origin);
    issue_widgets::store_link(app, &src, &dst, src_issue, &src_subject, issue, origin);
    app.save();
}

/// Refleja en el análisis en curso un enlace guardado desde otra pantalla o diálogo.
pub fn adopt_link(app: &mut App, src: &str, dst: &str, src_issue: u32, issue: &Issue, origin: LinkOrigin) {
    if app.sync.src.as_deref() != Some(src) || app.sync.dst.as_deref() != Some(dst) {
        return;
    }
    if let Some(plan) = app.sync.plan.as_mut()
        && plan.issues.contains_key(&src_issue)
    {
        plan.link_issue(src_issue, issue, origin);
    }
}

// ---- Acciones ---------------------------------------------------------------

#[cfg(debug_assertions)]
pub fn dev_analyze(app: &mut App) {
    let ids = app.connected_ids();
    app.sync.src = ids.first().cloned();
    app.sync.dst = ids.get(1).cloned();
    analyze(app);
}

fn analyze(app: &mut App) {
    let st = &mut app.sync;
    let (Some(src), Some(dst)) = (&st.src, &st.dst) else { return };
    let (Some(s), Some(d)) = (app.sessions.get(src), app.sessions.get(dst)) else { return };
    let (Some(from), Some(to)) = (dates::parse(&st.from), dates::parse(&st.to)) else {
        st.error = Some("Las fechas deben tener el formato AAAA-MM-DD".into());
        return;
    };
    if from > to {
        st.error = Some("La fecha de inicio es posterior a la de fin".into());
        return;
    }
    st.seq += 1;
    st.loading = true;
    st.error = None;
    st.plan = None;
    st.exec = None;
    st.dismissed_projects.clear();
    st.issue_skip.clear();
    let seq = st.seq;
    let req = sync::LoadRequest {
        src: s.client.clone(),
        dst: d.client.clone(),
        from: dates::iso(from),
        to: dates::iso(to),
        src_project: st.src_project,
        mappings: app.store.pair(src, dst),
    };
    app.worker.spawn(move || Msg::PlanLoaded { seq, result: sync::load(req) });
}

fn execute(app: &mut App, diffs: &[IssueDiff]) {
    let Some(plan) = &app.sync.plan else { return };
    let Some(dst) = app.sync.dst.as_ref().and_then(|d| app.sessions.get(d)) else { return };
    let items = plan.build_items(app.store.settings.add_marker);
    let updates: Vec<IssueDiff> = diffs
        .iter()
        .filter(|d| !d.changes.is_empty() && !app.sync.issue_skip.contains(&d.src_id))
        .cloned()
        .collect();
    if items.is_empty() && updates.is_empty() {
        return;
    }
    app.sync.exec = Some(ExecProgress {
        batch: Local::now().format("%Y%m%d-%H%M%S").to_string(),
        total: items.len() + updates.len(),
        done: 0,
        ok: 0,
        failed: 0,
        hours: 0.0,
        issues_ok: 0,
        issue_warnings: Vec::new(),
        finished: false,
    });
    let client = dst.client.clone();
    app.worker.run(move |out| {
        // Primero las imputaciones: si se cerrase antes el issue, Redmine podría rechazarlas.
        sync::execute(&client, items, |item, result| out.send(Msg::Pushed { item: item.clone(), result }));
        // Después se igualan los issues de DESTINO; el origen solo se ha leído.
        for d in updates {
            let result = issue_sync::apply(&client, d.dst_id, &d.changes)
                .map(|(issue, ignored)| (issue, ignored.into_iter().map(String::from).collect()));
            out.send(Msg::IssueUpdated {
                src_issue: d.src_id,
                snapshot: d.snapshot,
                auto_versions: d.auto_versions,
                result,
            });
        }
        out.send(Msg::ExecFinished);
    });
}

fn issue_updates(app: &mut App, ui: &mut Ui, diffs: &[IssueDiff]) {
    if !app.store.settings.update_issues || diffs.is_empty() {
        return;
    }
    let p = theme::palette(ui);
    let (Some(src), Some(dst)) = (app.sync.src.clone(), app.sync.dst.clone()) else { return };
    let summary = PendingSummary::of(diffs);
    let (dst_statuses, version_options) = issue_widgets::grid_options(app, &dst, &summary);
    let Some(plan) = &app.sync.plan else { return };
    let changed: Vec<&IssueDiff> = diffs.iter().filter(|d| !d.changes.is_empty()).collect();
    let up_to_date = diffs.len() - changed.len();
    let busy = app.sync.exec.as_ref().is_some_and(|e| !e.finished);

    let mut resolved = Default::default();
    let mut toggles: Vec<(u32, bool)> = Vec::new();
    ui.horizontal(|ui| {
        theme::section_title(ui, icon::NOTE_PENCIL, "Actualizar issues de destino");
        if !changed.is_empty() {
            theme::badge(ui, format!("{} con cambios", changed.len()), p.accent);
        }
        if summary.needs_user() {
            theme::badge(ui, "Requiere tu atención", p.warning);
        }
    });
    theme::card(ui, |ui| {
        ui.label(weak(
            ui,
            format!(
                "Los issues de {} se igualarán con los datos de sus issues de {}. El origen solo se lee; nunca se modifica. Los campos se eligen en Ajustes.",
                app.store.instance_name(&dst),
                app.store.instance_name(&src)
            ),
        ));
        resolved =
            issue_widgets::pending_grid(ui, "sync", &summary, &mut app.sync.choices, &dst_statuses, &version_options);
        if !changed.is_empty() {
            ui.add_space(6.0);
            ui.separator();
        }
        for d in &changed {
            let res = plan.issues.get(&d.src_id);
            let dst_subject = match res.map(|r| &r.state) {
                Some(IssueState::Linked { subject, .. }) => subject.clone(),
                _ => String::new(),
            };
            ui.horizontal(|ui| {
                let mut include = !app.sync.issue_skip.contains(&d.src_id);
                if ui.add_enabled_ui(!busy, |ui| theme::checkbox(ui, &mut include, "")).inner.changed() {
                    toggles.push((d.src_id, include));
                }
                ui.label(weak(ui, format!("#{}", d.src_id)));
                ui.label(RichText::new(icon::ARROW_RIGHT).color(p.text_weak));
                ui.hyperlink_to(format!("#{}", d.dst_id), format!("{}/issues/{}", plan.dst_base, d.dst_id));
                ui.add(egui::Label::new(RichText::new(dst_subject).family(theme::semibold())).truncate());
            });
            issue_widgets::change_chips(ui, &d.changes, 30.0);
            ui.add_space(4.0);
        }
        if up_to_date > 0 {
            ui.label(weak(
                ui,
                format!("{}  {}", icon::CHECK, plural(up_to_date, "issue de destino ya está al día.", "issues de destino ya están al día.")),
            ));
        }
    });
    for (id, include) in toggles {
        if include {
            app.sync.issue_skip.remove(&id);
        } else {
            app.sync.issue_skip.insert(id);
        }
    }
    issue_widgets::apply_resolved(app, &src, &dst, resolved);
    ui.add_space(8.0);
}

// ---- Vista ------------------------------------------------------------------

pub fn show(app: &mut App, ui: &mut Ui) {
    let connected = app.connected_ids();
    if app.sync.src.as_ref().is_none_or(|s| !app.sessions.contains_key(s)) {
        app.sync.src = connected.first().cloned();
    }
    if app.sync.dst.as_ref().is_none_or(|d| !app.sessions.contains_key(d) || Some(d) == app.sync.src.as_ref()) {
        app.sync.dst = connected.iter().find(|c| Some(*c) != app.sync.src.as_ref()).cloned();
    }

    let diffs = issue_diffs(app);
    crate::app::page(ui, "sync_page", |ui| {
        theme::page_header(
            ui,
            "Sincronizar imputaciones",
            "Analiza tus imputaciones del Redmine de origen y créalas en el de destino.",
        );
        if connected.len() < 2 {
            let p = theme::palette(ui);
            theme::callout(ui, icon::PLUGS, p.warning, "Necesitas al menos dos Redmines conectados. Usa el botón de conexiones de la barra superior.");
            return;
        }
        config_card(app, ui, &connected);
        ui.add_space(16.0);

        let p = theme::palette(ui);
        if let Some(e) = app.sync.error.clone() {
            theme::callout(ui, icon::WARNING_OCTAGON, p.danger, e);
        }
        if app.sync.loading {
            theme::loading(ui, "Leyendo imputaciones y buscando issues equivalentes…");
            return;
        }
        if app.sync.plan.is_none() {
            theme::empty_state(
                ui,
                icon::ARROWS_LEFT_RIGHT,
                "Listo para analizar",
                "Elige origen, destino y periodo, y pulsa «Analizar».",
            );
            return;
        }
        stats(app, ui);
        ui.add_space(16.0);
        pending_activities(app, ui);
        pending_projects(app, ui);
        pending_issues(app, ui);
        issue_updates(app, ui, &diffs);
        rows_table(app, ui);
        ui.add_space(16.0);
        footer(app, ui, &diffs);
    });

}

fn config_card(app: &mut App, ui: &mut Ui, connected: &[String]) {
    let busy = app.sync.exec.as_ref().is_some_and(|e| !e.finished);
    let mut run = false;
    theme::card(ui, |ui| {
        ui.add_enabled_ui(!busy, |ui| {
            ui.horizontal(|ui| {
                ui.label(weak(ui, "Origen"));
                instance_combo(ui, "sync_src", &mut app.sync.src, connected, &app.store);
                if theme::icon_button(ui, icon::ARROWS_LEFT_RIGHT, "Intercambiar origen y destino").clicked() {
                    std::mem::swap(&mut app.sync.src, &mut app.sync.dst);
                    app.sync.plan = None;
                    app.sync.src_project = None;
                }
                ui.label(weak(ui, "Destino"));
                let before = app.sync.dst.clone();
                instance_combo(ui, "sync_dst", &mut app.sync.dst, connected, &app.store);
                if app.sync.dst != before && app.sync.dst == app.sync.src {
                    app.sync.src = before;
                }
            });
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(weak(ui, "Periodo"));
                let presets = [
                    (Preset::ThisWeek, "Esta semana"),
                    (Preset::LastWeek, "Semana pasada"),
                    (Preset::ThisMonth, "Este mes"),
                    (Preset::LastMonth, "Mes pasado"),
                ];
                let labels = presets.map(|(_, label)| label);
                let current = presets.iter().position(|(p, _)| *p == app.sync.preset);
                if let Some(i) = theme::segmented(ui, "sync_presets", current, &labels) {
                    app.sync.apply_preset(presets[i].0);
                }
                ui.add_space(8.0);
                ui.label(icon::CALENDAR_BLANK);
                let a = ui.add(TextEdit::singleline(&mut app.sync.from).desired_width(104.0));
                ui.label("→");
                let b = ui.add(TextEdit::singleline(&mut app.sync.to).desired_width(104.0));
                if a.changed() || b.changed() {
                    app.sync.preset = Preset::Custom;
                }
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(weak(ui, "Proyecto de origen"));
                let projects = app.sync.src.as_ref().and_then(|s| app.sessions.get(s)).map(|s| &s.projects);
                let selected = app.sync.src_project
                    .and_then(|id| projects.and_then(|ps| ps.iter().find(|p| p.id == id)))
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| "Todos los proyectos".into());
                egui::ComboBox::from_id_salt("sync_src_project")
                    .selected_text(selected)
                    .width(300.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut app.sync.src_project, None, "Todos los proyectos");
                        for p in projects.into_iter().flatten() {
                            ui.selectable_value(&mut app.sync.src_project, Some(p.id), &p.name);
                        }
                    });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if theme::primary_button(ui, format!("{}  Analizar", icon::MAGNIFYING_GLASS)).clicked() {
                        run = true;
                    }
                });
            });
        });
    });
    if run {
        analyze(app);
    }
}

fn instance_combo(ui: &mut Ui, id: &str, value: &mut Option<String>, options: &[String], store: &rdmnsync_core::store::Store) {
    let text = value.as_ref().map(|v| store.instance_name(v)).unwrap_or_default();
    egui::ComboBox::from_id_salt(id).selected_text(text).width(200.0).show_ui(ui, |ui| {
        for o in options {
            ui.selectable_value(value, Some(o.clone()), store.instance_name(o));
        }
    });
}

fn stats(app: &mut App, ui: &mut Ui) {
    let p = theme::palette(ui);
    let Some(plan) = &app.sync.plan else { return };
    let total_h: f64 = plan.rows.iter().map(|r| r.entry.hours).sum();
    let (mut ready, mut ready_h, mut blocked, mut done) = (0, 0.0, 0, 0);
    for r in &plan.rows {
        match plan.readiness(r) {
            Readiness::Finished => done += 1,
            Readiness::Ready { .. } if r.include => {
                ready += 1;
                ready_h += r.entry.hours;
            }
            Readiness::Blocked(_) if r.include => blocked += 1,
            _ => {}
        }
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(12.0, 12.0);
        theme::stat(ui, icon::CLOCK, &format!("imputaciones en origen · {}", theme::hours(total_h)), plan.rows.len(), p.accent);
        theme::stat(ui, icon::CHECK_CIRCLE, &format!("listas para enviar · {}", theme::hours(ready_h)), ready, p.success);
        theme::stat(ui, icon::QUESTION, "requieren tu atención", blocked, p.warning);
        theme::stat(ui, icon::LINK, "ya sincronizadas", done, p.info);
    });
}

fn pending_activities(app: &mut App, ui: &mut Ui) {
    let p = theme::palette(ui);
    let (Some(src), Some(dst)) = (app.sync.src.clone(), app.sync.dst.clone()) else { return };
    let Some(plan) = app.sync.plan.as_mut() else { return };
    if plan.activities.is_empty() {
        return;
    }
    let pending = plan.activities.values().filter(|a| !a.confirmed).count();
    let dst_names: Vec<String> = plan.data.dst_activities.iter().map(|a| a.name.clone()).collect();
    let mut confirmed = Vec::new();
    let id = ui.make_persistent_id("acts_open");
    egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), id, pending > 0)
        .show_header(ui, |ui| {
            theme::section_title(ui, icon::TAG, "Tipos de imputación (actividades)");
            if pending > 0 {
                theme::badge(ui, format!("{pending} por confirmar"), p.warning);
            } else {
                theme::badge(ui, "Todo mapeado", p.success);
            }
        })
        .body(|ui| {
            theme::card(ui, |ui| {
                ui.label(weak(ui, format!(
                    "Cada Redmine nombra las actividades a su manera. Indica a qué actividad de {} corresponde cada una de {}; se recordará para esta pareja.",
                    app.store.instance_name(&dst), app.store.instance_name(&src)
                )));
                let suggested = plan.activities.values().filter(|a| !a.confirmed && a.dst.is_some()).count();
                if suggested > 1 && ui.button(format!("{}  Confirmar las {suggested} sugerencias", icon::CHECKS)).clicked() {
                    for (name, res) in plan.activities.iter_mut().filter(|(_, a)| !a.confirmed) {
                        if let Some(d) = &res.dst {
                            res.confirmed = true;
                            confirmed.push((name.clone(), d.clone()));
                        }
                    }
                }
                ui.add_space(6.0);
                egui::Grid::new("acts_grid").num_columns(4).spacing(vec2(12.0, 8.0)).show(ui, |ui| {
                    for (name, res) in plan.activities.iter_mut() {
                        ui.label(RichText::new(name).family(theme::semibold()));
                        ui.label(RichText::new(icon::ARROW_RIGHT).color(p.text_weak));
                        let before = res.dst.clone();
                        egui::ComboBox::from_id_salt(("act", name.as_str()))
                            .selected_text(res.dst.clone().unwrap_or_else(|| "Elegir…".into()))
                            .width(220.0)
                            .show_ui(ui, |ui| {
                                for d in &dst_names {
                                    ui.selectable_value(&mut res.dst, Some(d.clone()), d);
                                }
                            });
                        let changed = res.dst != before;
                        if res.confirmed {
                            if changed {
                                if let Some(d) = &res.dst {
                                    confirmed.push((name.clone(), d.clone()));
                                }
                            }
                            ui.label(RichText::new(format!("{}  Mapeado", icon::CHECK)).color(p.success));
                        } else {
                            ui.add_enabled_ui(res.dst.is_some(), |ui| {
                                if ui.button(format!("{}  Confirmar", icon::CHECK)).clicked() {
                                    res.confirmed = true;
                                    confirmed.push((name.clone(), res.dst.clone().unwrap_or_default()));
                                }
                            });
                        }
                        ui.end_row();
                    }
                });
            });
        });
    if !confirmed.is_empty() {
        let pair = app.store.pair_mut(&src, &dst);
        for (s, d) in confirmed {
            pair.set_activity(&s, &d);
        }
        app.save();
    }
    ui.add_space(8.0);
}

fn pending_projects(app: &mut App, ui: &mut Ui) {
    let p = theme::palette(ui);
    let (Some(src), Some(dst)) = (app.sync.src.clone(), app.sync.dst.clone()) else { return };
    let Some(dst_projects) = app.sessions.get(&dst).map(|s| s.projects.clone()) else { return };
    let known = app.store.pair(&src, &dst).projects;
    let Some(plan) = app.sync.plan.as_mut() else { return };

    let suggestions = plan.project_suggestions(&known, &dst_projects);
    // Las imputaciones sin issue parten de la sugerencia deducida de los issues enlazados.
    for s in &suggestions {
        if let Some(res) = plan.projects.get_mut(&s.src_id)
            && !res.confirmed
            && res.dst.is_none()
        {
            res.dst = Some((s.dst_id, s.dst_name.clone()));
        }
    }
    let extra: Vec<&ProjectSuggestion> = suggestions
        .iter()
        .filter(|s| !plan.projects.contains_key(&s.src_id) && !app.sync.dismissed_projects.contains(&s.src_id))
        .collect();
    let pending_rows = plan.projects.values().any(|r| !r.confirmed);
    if !pending_rows && extra.is_empty() {
        return;
    }

    let mut confirmed: Vec<(u32, String, u32, String)> = Vec::new();
    let mut dismissed = Vec::new();
    theme::section_title(ui, icon::FOLDERS, "Proyectos de destino");
    theme::card(ui, |ui| {
        if pending_rows {
            ui.label(weak(ui, "Hay imputaciones sin issue. Elige en qué proyecto del destino se registrarán."));
            ui.add_space(6.0);
            egui::Grid::new("proj_grid").num_columns(4).spacing(vec2(12.0, 8.0)).show(ui, |ui| {
                for (src_id, res) in plan.projects.iter_mut().filter(|(_, r)| !r.confirmed) {
                    ui.label(RichText::new(&res.src_name).family(theme::semibold()));
                    ui.label(RichText::new(icon::ARROW_RIGHT).color(p.text_weak));
                    egui::ComboBox::from_id_salt(("proj", *src_id))
                        .selected_text(res.dst.as_ref().map(|d| d.1.clone()).unwrap_or_else(|| "Elegir…".into()))
                        .width(280.0)
                        .show_ui(ui, |ui| {
                            for dp in &dst_projects {
                                ui.selectable_value(&mut res.dst, Some((dp.id, dp.name.clone())), &dp.name);
                            }
                        });
                    ui.horizontal(|ui| {
                        ui.add_enabled_ui(res.dst.is_some(), |ui| {
                            if ui.button(format!("{}  Confirmar", icon::CHECK)).clicked()
                                && let Some((id, name)) = &res.dst
                            {
                                confirmed.push((*src_id, res.src_name.clone(), *id, name.clone()));
                            }
                        });
                        let hint = suggestions
                            .iter()
                            .find(|s| s.src_id == *src_id && res.dst.as_ref().map(|d| d.0) == Some(s.dst_id));
                        if let Some(s) = hint {
                            theme::badge(ui, format!("sugerido · {} de {} issues", s.agreeing, s.linked), p.info)
                                .on_hover_text("Es el proyecto donde están la mayoría de sus issues enlazados");
                        }
                    });
                    ui.end_row();
                }
            });
        }
        if !extra.is_empty() {
            if pending_rows {
                ui.separator();
            }
            ui.label(weak(
                ui,
                "Según los issues enlazados, estos proyectos parecen corresponderse. Si lo confirmas, se \
                 usará para buscar issues en próximos análisis y como proyecto por defecto al crearlos.",
            ));
            ui.add_space(6.0);
            egui::Grid::new("proj_suggest_grid").num_columns(5).spacing(vec2(12.0, 8.0)).show(ui, |ui| {
                for s in &extra {
                    ui.label(RichText::new(&s.src_name).family(theme::semibold()));
                    ui.label(RichText::new(icon::ARROW_RIGHT).color(p.text_weak));
                    ui.label(&s.dst_name);
                    theme::badge(ui, format!("{} de {} issues", s.agreeing, s.linked), p.info);
                    ui.horizontal(|ui| {
                        if ui.button(format!("{}  Confirmar", icon::CHECK)).clicked() {
                            confirmed.push((s.src_id, s.src_name.clone(), s.dst_id, s.dst_name.clone()));
                        }
                        if ui.button(RichText::new("Ignorar").color(p.text_weak)).clicked() {
                            dismissed.push(s.src_id);
                        }
                    });
                    ui.end_row();
                }
            });
        }
    });
    app.sync.dismissed_projects.extend(dismissed);
    if !confirmed.is_empty() {
        for (sid, _, did, dname) in &confirmed {
            plan.set_project(*sid, *did, dname);
        }
        let pair = app.store.pair_mut(&src, &dst);
        for (sid, sname, did, dname) in confirmed {
            pair.projects.insert(sid, ProjectLink { src_name: sname, dst_id: did, dst_name: dname });
        }
        app.save();
    }
    ui.add_space(8.0);
}

enum IssueAction {
    Confirm(u32, usize),
    Manual(u32, u32),
    Create(u32),
    Skip(u32),
}

fn pending_issues(app: &mut App, ui: &mut Ui) {
    let p = theme::palette(ui);
    let Some(plan) = app.sync.plan.as_mut() else { return };
    let src_base = plan.src_base.clone();
    let pending: Vec<u32> = plan
        .issues
        .iter()
        .filter(|(_, r)| matches!(r.state, IssueState::Pending(_)))
        .map(|(id, _)| *id)
        .collect();
    if pending.is_empty() {
        return;
    }
    let hours: HashMap<u32, f64> = plan.rows.iter().fold(HashMap::new(), |mut acc, r| {
        if let Some(i) = r.entry.issue_id() {
            *acc.entry(i).or_default() += r.entry.hours;
        }
        acc
    });
    let mut action = None;
    ui.horizontal(|ui| {
        theme::section_title(ui, icon::QUESTION, "Issues por confirmar");
        theme::badge(ui, pending.len().to_string(), p.warning);
    });
    for id in pending {
        let res = plan.issues.get_mut(&id).expect("issue pendiente");
        let conf = match res.state {
            IssueState::Pending(c) => c,
            _ => Confidence::NotFound,
        };
        theme::card(ui, |ui| {
            ui.horizontal(|ui| {
                theme::badge(ui, format!("#{}", id), p.accent);
                ui.hyperlink_to(RichText::new(&res.src.subject).family(theme::semibold()), format!("{src_base}/issues/{id}"));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    match conf {
                        Confidence::NotFound => theme::badge(ui, "Sin equivalente claro", p.danger),
                        _ => theme::badge(ui, "Dudoso", p.warning),
                    };
                    ui.label(weak(ui, format!("{} · {}", res.src.project.name, theme::hours(*hours.get(&id).unwrap_or(&0.0)))));
                });
            });
            ui.add_space(4.0);
            let shown: Vec<_> = res.candidates.iter().enumerate().filter(|(_, c)| c.score >= 0.25).take(5).collect();
            if shown.is_empty() {
                ui.label(weak(ui, "No se ha encontrado ningún issue parecido en el destino."));
            }
            for (i, c) in shown {
                ui.horizontal(|ui| {
                    ui.radio_value(&mut res.choice, i, "");
                    theme::confidence_badge(ui, c.score);
                    ui.label(weak(ui, format!("#{}", c.issue_id)));
                    ui.add(egui::Label::new(&c.subject).truncate()).on_hover_text(&c.reason);
                    ui.label(weak(ui, format!("· {} · {}", c.project, c.status)));
                });
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let has_choice = res.candidates.get(res.choice).is_some_and(|c| c.score >= 0.25);
                ui.add_enabled_ui(has_choice, |ui| {
                    if theme::primary_button(ui, format!("{}  Usar seleccionado", icon::CHECK)).clicked() {
                        action = Some(IssueAction::Confirm(id, res.choice));
                    }
                });
                if ui.button(format!("{}  Crear issue en destino", icon::FILE_PLUS)).clicked() {
                    action = Some(IssueAction::Create(id));
                }
                ui.add_space(8.0);
                ui.add(TextEdit::singleline(&mut res.manual).hint_text("Nº de issue").desired_width(110.0));
                let manual = res.manual.trim().trim_start_matches('#').parse::<u32>().ok();
                ui.add_enabled_ui(manual.is_some(), |ui| {
                    if ui.button(format!("{}  Enlazar", icon::LINK)).clicked() {
                        action = manual.map(|m| IssueAction::Manual(id, m));
                    }
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button(RichText::new(format!("{}  Omitir", icon::PROHIBIT)).color(p.text_weak)).clicked() {
                        action = Some(IssueAction::Skip(id));
                    }
                });
            });
        });
        ui.add_space(6.0);
    }
    match action {
        Some(IssueAction::Confirm(id, idx)) => {
            let Some(c) = plan.issues.get(&id).and_then(|r| r.candidates.get(idx)).cloned() else { return };
            let issue = plan.data.dst_pool.iter().find(|i| i.id == c.issue_id).cloned();
            if let Some(issue) = issue {
                confirm_link(app, id, &issue, LinkOrigin::Confirmed);
            }
        }
        Some(IssueAction::Manual(id, dst_id)) => {
            if let Some(issue) = plan.data.dst_pool.iter().find(|i| i.id == dst_id).cloned() {
                confirm_link(app, id, &issue, LinkOrigin::Confirmed);
            } else if let Some(client) = app.sync.dst.as_ref().and_then(|d| app.sessions.get(d)).map(|s| s.client.clone()) {
                app.worker.spawn(move || Msg::ManualIssue {
                    src_issue: id,
                    result: client.issue(dst_id).map_err(|e| e.to_string()),
                });
            }
        }
        Some(IssueAction::Create(id)) => open_create(app, id),
        Some(IssueAction::Skip(id)) => {
            if let Some(r) = plan.issues.get_mut(&id) {
                r.state = IssueState::Skipped;
            }
            for row in plan.rows.iter_mut().filter(|r| r.entry.issue_id() == Some(id)) {
                row.include = false;
            }
        }
        None => {}
    }
    ui.add_space(8.0);
}

fn rows_table(app: &mut App, ui: &mut Ui) {
    let p = theme::palette(ui);
    let Some(plan) = app.sync.plan.as_mut() else { return };
    let busy = app.sync.exec.as_ref().is_some_and(|e| !e.finished);
    ui.horizontal(|ui| {
        theme::section_title(ui, icon::LIST_CHECKS, "Imputaciones");
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            theme::toggle_chip(ui, &mut app.sync.only_pending, format!("{}  Ocultar ya sincronizadas", icon::EYE_SLASH));
        });
    });
    if plan.rows.is_empty() {
        theme::empty_state(ui, icon::CLOCK, "Sin imputaciones", "No hay imputaciones tuyas en el origen para este periodo.");
        return;
    }
    let visible: Vec<usize> = (0..plan.rows.len())
        .filter(|&i| !app.sync.only_pending || !matches!(plan.rows[i].sync, RowSync::Already { .. } | RowSync::Done { .. }))
        .collect();
    let mut unlink = None;
    let mut toggles = Vec::new();
    let dst_base = plan.dst_base.clone();
    theme::card_frame(ui).inner_margin(Margin::same(8)).show(ui, |ui| {
        TableBuilder::new(ui)
            .id_salt("plan_rows")
            .striped(true)
            .sense(egui::Sense::click())
            .vscroll(false)
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::exact(28.0))
            .column(Column::exact(84.0))
            .column(Column::exact(56.0))
            .column(Column::initial(230.0).at_least(140.0).clip(true).resizable(true))
            .column(Column::initial(250.0).at_least(140.0).clip(true).resizable(true))
            .column(Column::initial(190.0).at_least(120.0).clip(true).resizable(true))
            .column(Column::remainder().at_least(150.0).clip(true))
            .header(26.0, |mut h| {
                for t in ["", "Fecha", "Horas", "Issue origen", "Issue destino", "Actividad", "Estado"] {
                    h.col(|ui| {
                        ui.label(weak(ui, t).size(12.0));
                    });
                }
            })
            .body(|body| {
                body.rows(34.0, visible.len(), |mut row| {
                    let idx = visible[row.index()];
                    let r = &plan.rows[idx];
                    let readiness = plan.readiness(r);
                    let finished = matches!(readiness, Readiness::Finished);
                    row.col(|ui| {
                        let mut inc = r.include;
                        if ui.add_enabled_ui(!finished && !busy, |ui| theme::checkbox(ui, &mut inc, "")).inner.changed() {
                            toggles.push((idx, inc));
                        }
                    });
                    row.col(|ui| {
                        ui.label(dates::pretty(&r.entry.spent_on)).on_hover_text(dates::weekday_es(
                            dates::parse(&r.entry.spent_on).unwrap_or_else(dates::today),
                        ));
                    });
                    row.col(|ui| {
                        ui.label(RichText::new(theme::hours(r.entry.hours)).family(theme::semibold()));
                    });
                    row.col(|ui| match r.entry.issue_id().and_then(|i| plan.issues.get(&i)) {
                        Some(res) => {
                            ui.add(egui::Label::new(format!("#{} {}", res.src.id, res.src.subject)).truncate())
                                .on_hover_text(format!("{}\n\n{}", res.src.subject, r.entry.comments_text()));
                        }
                        None => {
                            ui.label(weak(ui, format!("{}  {}", icon::FOLDER, r.entry.project.name)));
                        }
                    });
                    row.col(|ui| match r.entry.issue_id().and_then(|i| plan.issues.get(&i).map(|res| (i, res))) {
                        Some((sid, res)) => match &res.state {
                            IssueState::Linked { dst_id, subject, origin, score, project, .. } => {
                                if !finished && !busy && theme::icon_button(ui, icon::LINK_BREAK, "Cambiar el issue de destino").clicked() {
                                    unlink = Some(sid);
                                }
                                if *origin == LinkOrigin::Auto {
                                    theme::confidence_badge(ui, *score);
                                }
                                ui.hyperlink_to(format!("#{dst_id}"), format!("{dst_base}/issues/{dst_id}"));
                                ui.add(egui::Label::new(subject).truncate())
                                    .on_hover_text(format!("{subject}
Proyecto: {project}"));
                            }
                            IssueState::Pending(_) => {
                                ui.label(RichText::new(format!("{}  Por confirmar", icon::QUESTION)).color(p.warning));
                            }
                            IssueState::Skipped => {
                                ui.label(weak(ui, "Omitido"));
                            }
                        },
                        None => match plan.projects.get(&r.entry.project.id) {
                            Some(pr) if pr.confirmed => {
                                ui.label(format!("{}  {}", icon::FOLDER, pr.dst.as_ref().map(|d| d.1.as_str()).unwrap_or("")));
                            }
                            _ => {
                                ui.label(RichText::new("Proyecto por elegir").color(p.warning));
                            }
                        },
                    });
                    row.col(|ui| {
                        let src = &r.entry.activity.name;
                        match plan.activity_for_row(r) {
                            Some(dst) if matching::same_name(src, &dst) => {
                                theme::badge(ui, dst, p.info);
                            }
                            Some(dst) => {
                                ui.label(weak(ui, src));
                                ui.label(weak(ui, icon::ARROW_RIGHT));
                                theme::badge(ui, dst, p.info);
                            }
                            None => {
                                ui.label(weak(ui, src));
                                ui.label(RichText::new(icon::QUESTION).color(p.warning));
                            }
                        }
                    });
                    row.col(|ui| row_status(ui, &p, r.include, &r.sync, &readiness));
                });
            });
    });
    for (idx, inc) in toggles {
        if let Some(r) = plan.rows.get_mut(idx) {
            r.include = inc;
        }
    }
    if let Some(sid) = unlink {
        plan.unlink_issue(sid);
    }
}

fn row_status(ui: &mut Ui, p: &theme::Palette, include: bool, sync: &RowSync, readiness: &Readiness) {
    match sync {
        RowSync::Done { dst_entry_id } => {
            theme::badge(ui, format!("{}  Creada #{dst_entry_id}", icon::CHECK), p.success);
        }
        RowSync::Already { dst_entry_id } => {
            theme::badge(ui, format!("{}  Ya sincronizada", icon::LINK), p.info)
                .on_hover_text(format!("Imputación #{dst_entry_id} en el destino"));
        }
        RowSync::Failed(e) => {
            theme::badge(ui, format!("{}  Error", icon::WARNING), p.danger).on_hover_text(e);
            ui.add(egui::Label::new(RichText::new(e).color(p.danger).size(12.0)).truncate());
        }
        RowSync::Duplicate { dst_entry_id } => {
            theme::badge(ui, format!("{}  ¿Duplicada?", icon::COPY), p.warning).on_hover_text(format!(
                "Ya existe la imputación #{dst_entry_id} en el destino con la misma fecha, horas e issue. Márcala solo si quieres crearla igualmente."
            ));
        }
        RowSync::New => match readiness {
            _ if !include => {
                ui.label(RichText::new("No se enviará").color(p.text_weak));
            }
            Readiness::Ready { .. } => {
                theme::badge(ui, format!("{}  Lista", icon::CHECK_CIRCLE), p.success);
            }
            Readiness::Blocked(why) => {
                theme::badge(ui, format!("{}  {why}", icon::QUESTION), p.warning);
            }
            Readiness::Finished => {}
        },
    }
}

fn footer(app: &mut App, ui: &mut Ui, diffs: &[IssueDiff]) {
    let p = theme::palette(ui);
    let Some(plan) = &app.sync.plan else { return };
    let items = plan.build_items(app.store.settings.add_marker);
    let hours: f64 = items.iter().map(|i| i.new.hours).sum();
    let updates = diffs
        .iter()
        .filter(|d| !d.changes.is_empty() && !app.sync.issue_skip.contains(&d.src_id))
        .count();
    let mut go = false;
    let mut settings_changed = false;
    theme::card(ui, |ui| {
        if let Some(exec) = &app.sync.exec {
            let frac = exec.done as f32 / exec.total.max(1) as f32;
            let frac = theme::ease_to_from(ui, ui.scope_id().with("exec_progress"), frac, 0.4, 0.0);
            ui.add(
                egui::ProgressBar::new(frac)
                    .text(format!(
                        "{}/{} · {} imputaciones · {} issues actualizados · {} con error",
                        exec.done, exec.total, exec.ok, exec.issues_ok, exec.failed
                    ))
                    .fill(if exec.failed > 0 || !exec.issue_warnings.is_empty() { p.warning } else { p.success }),
            );
            ui.add_space(6.0);
        }
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                settings_changed |= theme::checkbox(
                    ui,
                    &mut app.store.settings.update_issues,
                    "Igualar también los issues de destino con los de origen",
                )
                    .on_hover_text("Estado, % realizado, fechas, estimación y versión (configurable en Ajustes). El issue de origen nunca se modifica.")
                    .changed();
                let marker = if app.store.settings.add_marker {
                    format!("Se añadirá la marca [sync:{}#…] al comentario en el destino.", app.sync.src.as_deref().unwrap_or(""))
                } else {
                    "Sin marca de sincronización en los comentarios (desactivada en Ajustes).".into()
                };
                ui.label(weak(ui, marker));
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let busy = app.sync.exec.as_ref().is_some_and(|e| !e.finished);
                let nothing = items.is_empty() && updates == 0;
                ui.add_enabled_ui(!nothing && !busy, |ui| {
                    let mut parts = Vec::new();
                    if !items.is_empty() {
                        parts.push(format!("crear {} ({})", plural(items.len(), "imputación", "imputaciones"), theme::hours(hours)));
                    }
                    if updates > 0 {
                        parts.push(format!("actualizar {}", plural(updates, "issue", "issues")));
                    }
                    let text = if nothing {
                        "Nada que sincronizar".to_string()
                    } else {
                        let joined = parts.join(" y ");
                        let mut chars = joined.chars();
                        let first = chars.next().map(|c| c.to_uppercase().collect::<String>()).unwrap_or_default();
                        format!("{}  {first}{}", icon::ROCKET_LAUNCH, chars.as_str())
                    };
                    if theme::primary_button(ui, text).clicked() {
                        go = true;
                    }
                });
            });
        });
    });
    if settings_changed {
        app.save();
    }
    if go {
        execute(app, diffs);
    }
}

fn open_create(app: &mut App, src_issue: u32) {
    let (Some(src), Some(dst)) = (app.sync.src.clone(), app.sync.dst.clone()) else { return };
    let Some(plan) = &app.sync.plan else { return };
    let Some(res) = plan.issues.get(&src_issue) else { return };
    let hint = res.candidates.first().filter(|c| c.score >= 0.4).map(|c| c.project_id);
    let url = format!("{}/issues/{}", plan.src_base, src_issue);
    let issue = res.src.clone();
    crate::ui::create_issue::open(app, &src, &dst, issue, url, hint);
}
