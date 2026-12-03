//! Diálogo para crear en el destino un issue a partir de uno de origen. Se abre desde
//! Sincronizar y desde el Explorador; al crearlo, el issue queda enlazado con el de origen.

use egui::{Align, Layout, RichText, TextEdit, Ui, vec2};

use rdmnsync_core::dates;
use rdmnsync_core::issue_sync;
use rdmnsync_core::matching;
use rdmnsync_core::redmine::{CustomFieldInput, CustomFieldValue, Issue, NewIssue, Priority, Tracker};
use rdmnsync_core::store::{LinkOrigin, ProjectLink};

use crate::app::{App, Loadable, Msg, ToastKind, weak};
use crate::theme::{self, icon};
use crate::ui::{explorer_compare, issue_widgets, sync_view};

pub struct CreateDialog {
    src_inst: String,
    dst_inst: String,
    src: Issue,
    src_url: String,
    project: Option<u32>,
    trackers: Loadable<Vec<Tracker>>,
    tracker: Option<u32>,
    priorities: Vec<Priority>,
    priority: Option<u32>,
    subject: String,
    description: String,
    start_date: String,
    due_date: String,
    estimated: String,
    done_ratio: u32,
    /// Tarea padre de destino, si la de origen ya está enlazada: (id, asunto).
    dst_parent: Option<(u32, String)>,
    use_parent: bool,
    assign_to_me: bool,
    add_reference: bool,
    fields: Loadable<Vec<(CustomFieldValue, String)>>,
    submitting: bool,
    error: Option<String>,
}

/// Abre el diálogo con los datos de `src`. El proyecto de destino sale del mapeo guardado, de
/// `hint_project` (p. ej. el del mejor candidato) o del proyecto de nombre más parecido.
pub fn open(app: &mut App, src_inst: &str, dst_inst: &str, src: Issue, src_url: String, hint_project: Option<u32>) {
    let mappings = app.store.pair(src_inst, dst_inst);
    let dst_projects = app.sessions.get(dst_inst).map(|s| s.projects.clone()).unwrap_or_default();
    let project = mappings
        .projects
        .get(&src.project.id)
        .map(|l| l.dst_id)
        .or(hint_project)
        .or_else(|| {
            let names: Vec<String> = dst_projects.iter().map(|p| p.name.clone()).collect();
            matching::suggest_name(&src.project.name, &names).filter(|(_, s)| *s >= 0.5).map(|(i, _)| dst_projects[i].id)
        })
        .filter(|id| dst_projects.iter().any(|p| p.id == *id));
    let dst_parent = src.parent_id().and_then(|id| mappings.issues.get(&id)).map(|l| (l.dst_id, l.dst_subject.clone()));
    app.create_issue = Some(CreateDialog {
        src_inst: src_inst.to_string(),
        dst_inst: dst_inst.to_string(),
        project,
        trackers: Loadable::Idle,
        tracker: None,
        priorities: vec![],
        priority: None,
        subject: src.subject.clone(),
        description: src.description_text().to_string(),
        start_date: src.start_date.clone().unwrap_or_default(),
        due_date: src.due_date.clone().unwrap_or_default(),
        estimated: src.estimated_hours.map(|h| h.to_string()).unwrap_or_default(),
        done_ratio: src.done_ratio.unwrap_or(0.0) as u32,
        dst_parent,
        use_parent: true,
        assign_to_me: true,
        add_reference: true,
        fields: Loadable::Idle,
        submitting: false,
        error: None,
        src,
        src_url,
    });
}

pub fn on_meta(app: &mut App, project: u32, result: Result<(Vec<Tracker>, Vec<Priority>), String>) {
    let Some(dlg) = app.create_issue.as_mut() else { return };
    if dlg.project != Some(project) {
        return;
    }
    let mappings = app.store.pair(&dlg.src_inst, &dlg.dst_inst);
    match result {
        Ok((trackers, priorities)) => {
            let tnames: Vec<String> = trackers.iter().map(|t| t.name.clone()).collect();
            let wanted = mappings.trackers.get(&dlg.src.tracker.name).cloned();
            dlg.tracker = wanted
                .and_then(|w| trackers.iter().find(|t| t.name == w))
                .or_else(|| matching::suggest_name(&dlg.src.tracker.name, &tnames).map(|(i, _)| &trackers[i]))
                .or(trackers.first())
                .map(|t| t.id);
            let pnames: Vec<String> = priorities.iter().map(|p| p.name.clone()).collect();
            let wanted = mappings.priorities.get(&dlg.src.priority.name).cloned();
            dlg.priority = wanted
                .and_then(|w| priorities.iter().find(|p| p.name == w))
                .or_else(|| {
                    matching::suggest_name(&dlg.src.priority.name, &pnames)
                        .filter(|(_, s)| *s >= 0.6)
                        .map(|(i, _)| &priorities[i])
                })
                .or_else(|| priorities.iter().find(|p| p.is_default))
                .map(|p| p.id);
            dlg.trackers = Loadable::Ready(trackers);
            dlg.priorities = priorities;
            dlg.fields = Loadable::Idle;
        }
        Err(e) => dlg.trackers = Loadable::Failed(e),
    }
}

