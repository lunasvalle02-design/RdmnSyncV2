//! Piezas compartidas por Sincronizar y el Explorador para enlazar e igualar issues de destino.

use std::collections::{BTreeMap, HashMap};

use egui::{RichText, Ui, vec2};

use rdmnsync_core::issue_sync::{self, Change, DiffCtx, Field, IssueDiff, Pending};
use rdmnsync_core::matching;
use rdmnsync_core::redmine::{Issue, Version};
use rdmnsync_core::store::{IssueLink, LinkOrigin, VersionLink};

use crate::app::{App, Loadable, weak};
use crate::theme::{self, icon};

/// Elecciones en curso para estados y versiones de origen sin equivalente en el destino.
#[derive(Default)]
pub struct PendingChoices {
    status: BTreeMap<String, Option<String>>,
    version: BTreeMap<u32, Option<(u32, String)>>,
}

/// Lo que impide calcular algún campo, sin repeticiones.
#[derive(Default)]
pub struct PendingSummary {
    pub statuses: Vec<String>,
    /// (versión de origen, nombre, proyecto de destino)
    pub versions: Vec<(u32, String, u32)>,
    pub notes: Vec<String>,
    pub loading: bool,
}

impl PendingSummary {
    pub fn of<'a>(diffs: impl IntoIterator<Item = &'a IssueDiff>) -> Self {
        let mut s = Self::default();
        for pend in diffs.into_iter().flat_map(|d| &d.pending) {
            match pend {
                Pending::Status(n) if !s.statuses.contains(n) => s.statuses.push(n.clone()),
                Pending::Version { src_id, src_name, dst_project } if !s.versions.iter().any(|v| v.0 == *src_id) => {
                    s.versions.push((*src_id, src_name.clone(), *dst_project))
                }
                Pending::VersionsLoading(_) => s.loading = true,
                Pending::Note(n) if !s.notes.contains(n) => s.notes.push(n.clone()),
                _ => {}
            }
        }
        s
    }

    /// Hay estados o versiones que el usuario debe emparejar.
    pub fn needs_user(&self) -> bool {
        !self.statuses.is_empty() || !self.versions.is_empty()
    }
}

/// Mapeos confirmados en [`pending_grid`], para guardarlos con [`apply_resolved`].
#[derive(Default)]
pub struct Resolved {
    statuses: Vec<(String, String)>,
    /// (versión de origen, nombre, versión de destino, nombre, proyecto de destino)
    versions: Vec<(u32, String, u32, String, u32)>,
}

/// Versiones de destino ya cargadas, por proyecto.
fn dst_versions(app: &App, dst: &str) -> HashMap<u32, Vec<Version>> {
    app.versions
        .iter()
        .filter(|((inst, _), _)| inst == dst)
        .filter_map(|((_, p), v)| match v {
            Loadable::Ready(list) => Some((*p, list.clone())),
            _ => None,
        })
        .collect()
}

/// Diferencias entre cada pareja (issue de origen, issue de destino) según los campos elegidos en
/// Ajustes y los mapeos de la pareja de instancias.
pub fn diffs<'a>(
    app: &App,
    src: &str,
    dst: &str,
    pairs: impl IntoIterator<Item = (&'a Issue, &'a Issue)>,
) -> Vec<IssueDiff> {
    let Some(session) = app.sessions.get(dst) else { return vec![] };
    let pair = app.store.pair(src, dst);
    let versions = dst_versions(app, dst);
    let ctx = DiffCtx {
        pair: &pair,
        fields: &app.store.settings.issue_fields,
        respect_dst_changes: app.store.settings.respect_dst_changes,
        dst_statuses: &session.statuses,
        dst_priorities: &session.priorities,
        dst_versions: &versions,
    };
    pairs
        .into_iter()
        .map(|(s, d)| {
            // Los valores recordados solo valen para el issue de destino con el que se igualaron.
            let snapshot = pair.issues.get(&s.id).filter(|l| l.dst_id == d.id).map(|l| &l.synced);
            issue_sync::diff(s, d, snapshot, &ctx)
        })
        .collect()
}

/// Pide en segundo plano las versiones de destino que necesitan las diferencias.
pub fn request_versions(app: &mut App, dst: &str, diffs: &[IssueDiff]) {
    for p in diffs.iter().flat_map(|d| &d.pending) {
        if let Pending::VersionsLoading(project) = p {
            app.request_versions(dst, *project);
        }
    }
}

/// Nombres de los campos que se comparan (configurables en Ajustes).
pub fn compared_fields(app: &App) -> Vec<&'static str> {
    Field::ALL.iter().filter(|f| f.enabled(&app.store.settings.issue_fields)).map(|f| f.label()).collect()
}

