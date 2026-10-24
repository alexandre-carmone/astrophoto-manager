//! The projects tab: what you are imaging, and how much of it you have.
//!
//! A project is one target shot through one optical train — the frames that
//! integrate together. The same object through a different scope or camera is a
//! different data set, so it is a different project, and the list groups them
//! under their target so "what do I still need on M 31" stays one glance.
//!
//! This is the planning view, so the per-filter breakdown is the point, not
//! decoration; and a project's page also says which masters fit its lights,
//! which is what you need before calibrating the next night.

use leptos::prelude::*;
use serde_json::{Value, json};

use crate::api;
use crate::components::common::{Field, Integration, Load, bump_revision, fetch_into, use_nav};
use crate::components::masters::{MasterSuggestions, SuggestScope};

#[component]
pub fn ProjectsTab() -> impl IntoView {
    let nav = use_nav();
    view! {
        <div class="h-full overflow-y-auto">
            {move || match nav.project.get() {
                Some(id) => view! { <ProjectDetail id=id /> }.into_any(),
                None => view! { <ProjectList /> }.into_any(),
            }}
        </div>
    }
}

/// Total kept exposure per filter, largest first.
pub fn by_filter(rows: &[Value]) -> Vec<(String, f64)> {
    let mut out: Vec<(String, f64)> = Vec::new();
    for r in rows {
        let name = api::opt_s(r, "filter_name").unwrap_or_else(|| "—".into());
        let secs = api::f(r, "kept_exposure_s").unwrap_or(0.0);
        match out.iter_mut().find(|(n, _)| *n == name) {
            Some((_, total)) => *total += secs,
            None => out.push((name, secs)),
        }
    }
    out.sort_by(|a, b| b.1.total_cmp(&a.1));
    out
}

// ── The list ─────────────────────────────────────────────────────────────────

#[component]
fn ProjectList() -> impl IntoView {
    let projects = RwSignal::new(Load::<Vec<Value>>::Idle);
    let integration = RwSignal::new(Load::<Vec<Value>>::Idle);
    let revision = use_context::<RwSignal<u32>>().unwrap_or_else(|| RwSignal::new(0));

    Effect::new(move |_| {
        revision.get();
        fetch_into(projects, "/api/projects".to_string());
        fetch_into(integration, "/api/stats/integration".to_string());
    });

    view! {
        <div class="max-w-[1100px] mx-auto p-sp-5 space-y-sp-5">
            <div>
                <h2 class="section-title">"Projects"</h2>
                <p class="mt-sp-1 text-xs text-text-faint">
                    "A project is a target through one optical train. It is made for you the first \
                     time a light of that target arrives through that train; name it, and see how \
                     much you have per filter."
                </p>
            </div>

            {move || match projects.get() {
                Load::Ready(list) if list.is_empty() => view! {
                    <div class="panel p-sp-6 text-center text-sm text-text-faint">
                        "No projects yet — add calibrated lights to a session, and identify their \
                         target if the header did not name it."
                    </div>
                }.into_any(),
                Load::Ready(list) => {
                    // Grouped by target, in the order the server sorted them.
                    let mut groups: Vec<(i64, String, Vec<Value>)> = Vec::new();
                    for p in list {
                        let target = api::i(&p, "target_id").unwrap_or(0);
                        match groups.iter_mut().find(|(t, _, _)| *t == target) {
                            Some((_, _, items)) => items.push(p),
                            None => groups.push((target, api::s(&p, "target_name"), vec![p])),
                        }
                    }
                    view! {
                        <div class="space-y-sp-5">
                            {groups.into_iter().map(|(_, name, items)| {
                                let frames: i64 = items.iter().filter_map(|p| api::i(p, "frame_count")).sum();
                                let secs: f64 = items.iter().filter_map(|p| api::f(p, "kept_exposure_s")).sum();
                                let mosaic = items.iter().any(|p| api::b(p, "is_mosaic"));
                                view! {
                                    <section class="space-y-sp-2">
                                        <div class="flex items-baseline gap-sp-3">
                                            <span class="text-lg text-text">{name}</span>
                                            {mosaic.then(|| view! { <span class="badge text-accent">"mosaic"</span> })}
                                            <span class="ml-auto"><Integration frames=frames seconds=secs /></span>
                                        </div>
                                        <div class="grid gap-sp-3"
                                             style="grid-template-columns: repeat(auto-fill, minmax(320px, 1fr))">
                                            {items.into_iter().map(|p| view! {
                                                <ProjectCard project=p integration=integration />
                                            }).collect_view()}
                                        </div>
                                    </section>
                                }
                            }).collect_view()}
                        </div>
                    }.into_any()
                }
                Load::Failed(e) => view! { <div class="text-sm text-state-err">{e}</div> }.into_any(),
                _ => view! { <div class="text-sm text-text-faint">"Loading…"</div> }.into_any(),
            }}
        </div>
    }
}