pub fn on_custom_fields(app: &mut App, project: u32, tracker: u32, result: Result<Vec<CustomFieldValue>, String>) {
    let Some(dlg) = app.create_issue.as_mut() else { return };
    if dlg.project != Some(project) || dlg.tracker != Some(tracker) {
        return;
    }
    dlg.fields = match result {
        Ok(fields) => Loadable::Ready(
            fields
                .into_iter()
                .map(|f| {
                    let value = dlg
                        .src
                        .custom_fields
                        .iter()
                        .find(|s| matching::same_name(&s.name, &f.name))
                        .map(|s| s.value_text())
                        .unwrap_or_default();
                    (f, value)
                })
                .collect(),
        ),
        Err(e) => Loadable::Failed(e),
    };
}

pub fn on_created(app: &mut App, src_issue: u32, result: Result<(Issue, Option<String>), String>) {
    let (issue, warning) = match result {
        Ok(r) => r,
        Err(e) => {
            if let Some(dlg) = app.create_issue.as_mut() {
                dlg.submitting = false;
                dlg.error = Some(e);
            }
            return;
        }
    };
    let Some(dlg) = app.create_issue.take() else { return };
    let (s, d) = (dlg.src_inst.clone(), dlg.dst_inst.clone());
    let tracker = match &dlg.trackers {
        Loadable::Ready(t) => t.iter().find(|t| Some(t.id) == dlg.tracker).map(|t| t.name.clone()),
        _ => None,
    };
    let priority = dlg.priorities.iter().find(|p| Some(p.id) == dlg.priority).map(|p| p.name.clone());
    let pair = app.store.pair_mut(&s, &d);
    if let Some(t) = tracker {
        pair.trackers.insert(dlg.src.tracker.name.clone(), t);
    }
    if let Some(p) = priority {
        pair.priorities.insert(dlg.src.priority.name.clone(), p);
    }
    pair.projects.entry(dlg.src.project.id).or_insert(ProjectLink {
        src_name: dlg.src.project.name.clone(),
        dst_id: issue.project.id,
        dst_name: issue.project.name.clone(),
    });
    issue_widgets::store_link(app, &s, &d, src_issue, &dlg.src.subject, &issue, LinkOrigin::Created);
    app.save();
    sync_view::adopt_link(app, &s, &d, src_issue, &issue, LinkOrigin::Created);
    explorer_compare::adopt_link(app, &s, &d, src_issue, &issue, LinkOrigin::Created);
    match warning {
        Some(w) => app.toast(ToastKind::Warning, format!("Issue #{} creado en el destino. {w}", issue.id)),
        None => app.toast(ToastKind::Success, format!("Issue #{} creado en el destino", issue.id)),
    }
}