/// Opciones para la rejilla de pendientes: estados y versiones del destino.
pub fn grid_options(app: &App, dst: &str, summary: &PendingSummary) -> (Vec<String>, HashMap<u32, Vec<Version>>) {
    let statuses =
        app.sessions.get(dst).map(|s| s.statuses.iter().map(|x| x.name.clone()).collect()).unwrap_or_default();
    let versions = summary.versions.iter().map(|v| (v.2, app.versions_of(dst, v.2).to_vec())).collect();
    (statuses, versions)
}

/// Rejilla para emparejar estados y versiones de origen sin equivalente en el destino.
pub fn pending_grid(
    ui: &mut Ui,
    salt: &str,
    summary: &PendingSummary,
    choices: &mut PendingChoices,
    dst_statuses: &[String],
    version_options: &HashMap<u32, Vec<Version>>,
) -> Resolved {
    let p = theme::palette(ui);
    let mut out = Resolved::default();
    if !summary.statuses.is_empty() {
        ui.add_space(6.0);
        ui.label(RichText::new("Estados sin equivalente en el destino").family(theme::semibold()));
        egui::Grid::new((salt, "status_map")).num_columns(4).spacing(vec2(12.0, 8.0)).show(ui, |ui| {
            for name in &summary.statuses {
                let choice = choices.status.entry(name.clone()).or_insert_with(|| {
                    matching::suggest_name(name, dst_statuses)
                        .filter(|(_, s)| *s >= 0.5)
                        .map(|(i, _)| dst_statuses[i].clone())
                });
                ui.label(RichText::new(name).family(theme::semibold()));
                ui.label(RichText::new(icon::ARROW_RIGHT).color(p.text_weak));
                egui::ComboBox::from_id_salt((salt, "status_map", name.as_str()))
                    .selected_text(choice.clone().unwrap_or_else(|| "Elegir…".into()))
                    .width(200.0)
                    .show_ui(ui, |ui| {
                        for d in dst_statuses {
                            ui.selectable_value(choice, Some(d.clone()), d);
                        }
                    });
                ui.add_enabled_ui(choice.is_some(), |ui| {
                    if ui.button(format!("{}  Confirmar", icon::CHECK)).clicked()
                        && let Some(d) = choice.clone()
                    {
                        out.statuses.push((name.clone(), d));
                    }
                });
                ui.end_row();
            }
        });
    }
    if !summary.versions.is_empty() {
        ui.add_space(6.0);
        ui.label(RichText::new("Versiones sin equivalente en el destino").family(theme::semibold()));
        egui::Grid::new((salt, "version_map")).num_columns(4).spacing(vec2(12.0, 8.0)).show(ui, |ui| {
            for (src_id, src_name, project) in &summary.versions {
                let options = version_options.get(project).map(Vec::as_slice).unwrap_or_default();
                let choice = choices.version.entry(*src_id).or_default();
                ui.label(RichText::new(src_name).family(theme::semibold()));
                ui.label(RichText::new(icon::ARROW_RIGHT).color(p.text_weak));
                egui::ComboBox::from_id_salt((salt, "version_map", *src_id))
                    .selected_text(choice.as_ref().map(|c| c.1.clone()).unwrap_or_else(|| "Elegir…".into()))
                    .width(200.0)
                    .show_ui(ui, |ui| {
                        for v in options {
                            ui.selectable_value(choice, Some((v.id, v.name.clone())), &v.name);
                        }
                    });
                ui.add_enabled_ui(choice.is_some(), |ui| {
                    if ui.button(format!("{}  Confirmar", icon::CHECK)).clicked()
                        && let Some((did, dname)) = choice.clone()
                    {
                        out.versions.push((*src_id, src_name.clone(), did, dname, *project));
                    }
                });
                ui.end_row();
            }
        });
        ui.label(weak(ui, "Si la versión no existe todavía, créala en el destino y vuelve a analizar o comparar."));
    }
    if summary.loading {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(weak(ui, "Cargando versiones del destino…"));
        });
    }
    for n in &summary.notes {
        ui.label(RichText::new(format!("{}  {n}", icon::INFO)).color(p.text_weak));
    }
    out
}