#[component]
fn ProjectCard(project: Value, integration: RwSignal<Load<Vec<Value>>>) -> impl IntoView {
    let nav = use_nav();
    let id = api::i(&project, "id").unwrap_or(0);
    let title = api::s(&project, "display_name");
    let train = api::s(&project, "train_name");
    let frames = api::i(&project, "frame_count").unwrap_or(0);
    let secs = api::f(&project, "kept_exposure_s").unwrap_or(0.0);
    let sessions = api::i(&project, "session_count").unwrap_or(0);
    let last = api::opt_s(&project, "last_obs_utc").map(|d| api::date_of(&d));

    view! {
        <button class="panel p-sp-3 text-left w-full hover:border-border-accent transition-colors duration-fast"
                on:click=move |_| nav.open_project(id)>
            <div class="text-md text-text truncate">{title}</div>
            <div class="text-xs text-text-faint truncate">{train}</div>
            <div class="mt-sp-2"><Integration frames=frames seconds=secs /></div>
            <div class="mt-sp-2">
                {move || {
                    let rows: Vec<Value> = integration.get().ready()
                        .map(|all| all.iter()
                            .filter(|r| api::i(r, "project_id") == Some(id))
                            .cloned().collect())
                        .unwrap_or_default();
                    view! { <FilterBars rows=rows /> }
                }}
            </div>
            <div class="mt-sp-2 text-xs text-text-faint">
                {sessions}" session"{if sessions == 1 { "" } else { "s" }}
                {last.map(|d| format!(" · last {d}"))}
            </div>
        </button>
    }
}

/// Per-filter integration bars.
///
/// The bar widths are relative to the largest channel, which is what makes an
/// unbalanced LRGB or SHO set visible instantly.
#[component]
fn FilterBars(rows: Vec<Value>) -> impl IntoView {
    let totals = by_filter(&rows);
    let max = totals.iter().map(|(_, v)| *v).fold(0.0f64, f64::max).max(1.0);
    view! {
        <div class="space-y-sp-1">
            {totals.into_iter().map(|(name, secs)| {
                let pct = (secs / max * 100.0).clamp(2.0, 100.0);
                let color = api::filter_color(&name);
                view! {
                    <div class="flex items-center gap-sp-2">
                        <span class=format!("text-xs font-mono w-[42px] shrink-0 {color}")>{name}</span>
                        <div class="flex-1 h-[6px] bg-bg-input rounded-pill overflow-hidden">
                            <div class="h-full bg-accent-dim rounded-pill" style=format!("width: {pct:.1}%") />
                        </div>
                        <span class="text-xs font-mono text-text-muted w-[60px] text-right">
                            {api::format_duration(secs)}
                        </span>
                    </div>
                }
            }).collect_view()}
        </div>
    }
}

// ── One project ──────────────────────────────────────────────────────────────

