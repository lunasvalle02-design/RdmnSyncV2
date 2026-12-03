//! Explorador: comparación del issue seleccionado con su equivalente en otro Redmine (destino).
//! Indica si está al día y permite igualarlo; si no tiene equivalente, enlazar uno parecido o
//! crearlo. El Redmine de origen solo se lee.

use egui::{Align, Layout, RichText, TextEdit, Ui};

use rdmnsync_core::issue_sync;
use rdmnsync_core::matching::Confidence;
use rdmnsync_core::redmine::Issue;
use rdmnsync_core::store::LinkOrigin;
use rdmnsync_core::sync::{self, IssueMatch, MatchRequest};

use crate::app::{App, Loadable, Msg, ToastKind, weak};
use crate::theme::{self, icon};
use crate::ui::issue_widgets::{self, Applied, PendingChoices, PendingSummary};
use crate::ui::{create_issue, sync_view};

#[derive(Default)]
pub struct CompareState {
    /// Instancia de destino elegida.
    dst: Option<String>,
    seq: u64,
    /// (origen, destino, issue de origen) de la última comparación pedida.
    key: Option<(String, String, u32)>,
    data: Loadable<Box<IssueMatch>>,
    /// Se buscan candidatos para sustituir el enlace existente.
    changing: bool,
    choice: usize,
    manual: String,
    choices: PendingChoices,
    /// Hay una actualización o una lectura de issue en curso.
    busy: bool,
}

enum Action {
    Reload,
    Change,
    CancelChange,
    Use(u32),
    Manual(u32),
    Create,
    ConfirmAuto,
    Update,
}

// ---- Mensajes ---------------------------------------------------------------

pub fn on_compare(app: &mut App, seq: u64, result: Result<IssueMatch, String>) {
    let st = &mut app.explorer.compare;
    if seq != st.seq {
        return;
    }
    st.data = match result {
        Ok(mut m) => {
            // Al cambiar el enlace, el usuario elige: no se empareja solo.
            if st.changing {
                m.linked = None;
            }
            Loadable::Ready(Box::new(m))
        }
        Err(e) => Loadable::Failed(e),
    };
}

pub fn on_link_issue(app: &mut App, seq: u64, result: Result<Issue, String>) {
    if seq != app.explorer.compare.seq {
        return;
    }
    app.explorer.compare.busy = false;
    match result {
        Ok(issue) => link(app, &issue, LinkOrigin::Confirmed),
        Err(e) => app.toast(ToastKind::Error, format!("No se pudo leer el issue: {e}")),
    }
}

pub fn on_updated(app: &mut App, src: String, dst: String, applied: Applied, result: Result<(Issue, Vec<String>), String>) {
    app.explorer.compare.busy = false;
    let (issue, ignored) = match result {
        Ok(ok) => ok,
        Err(e) => {
            app.toast(ToastKind::Error, format!("No se pudo actualizar el issue de destino: {e}"));
            return;
        }
    };
    let src_issue = applied.src_issue;
    let warning = issue_widgets::remember_update(app, &src, &dst, applied, &issue, &ignored);
    app.save();
    let st = &mut app.explorer.compare;
    if st.key == Some((src, dst.clone(), src_issue))
        && let Loadable::Ready(m) = &mut st.data
        && let Some(linked) = &mut m.linked
    {
        linked.0 = issue.clone();
    }
    match warning {
        Some(w) => app.toast(ToastKind::Warning, w),
        None => app.toast(
            ToastKind::Success,
            format!("Issue #{} actualizado en {}", issue.id, app.store.instance_name(&dst)),
        ),
    }
}

/// Refleja en la comparación un enlace guardado desde otro sitio (p. ej. el diálogo de creación).
pub fn adopt_link(app: &mut App, src: &str, dst: &str, src_issue: u32, issue: &Issue, origin: LinkOrigin) {
    let st = &mut app.explorer.compare;
    if st.key.as_ref().is_some_and(|(s, d, i)| s == src && d == dst && *i == src_issue)
        && let Loadable::Ready(m) = &mut st.data
    {
        m.linked = Some((issue.clone(), origin, 1.0));
        m.broken_link = None;
        st.changing = false;
    }
}

// ---- Acciones ---------------------------------------------------------------

/// Destino por defecto: el elegido si sigue conectado y no es el origen; si no, el primero.
fn ensure_dst(app: &mut App, src: &str) -> Option<String> {
    let others: Vec<String> = app.connected_ids().into_iter().filter(|i| i != src).collect();
    let st = &mut app.explorer.compare;
    if st.dst.as_ref().is_none_or(|d| !others.contains(d)) {
        st.dst = others.first().cloned();
    }
    st.dst.clone()
}