pub fn show(app: &mut App, ui: &mut Ui) {
    let p = theme::palette(ui);
    let Some(dst) = app.create_issue.as_ref().map(|d| d.dst_inst.clone()) else { return };
    let Some(session) = app.sessions.get(&dst) else {
        app.create_issue = None;
        return;
    };
    let client = session.client.clone();
    let user_id = session.user.id;
    let projects = session.projects.clone();
    let dst_name = app.store.instance_name(&dst);
    let Some(dlg) = app.create_issue.as_mut() else { return };

    // Carga perezosa de tipos/prioridades y de campos personalizados.
    if let Some(project) = dlg.project {
        if matches!(dlg.trackers, Loadable::Idle) {
            dlg.trackers = Loadable::Loading;
            let c = client.clone();
            app.worker.spawn(move || Msg::CreateMeta {
                project,
                result: (|| Ok((c.project_trackers(project)?, c.priorities()?)))()
                    .map_err(|e: rdmnsync_core::redmine::ApiError| e.to_string()),
            });
        }
        if let (Some(tracker), Loadable::Idle) = (dlg.tracker, &dlg.fields) {
            dlg.fields = Loadable::Loading;
            let c = client.clone();
            app.worker.spawn(move || Msg::CustomFields {
                project,
                tracker,
                result: c.sample_custom_fields(project, tracker).map_err(|e| e.to_string()),
            });
        }
    }

    let mut close = false;
    let mut submit = false;
    let modal = egui::Modal::new(egui::Id::unique("create_issue")).show(ui.ctx(), |ui| {
        ui.set_width(640.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new(icon::FILE_PLUS).size(22.0).color(p.accent));
            ui.label(RichText::new(format!("Crear issue en {dst_name}")).size(19.0).family(theme::semibold()));
        });
        ui.label(weak(ui, format!("A partir de #{} · {}", dlg.src.id, dlg.src.project.name)));
        ui.add_space(8.0);
        egui::ScrollArea::vertical().max_height(520.0).show(ui, |ui| {
            egui::Grid::new("create_grid").num_columns(2).spacing(vec2(12.0, 10.0)).show(ui, |ui| {
                ui.label("Proyecto");
                let before = dlg.project;
                egui::ComboBox::from_id_salt("cr_project")
                    .selected_text(
                        dlg.project
                            .and_then(|id| projects.iter().find(|p| p.id == id))
                            .map(|p| p.name.clone())
                            .unwrap_or_else(|| "Elegir proyecto…".into()),
                    )
                    .width(420.0)
                    .show_ui(ui, |ui| {
                        for pr in &projects {
                            ui.selectable_value(&mut dlg.project, Some(pr.id), &pr.name);
                        }
                    });
                if dlg.project != before {
                    dlg.trackers = Loadable::Idle;
                    dlg.fields = Loadable::Idle;
                    dlg.tracker = None;
                }
                ui.end_row();

                ui.label("Tipo");
                match &dlg.trackers {
                    Loadable::Ready(trackers) => {
                        ui.horizontal(|ui| {
                            let before = dlg.tracker;
                            egui::ComboBox::from_id_salt("cr_tracker")
                                .selected_text(
                                    trackers
                                        .iter()
                                        .find(|t| Some(t.id) == dlg.tracker)
                                        .map(|t| t.name.clone())
                                        .unwrap_or_default(),
                                )
                                .width(220.0)
                                .show_ui(ui, |ui| {
                                    for t in trackers {
                                        ui.selectable_value(&mut dlg.tracker, Some(t.id), &t.name);
                                    }
                                });
                            if dlg.tracker != before {
                                dlg.fields = Loadable::Idle;
                            }
                            ui.label(weak(ui, format!("origen: {}", dlg.src.tracker.name)));
                        });
                    }
                    Loadable::Failed(e) => {
                        ui.label(RichText::new(e).color(p.danger));
                    }
                    _ if dlg.project.is_none() => {
                        ui.label(weak(ui, "Elige primero un proyecto"));
                    }
                    _ => {
                        ui.spinner();
                    }
                }
                ui.end_row();

                ui.label("Asunto");
                ui.add(TextEdit::singleline(&mut dlg.subject).desired_width(460.0));
                ui.end_row();

                ui.label("Descripción");
                ui.add(TextEdit::multiline(&mut dlg.description).desired_rows(5).desired_width(460.0));
                ui.end_row();

                ui.label("Prioridad");
                ui.horizontal(|ui| {
                    egui::ComboBox::from_id_salt("cr_priority")
                        .selected_text(
                            dlg.priorities
                                .iter()
                                .find(|p| Some(p.id) == dlg.priority)
                                .map(|p| p.name.clone())
                                .unwrap_or_else(|| "Por defecto".into()),
                        )
                        .width(180.0)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut dlg.priority, None, "Por defecto");
                            for pr in &dlg.priorities {
                                ui.selectable_value(&mut dlg.priority, Some(pr.id), &pr.name);
                            }
                        });
                    ui.label(weak(ui, format!("origen: {}", dlg.src.priority.name)));
                });
                ui.end_row();

                ui.label("Fechas");
                ui.horizontal(|ui| {
                    ui.add(TextEdit::singleline(&mut dlg.start_date).hint_text("inicio AAAA-MM-DD").desired_width(150.0));
                    ui.label("→");
                    ui.add(TextEdit::singleline(&mut dlg.due_date).hint_text("fin AAAA-MM-DD").desired_width(150.0));
                });
                ui.end_row();

                ui.label("Estimación");
                ui.horizontal(|ui| {
                    ui.add(TextEdit::singleline(&mut dlg.estimated).hint_text("horas").desired_width(70.0));
                    ui.label(weak(ui, "Realizado"));
                    ui.add(egui::Slider::new(&mut dlg.done_ratio, 0..=100).step_by(10.0).suffix(" %"));
                });
                ui.end_row();

                if let Some(src_parent) = dlg.src.parent_id() {
                    ui.label("Tarea padre");
                    ui.horizontal_wrapped(|ui| match &dlg.dst_parent {
                        Some((id, subject)) => {
                            theme::checkbox(ui, &mut dlg.use_parent, format!("#{id} · {subject}"));
                            ui.label(weak(ui, format!("origen: #{src_parent}")));
                        }
                        None => {
                            ui.label(weak(
                                ui,
                                format!("#{src_parent} del origen no está enlazada en el destino: se creará sin tarea padre"),
                            ));
                        }
                    });
                    ui.end_row();
                }

                if let Loadable::Ready(fields) = &mut dlg.fields {
                    for (f, value) in fields.iter_mut() {
                        ui.label(&f.name);
                        ui.add(
                            TextEdit::singleline(value)
                                .desired_width(300.0)
                                .hint_text(if f.multiple { "valores separados por comas" } else { "" }),
                        );
                        ui.end_row();
                    }
                }
                if dlg.fields.is_loading() {
                    ui.label("");
                    ui.label(weak(ui, "Buscando campos personalizados del proyecto…"));
                    ui.end_row();
                }

                ui.label("");
                ui.vertical(|ui| {
                    theme::checkbox(ui, &mut dlg.assign_to_me, "Asignármelo");
                    theme::checkbox(ui, &mut dlg.add_reference, "Añadir enlace al issue de origen en la descripción")
                        .on_hover_text("Permite reconocer el emparejamiento automáticamente en el futuro.");
                });
                ui.end_row();
            });
        });
        if let Some(e) = &dlg.error {
            ui.add_space(6.0);
            theme::callout(ui, icon::WARNING_OCTAGON, p.danger, e.clone());
        }
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let ready =
                    dlg.project.is_some() && dlg.tracker.is_some() && !dlg.subject.trim().is_empty() && !dlg.submitting;
                ui.add_enabled_ui(ready, |ui| {
                    if theme::primary_button(ui, format!("{}  Crear issue", icon::CHECK)).clicked() {
                        submit = true;
                    }
                });
                if ui.button("Cancelar").clicked() {
                    close = true;
                }
                if dlg.submitting {
                    ui.spinner();
                }
            });
        });
    });
    if modal.should_close() && !dlg.submitting {
        close = true;
    }

    if submit {
        let mut description = dlg.description.trim().to_string();
        if dlg.add_reference {
            description = format!("{description}\n\n---\nOrigen: {}", dlg.src_url).trim().to_string();
        }
        let custom_fields = match &dlg.fields {
            Loadable::Ready(fields) => fields
                .iter()
                .filter(|(_, v)| !v.trim().is_empty())
                .map(|(f, v)| CustomFieldInput {
                    id: f.id,
                    value: if f.multiple {
                        serde_json::Value::Array(
                            v.split(',').map(|s| serde_json::Value::String(s.trim().to_string())).collect(),
                        )
                    } else {
                        serde_json::Value::String(v.trim().to_string())
                    },
                })
                .collect(),
            _ => vec![],
        };
        let new = NewIssue {
            project_id: dlg.project.unwrap_or_default(),
            tracker_id: dlg.tracker.unwrap_or_default(),
            subject: dlg.subject.trim().to_string(),
            description,
            status_id: None,
            priority_id: dlg.priority,
            assigned_to_id: dlg.assign_to_me.then_some(user_id),
            start_date: dates::parse(&dlg.start_date).map(dates::iso),
            due_date: dates::parse(&dlg.due_date).map(dates::iso),
            estimated_hours: dlg.estimated.trim().replace(',', ".").parse().ok(),
            done_ratio: (dlg.done_ratio > 0).then_some(dlg.done_ratio),
            parent_issue_id: dlg.dst_parent.as_ref().filter(|_| dlg.use_parent).map(|p| p.0),
            custom_fields,
        };
        dlg.submitting = true;
        dlg.error = None;
        let src_issue = dlg.src.id;
        app.worker.spawn(move || Msg::IssueCreated {
            src_issue,
            result: issue_sync::create(&client, &new),
        });
    } else if close {
        app.create_issue = None;
    }
}