#[component]
fn ProjectDetail(id: i64) -> impl IntoView {
    let nav = use_nav();
    let project = RwSignal::new(Load::<Value>::Idle);
    let revision = use_context::<RwSignal<u32>>().unwrap_or_else(|| RwSignal::new(0));
    Effect::new(move |_| {
        revision.get();
        fetch_into(project, format!("/api/projects/{id}"));
    });

    view! {
        <div class="max-w-[1000px] mx-auto p-sp-5 space-y-sp-4">
            <div class="flex items-center gap-sp-3">
                <button class="btn shrink-0" on:click=move |_| nav.project.set(None)>"← Projects"</button>
                <span class="text-md text-text truncate flex-1">
                    {move || project.get().ready().map(|p| api::s(p, "display_name")).unwrap_or_default()}
                </span>
            </div>

            {move || match project.get() {
                Load::Ready(p) => view! {
                    <>
                        <ProjectHeader id=id project=p.clone() />
                        <ProjectIntegration project=p.clone() />
                        <ProjectSessions project=p />
                        <section class="panel p-sp-4 space-y-sp-3">
                            <div>
                                <h2 class="section-title">"Masters that fit these lights"</h2>
                                <p class="mt-sp-1 text-xs text-text-faint">
                                    "From the shared library, ranked for each kind of light in the \
                                     project — what to calibrate the next night with, if nothing \
                                     about the camera settings changes."
                                </p>
                            </div>
                            <MasterSuggestions scope=SuggestScope::Project(id) />
                        </section>
                    </>
                }.into_any(),
                Load::Failed(e) => view! { <div class="text-sm text-state-err">{e}</div> }.into_any(),
                _ => view! { <div class="text-sm text-text-faint">"Loading…"</div> }.into_any(),
            }}
        </div>
    }
}

#[component]
fn ProjectHeader(id: i64, project: Value) -> impl IntoView {
    let name = RwSignal::new(api::opt_s(&project, "name").unwrap_or_default());
    let notes = RwSignal::new(api::opt_s(&project, "notes").unwrap_or_default());
    let saved = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let default_name = format!(
        "{} · {}",
        api::s(&project, "target_name"),
        api::s(&project, "train_name")
    );

    let save = move |_| {
        saved.set(false);
        error.set(None);
        let body = json!({ "name": name.get(), "notes": notes.get() });
        leptos::task::spawn_local(async move {
            match api::patch_json::<Value>(&format!("/api/projects/{id}"), &body).await {
                Ok(_) => {
                    saved.set(true);
                    bump_revision();
                }
                Err(e) => error.set(Some(e)),
            }
        });
    };

    let first = api::opt_s(&project, "first_obs_utc").map(|d| api::date_of(&d));
    let last = api::opt_s(&project, "last_obs_utc").map(|d| api::date_of(&d));

    view! {
        <section class="panel p-sp-4">
            <div class="grid gap-sp-5" style="grid-template-columns: 1fr 1fr">
                <div class="space-y-sp-3">
                    <h2 class="section-title">"About this project"</h2>
                    <div>
                        <label class="text-xs text-text-muted mb-sp-1 block">"Name"</label>
                        <input class="input" placeholder=default_name
                               prop:value=move || name.get()
                               on:input=move |ev| name.set(event_target_value(&ev)) />
                    </div>
                    <div>
                        <label class="text-xs text-text-muted mb-sp-1 block">"Notes"</label>
                        <textarea class="input min-h-[70px]"
                                  placeholder="framing, processing plans, what is still missing"
                                  prop:value=move || notes.get()
                                  on:input=move |ev| notes.set(event_target_value(&ev)) />
                    </div>
                    <div class="flex items-center gap-sp-2">
                        <button class="btn btn--primary" on:click=save>"Save"</button>
                        {move || saved.get().then(|| view! { <span class="text-xs text-state-ok">"Saved"</span> })}
                        {move || error.get().map(|e| view! { <span class="text-xs text-state-err">{e}</span> })}
                    </div>
                </div>
                <div class="space-y-sp-2">
                    <h2 class="section-title">"Read from the frames"</h2>
                    <Field label="Target" value=api::s(&project, "target_name") />
                    <Field label="Optical train" value=api::s(&project, "train_name") />
                    <Field label="Camera" value=api::s(&project, "camera_name") />
                    <Field label="Lights" value=api::i(&project, "frame_count").unwrap_or(0).to_string() />
                    <Field label="Kept" value=api::format_duration(api::f(&project, "kept_exposure_s").unwrap_or(0.0)) />
                    <Field label="Rejected" value=api::i(&project, "rejected_count").unwrap_or(0).to_string() />
                    <Field label="First night" value=first.unwrap_or_default() />
                    <Field label="Last night" value=last.unwrap_or_default() />
                </div>
            </div>
        </section>
    }
}