fn load(app: &mut App, src: &str, issue: &Issue, ignore_link: bool) {
    let Some(dst) = ensure_dst(app, src) else { return };
    let (Some(s), Some(d)) = (app.sessions.get(src), app.sessions.get(&dst)) else { return };
    let req = MatchRequest {
        src_issue: issue.clone(),
        src_base: s.client.base_url().to_string(),
        dst: d.client.clone(),
        dst_user_id: d.user.id,
        mappings: app.store.pair(src, &dst),
        ignore_link,
        auto_threshold: app.store.settings.auto_threshold,
        ask_threshold: app.store.settings.ask_threshold,
    };
    let st = &mut app.explorer.compare;
    st.seq += 1;
    st.key = Some((src.to_string(), dst, issue.id));
    st.data = Loadable::Loading;
    st.changing = ignore_link;
    st.choice = 0;
    st.manual.clear();
    st.busy = false;
    let seq = st.seq;
    app.worker.spawn(move || Msg::ExplorerCompare { seq, result: sync::match_issue(req) });
}

/// Enlaza el issue de origen comparado con `issue` y lo guarda en los mapeos de la pareja.
fn link(app: &mut App, issue: &Issue, origin: LinkOrigin) {
    let Some((src, dst, src_issue)) = app.explorer.compare.key.clone() else { return };
    let subject = match &app.explorer.compare.data {
        Loadable::Ready(m) => m.src.subject.clone(),
        _ => return,
    };
    issue_widgets::store_link(app, &src, &dst, src_issue, &subject, issue, origin);
    app.save();
    sync_view::adopt_link(app, &src, &dst, src_issue, issue, origin);
    adopt_link(app, &src, &dst, src_issue, issue, origin);
    app.toast(ToastKind::Success, format!("Enlazado con #{} {}", issue.id, issue.subject));
}

// ---- Vista ------------------------------------------------------------------