/// Guarda en los mapeos de la pareja lo confirmado en [`pending_grid`].
pub fn apply_resolved(app: &mut App, src: &str, dst: &str, resolved: Resolved) {
    if resolved.statuses.is_empty() && resolved.versions.is_empty() {
        return;
    }
    let dst_names: HashMap<u32, String> = app
        .sessions
        .get(dst)
        .map(|s| s.projects.iter().map(|p| (p.id, p.name.clone())).collect())
        .unwrap_or_default();
    let pair = app.store.pair_mut(src, dst);
    for (s, d) in resolved.statuses {
        pair.set_status(&s, &d);
    }
    for (sid, sname, did, dname, project) in resolved.versions {
        pair.versions.insert(
            sid,
            VersionLink {
                src_name: sname,
                src_project: String::new(),
                dst_id: did,
                dst_name: dname,
                dst_project: dst_names.get(&project).cloned().unwrap_or_default(),
            },
        );
    }
    app.save();
}

/// Cambios de un issue como píldoras «campo: antes → después».
pub fn change_chips(ui: &mut Ui, changes: &[Change], indent: f32) {
    let p = theme::palette(ui);
    ui.horizontal_wrapped(|ui| {
        ui.add_space(indent);
        for c in changes {
            egui::Frame::new().fill(p.control).corner_radius(8).inner_margin(egui::Margin::symmetric(8, 3)).show(
                ui,
                |ui| {
                    ui.horizontal(|ui| {
                        ui.label(weak(ui, format!("{}:", c.field.label())).size(12.5));
                        ui.label(RichText::new(theme::clip(&c.from, 40)).size(12.5).strikethrough().color(p.text_weak))
                            .on_hover_text(&c.from);
                        ui.label(RichText::new(icon::ARROW_RIGHT).size(12.0).color(p.text_weak));
                        ui.label(RichText::new(theme::clip(&c.to, 40)).size(12.5).color(p.accent)).on_hover_text(&c.to);
                    });
                },
            );
        }
    });
}

/// Guarda (o sustituye) el enlace entre un issue de origen y uno de destino. No persiste en disco.
pub fn store_link(app: &mut App, src: &str, dst: &str, src_issue: u32, src_subject: &str, issue: &Issue, origin: LinkOrigin) {
    app.store.pair_mut(src, dst).issues.insert(
        src_issue,
        IssueLink {
            src_subject: src_subject.to_string(),
            dst_id: issue.id,
            dst_subject: issue.subject.clone(),
            dst_project_id: issue.project.id,
            origin,
            synced: Default::default(),
        },
    );
}

/// Resultado de igualar un issue de destino.
pub struct Applied {
    pub src_issue: u32,
    pub src_subject: String,
    pub origin: LinkOrigin,
    pub snapshot: BTreeMap<String, String>,
    pub auto_versions: Vec<(u32, String, u32, String)>,
}

/// Recuerda un igualado aplicado: el enlace (si no existía), los valores sincronizados y las
/// versiones emparejadas por nombre. Devuelve un aviso si Redmine ignoró algún campo. No persiste
/// en disco.
pub fn remember_update(app: &mut App, src: &str, dst: &str, a: Applied, issue: &Issue, ignored: &[String]) -> Option<String> {
    let Applied { src_issue, src_subject, origin, mut snapshot, auto_versions } = a;
    let warning = (!ignored.is_empty()).then(|| {
        // Lo no aplicado no se recuerda como sincronizado, para volver a intentarlo.
        snapshot.retain(|k, _| !Field::ALL.iter().any(|f| f.key() == k && ignored.iter().any(|l| l == f.label())));
        format!(
            "Redmine no aplicó en #{}: {} (flujo de trabajo, permisos o ajustes del destino)",
            issue.id,
            ignored.join(", ")
        )
    });
    let pair = app.store.pair_mut(src, dst);
    let link = pair.issues.entry(src_issue).or_insert_with(|| IssueLink {
        src_subject: src_subject.clone(),
        dst_id: issue.id,
        dst_subject: issue.subject.clone(),
        dst_project_id: issue.project.id,
        origin,
        synced: BTreeMap::new(),
    });
    // Un enlace guardado a otro issue (p. ej. uno borrado) se sustituye por el que se ha igualado.
    if link.dst_id != issue.id {
        *link = IssueLink {
            src_subject,
            dst_id: issue.id,
            dst_subject: issue.subject.clone(),
            dst_project_id: issue.project.id,
            origin,
            synced: BTreeMap::new(),
        };
    }
    link.synced.extend(snapshot);
    for (sid, sname, did, dname) in auto_versions {
        pair.versions.entry(sid).or_insert(VersionLink {
            src_name: sname,
            src_project: String::new(),
            dst_id: did,
            dst_name: dname,
            dst_project: issue.project.name.clone(),
        });
    }
    warning
}