/// Integration by filter, and by panel when the target is a mosaic.
#[component]
fn ProjectIntegration(project: Value) -> impl IntoView {
    let rows: Vec<Value> = project
        .get("integration")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let panels: Vec<Value> = project
        .get("panels")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mosaic = panels.len() > 1;

    view! {
        <section class="panel p-sp-4 space-y-sp-3">
            <h2 class="section-title">"Integration"</h2>
            {if rows.is_empty() {
                view! { <div class="text-sm text-text-faint">"No lights left in this project."</div> }.into_any()
            } else {
                view! { <FilterBars rows=rows.clone() /> }.into_any()
            }}
            {mosaic.then(|| view! {
                <div class="grid gap-sp-3" style="grid-template-columns: repeat(auto-fill, minmax(260px, 1fr))">
                    {panels.iter().map(|p| {
                        let panel_id = api::i(p, "id");
                        let index = api::i(p, "panel_index").unwrap_or(0);
                        let frames = api::i(p, "frame_count").unwrap_or(0);
                        let secs = api::f(p, "total_exposure_s").unwrap_or(0.0);
                        let per_filter: Vec<Value> = rows.iter()
                            .filter(|r| api::i(r, "panel_id") == panel_id)
                            .cloned().collect();
                        view! {
                            <div class="border border-border-base rounded-lg p-sp-3">
                                <div class="flex items-center justify-between mb-sp-2">
                                    <span class="text-sm text-text">"Panel "{index}</span>
                                    <Integration frames=frames seconds=secs />
                                </div>
                                <FilterBars rows=per_filter />
                            </div>
                        }
                    }).collect_view()}
                </div>
            })}
        </section>
    }
}

/// The nights that fed this project.
#[component]
fn ProjectSessions(project: Value) -> impl IntoView {
    let nav = use_nav();
    let sessions: Vec<Value> = project
        .get("sessions")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    view! {
        <section class="panel p-sp-4">
            <h2 class="section-title mb-sp-2">"Sessions"</h2>
            {if sessions.is_empty() {
                view! { <div class="text-sm text-text-faint">"None."</div> }.into_any()
            } else {
                view! {
                    <div class="space-y-[2px]">
                        {sessions.iter().map(|s| {
                            let id = api::i(s, "id").unwrap_or(0);
                            let title = crate::components::common::session_title(s);
                            let frames = api::i(s, "frame_count").unwrap_or(0);
                            let secs = api::f(s, "kept_exposure_s").unwrap_or(0.0);
                            view! {
                                <button class="w-full flex items-center gap-sp-3 py-sp-1 px-sp-2 rounded-md text-left hover:bg-bg-hover"
                                        on:click=move |_| nav.open_session(id)>
                                    <span class="text-sm text-text-dim truncate flex-1">{title}</span>
                                    <span class="text-xs font-mono text-text-faint">{frames}" lights"</span>
                                    <span class="text-xs font-mono text-text-muted w-[70px] text-right">
                                        {api::format_duration(secs)}
                                    </span>
                                </button>
                            }
                        }).collect_view()}
                    </div>
                }.into_any()
            }}
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integration_is_summed_per_filter_across_panels_largest_first() {
        let rows = vec![
            json!({ "filter_name": "Ha", "kept_exposure_s": 600.0 }),
            json!({ "filter_name": "OIII", "kept_exposure_s": 900.0 }),
            json!({ "filter_name": "Ha", "kept_exposure_s": 600.0 }),
            json!({ "kept_exposure_s": 60.0 }),
        ];
        assert_eq!(
            by_filter(&rows),
            vec![
                ("Ha".to_string(), 1200.0),
                ("OIII".to_string(), 900.0),
                ("—".to_string(), 60.0),
            ]
        );
    }
}