pub fn show(app: &mut App, ui: &mut Ui, issue: &Issue) {
    let p = theme::palette(ui);
    let Some(src) = app.explorer.inst.clone() else { return };
    let others: Vec<String> = app.connected_ids().into_iter().filter(|i| *i != src).collect();

    ui.add_space(14.0);
    let mut action = None;
    let mut new_dst = None;
    ui.horizontal(|ui| {
        theme::section_title(ui, icon::ARROWS_LEFT_RIGHT, "Comparar con destino");
        if others.is_empty() {
            return;
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if theme::icon_button(ui, icon::ARROW_CLOCKWISE, "Volver a comparar").clicked() {
                action = Some(Action::Reload);
            }
            let current = app.explorer.compare.dst.clone();
            if others.len() > 1 {
                egui::ComboBox::from_id_salt("compare_dst")
                    .selected_text(current.as_deref().map(|d| app.store.instance_name(d)).unwrap_or_default())
                    .width(150.0)
                    .show_ui(ui, |ui| {
                        for o in &others {
                            if ui.selectable_label(current.as_ref() == Some(o), app.store.instance_name(o)).clicked() {
                                new_dst = Some(o.clone());
                            }
                        }
                    });
            } else if let Some(d) = &current {
                theme::badge(ui, app.store.instance_name(d), p.info);
            }
        });
    });
    if others.is_empty() {
        theme::callout(
            ui,
            icon::PLUGS,
            p.info,
            "Conecta otro Redmine para comparar este issue con su equivalente en el destino.",
        );
        return;
    }
    if let Some(d) = new_dst {
        app.explorer.compare.dst = Some(d);
    }
    let Some(dst) = ensure_dst(app, &src) else { return };
    let key = Some((src.clone(), dst.clone(), issue.id));
    if app.explorer.compare.key != key || matches!(action, Some(Action::Reload)) {
        load(app, &src, issue, false);
        return;
    }

    let m = match &app.explorer.compare.data {
        Loadable::Idle | Loadable::Loading => {
            theme::card(ui, |ui| theme::skeleton(ui, 2));
            return;
        }
        Loadable::Failed(e) => {
            theme::callout(ui, icon::WARNING_OCTAGON, p.danger, e.clone());
            return;
        }
        Loadable::Ready(m) => m,
    };
    let dst_name = app.store.instance_name(&dst);
    let Some(dst_session) = app.sessions.get(&dst) else { return };
    let dst_client = dst_session.client.clone();

    let diff = m.linked.as_ref().map(|(d, ..)| issue_widgets::diffs(app, &src, &dst, [(&m.src, d)]).remove(0));
    issue_widgets::request_versions(app, &dst, diff.as_slice());
    let summary = PendingSummary::of(diff.as_slice());
    let (dst_statuses, version_options) = issue_widgets::grid_options(app, &dst, &summary);
    let fields = issue_widgets::compared_fields(app).join(", ");
    let respect = app.store.settings.respect_dst_changes;
    let mut resolved = Default::default();

    let st = &mut app.explorer.compare;
    let Loadable::Ready(m) = &st.data else { return };
    match (&m.linked, &diff) {
        (Some((d, origin, score)), Some(diff)) => {
            theme::card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.hyperlink_to(
                        RichText::new(format!("#{}", d.id)).family(theme::semibold()),
                        dst_client.issue_url(d.id),
                    );
                    ui.add(egui::Label::new(RichText::new(&d.subject).family(theme::semibold())).truncate())
                        .on_hover_text(&d.subject);
                });
                ui.horizontal(|ui| {
                    let meta = format!("{} · {} · {}", d.tracker.name, d.status.name, d.project.name);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if !st.busy && theme::icon_button(ui, icon::LINK_BREAK, "Cambiar el issue de destino").clicked() {
                            action = Some(Action::Change);
                        }
                        match origin {
                            LinkOrigin::Auto => {
                                theme::confidence_badge(ui, *score)
                                    .on_hover_text("Emparejado automáticamente por su parecido; aún no está confirmado.");
                            }
                            LinkOrigin::Created => {
                                theme::badge(ui, format!("{}  Creado desde el origen", icon::LINK), p.info);
                            }
                            _ => {
                                theme::badge(ui, format!("{}  Enlazado", icon::LINK), p.info);
                            }
                        }
                        // Lo que queda a la izquierda de las insignias; recortado para no ensanchar el panel.
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.add(egui::Label::new(weak(ui, &meta)).truncate()).on_hover_text(&meta);
                        });
                    });
                });
                if *origin == LinkOrigin::Auto {
                    ui.horizontal(|ui| {
                        ui.label(weak(ui, "¿Es el issue correcto?"));
                        if ui.button(format!("{}  Confirmar enlace", icon::CHECK)).clicked() {
                            action = Some(Action::ConfirmAuto);
                        }
                    });
                }
                ui.add_space(6.0);

                if summary.needs_user() {
                    theme::callout(
                        ui,
                        icon::QUESTION,
                        p.warning,
                        "Algunos valores del origen no tienen equivalente en el destino. Emparéjalos para completar la comparación.",
                    );
                }
                resolved =
                    issue_widgets::pending_grid(ui, "explorer", &summary, &mut st.choices, &dst_statuses, &version_options);

                if diff.changes.is_empty() {
                    if !summary.needs_user() && !summary.loading {
                        theme::callout(
                            ui,
                            icon::CHECK_CIRCLE,
                            p.success,
                            format!("Al día: el issue de {dst_name} coincide con el de origen."),
                        );
                    }
                } else {
                    let n = diff.changes.len();
                    theme::callout(
                        ui,
                        icon::WARNING,
                        p.warning,
                        format!(
                            "No está al día: {}. Al actualizarlo, el issue de {dst_name} quedará así:",
                            sync_view::plural(n, "campo difiere", "campos difieren")
                        ),
                    );
                    ui.add_space(4.0);
                    issue_widgets::change_chips(ui, &diff.changes, 0.0);
                    ui.add_space(6.0);
                    ui.horizontal(|ui| {
                        ui.add_enabled_ui(!st.busy, |ui| {
                            let text = format!("{}  Actualizar issue de destino", icon::NOTE_PENCIL);
                            if theme::primary_button(ui, text).clicked() {
                                action = Some(Action::Update);
                            }
                        });
                        if st.busy {
                            ui.spinner();
                        }
                    });
                }
                ui.add_space(4.0);
                let mut note = format!("Se comparan: {fields} (configurable en Ajustes). El origen nunca se modifica.");
                if fields.is_empty() {
                    note = "No hay campos que comparar: actívalos en Ajustes.".into();
                } else if respect {
                    note.push_str(" Los cambios hechos a mano en el destino se respetan mientras el origen no cambie.");
                }
                ui.label(weak(ui, note).size(12.0));
            });
        }
        _ => {
            if let Some(id) = m.broken_link {
                theme::callout(
                    ui,
                    icon::LINK_BREAK,
                    p.warning,
                    format!("El issue enlazado #{id} ya no existe en {dst_name} o no tienes acceso. Elige otro o créalo."),
                );
                ui.add_space(6.0);
            }
            theme::card(ui, |ui| {
                ui.horizontal(|ui| {
                    match (st.changing, m.confidence) {
                        (true, _) | (_, Confidence::Sure) => theme::badge(ui, "Elige el equivalente", p.info),
                        (_, Confidence::Doubtful) => theme::badge(ui, "Equivalente dudoso", p.warning),
                        (_, Confidence::NotFound) => theme::badge(ui, format!("Sin equivalente en {dst_name}"), p.danger),
                    };
                    if st.changing {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.button(RichText::new("Cancelar").color(p.text_weak)).clicked() {
                                action = Some(Action::CancelChange);
                            }
                        });
                    }
                });
                ui.label(weak(
                    ui,
                    format!("Elige el issue de {dst_name} que corresponde a este, enlaza otro por su número o créalo con los mismos datos."),
                ));
                ui.add_space(4.0);
                let shown: Vec<_> = m.candidates.iter().enumerate().filter(|(_, c)| c.score >= 0.25).take(5).collect();
                if shown.is_empty() {
                    ui.label(weak(ui, "No se ha encontrado ningún issue parecido en el destino."));
                }
                for (i, c) in shown {
                    ui.horizontal(|ui| {
                        ui.radio_value(&mut st.choice, i, "");
                        theme::confidence_badge(ui, c.score);
                        ui.label(weak(ui, format!("#{}", c.issue_id)));
                        ui.add(egui::Label::new(&c.subject).truncate())
                            .on_hover_text(format!("{}\n{} · {}\n{}", c.subject, c.project, c.status, c.reason));
                    });
                }
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    let chosen = m.candidates.get(st.choice).filter(|c| c.score >= 0.25).map(|c| c.issue_id);
                    ui.add_enabled_ui(chosen.is_some() && !st.busy, |ui| {
                        if theme::primary_button(ui, format!("{}  Usar seleccionado", icon::CHECK)).clicked()
                            && let Some(id) = chosen
                        {
                            action = Some(Action::Use(id));
                        }
                    });
                    if ui.button(format!("{}  Crear issue en destino", icon::FILE_PLUS)).clicked() {
                        action = Some(Action::Create);
                    }
                });
                ui.horizontal(|ui| {
                    ui.add(TextEdit::singleline(&mut st.manual).hint_text("Nº de issue").desired_width(110.0));
                    let manual = st.manual.trim().trim_start_matches('#').parse::<u32>().ok();
                    ui.add_enabled_ui(manual.is_some() && !st.busy, |ui| {
                        if ui.button(format!("{}  Enlazar", icon::LINK)).clicked() {
                            action = manual.map(Action::Manual);
                        }
                    });
                    if st.busy {
                        ui.spinner();
                    }
                });
            });
        }
    }
    issue_widgets::apply_resolved(app, &src, &dst, resolved);

    match action {
        None | Some(Action::Reload) => {}
        Some(Action::Change) => load(app, &src, issue, true),
        Some(Action::CancelChange) => load(app, &src, issue, false),
        Some(Action::Use(id)) | Some(Action::Manual(id)) => {
            let found = match &app.explorer.compare.data {
                Loadable::Ready(m) => m.pool.iter().find(|i| i.id == id).cloned(),
                _ => None,
            };
            match found {
                Some(found) => link(app, &found, LinkOrigin::Confirmed),
                None => {
                    let st = &mut app.explorer.compare;
                    st.busy = true;
                    let seq = st.seq;
                    app.worker.spawn(move || Msg::ExplorerLinkIssue {
                        seq,
                        result: dst_client.issue(id).map_err(|e| e.to_string()),
                    });
                }
            }
        }
        Some(Action::ConfirmAuto) => {
            let linked = match &app.explorer.compare.data {
                Loadable::Ready(m) => m.linked.as_ref().map(|l| l.0.clone()),
                _ => None,
            };
            if let Some(d) = linked {
                link(app, &d, LinkOrigin::Confirmed);
            }
        }
        Some(Action::Create) => {
            let Loadable::Ready(m) = &app.explorer.compare.data else { return };
            let hint = m.candidates.first().filter(|c| c.score >= 0.4).map(|c| c.project_id);
            let src_issue = m.src.clone();
            let url = app.sessions.get(&src).map(|s| s.client.issue_url(src_issue.id)).unwrap_or_default();
            create_issue::open(app, &src, &dst, src_issue, url, hint);
        }
        Some(Action::Update) => {
            let Some(diff) = diff.filter(|d| !d.changes.is_empty()) else { return };
            let (subject, origin) = match &app.explorer.compare.data {
                Loadable::Ready(m) => (m.src.subject.clone(), m.linked.as_ref().map_or(LinkOrigin::Auto, |l| l.1)),
                _ => return,
            };
            let applied = Applied {
                src_issue: diff.src_id,
                src_subject: subject,
                origin,
                snapshot: diff.snapshot,
                auto_versions: diff.auto_versions,
            };
            app.explorer.compare.busy = true;
            let (dst_id, changes) = (diff.dst_id, diff.changes);
            // Solo se escribe en el destino; el origen se ha limitado a leerse.
            app.worker.spawn(move || Msg::ExplorerIssueUpdated {
                src,
                dst,
                applied,
                result: issue_sync::apply(&dst_client, dst_id, &changes)
                    .map(|(issue, ignored)| (issue, ignored.into_iter().map(String::from).collect())),
            });
        }
    }
}
