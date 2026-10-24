//! The sessions tab: where calibrated lights come into the library.
//!
//! A session is one night's imaging. You create one — name, date and site all
//! optional, because at that point you may not have decided any of them — and
//! add its lights to it, already calibrated in Siril, PixInsight or N.I.N.A.
//! Whatever you add *is* the session: its date, its optical trains and its
//! projects are read back out of the files. Nothing is inferred about where a
//! frame belongs, because you already said.
//!
//! Only lights are kept. A folder of calibrated output usually holds more —
//! the raw darks, the masters, an integration — and each of those is skipped
//! with its reason, listed in the per-file results. Master bias and darks have
//! their own home in the Masters tab, shared by every session.
//!
//! Frames that disagree with the session are never refused, but the two ways of
//! disagreeing are answered differently. A frame from another night is imported
//! and reported afterwards: a session spanning a weekend is ordinary. A frame
//! from another optical train is held and asked about first, because the train
//! decides which project it counts towards.
//!
//! Progress arrives over SSE. Each event carries a complete snapshot rather than
//! a delta, so a client that misses events (or reconnects) resynchronises on the
//! next one without any catch-up protocol.

use leptos::prelude::*;
use serde_json::{Value, json};

use crate::api;
use crate::components::common::{
    Field, ImportResults, Load, ProgressPanel, QualityChips, bump_revision, fetch_into, follow_job,
    session_title, use_nav,
};
use crate::components::fields::SessionFields;
use crate::components::masters::{MasterSuggestions, SuggestScope};

/// The optional facts a user can assert about an import, overriding the headers.
///
/// Shared by the folder scan and the uploader so both behave identically. There
/// is no date here any more: the session supplies it.
#[derive(Clone, Copy)]
struct Overrides {
    target: RwSignal<String>,
    mosaic: RwSignal<bool>,
    panel: RwSignal<String>,
}

impl Overrides {
    fn new() -> Self {
        Overrides {
            target: RwSignal::new(String::new()),
            mosaic: RwSignal::new(false),
            panel: RwSignal::new(String::new()),
        }
    }

    fn panel_number(self) -> Option<i64> {
        self.panel.get().trim().parse().ok()
    }

    /// Only send fields the user actually filled in — an empty string would
    /// otherwise read as "force the target to nothing".
    fn to_json(self, session_id: i64) -> Value {
        let mut map = serde_json::Map::new();
        map.insert("session_id".into(), json!(session_id));
        let target = self.target.get();
        if !target.trim().is_empty() {
            map.insert("target".into(), json!(target.trim()));
        }
        if self.mosaic.get() {
            map.insert("mosaic".into(), json!(true));
        }
        if let Some(n) = self.panel_number() {
            map.insert("panel".into(), json!(n));
        }
        Value::Object(map)
    }

    fn to_query(self, session_id: i64) -> String {
        let mut parts: Vec<String> = vec![format!("session_id={session_id}")];
        let target = self.target.get();
        if !target.trim().is_empty() {
            parts.push(format!("target={}", api::encode(target.trim())));
        }
        if self.mosaic.get() {
            parts.push("mosaic=true".into());
        }
        if let Some(n) = self.panel_number() {
            parts.push(format!("panel={n}"));
        }
        format!("?{}", parts.join("&"))
    }
}

#[component]
pub fn SessionsTab() -> impl IntoView {
    let selected = use_nav().session;

    view! {
        <div class="h-full overflow-y-auto">
            {move || match selected.get() {
                Some(id) => view! { <SessionDetail id=id selected=selected /> }.into_any(),
                None => view! { <SessionList selected=selected /> }.into_any(),
            }}
        </div>
    }
}

// ── The list ─────────────────────────────────────────────────────────────────

#[component]
fn SessionList(selected: RwSignal<Option<i64>>) -> impl IntoView {
    let sessions = RwSignal::new(Load::<Vec<Value>>::Idle);
    let error = RwSignal::new(None::<String>);
    let revision = use_context::<RwSignal<u32>>().unwrap_or_else(|| RwSignal::new(0));

    Effect::new(move |_| {
        revision.get();
        fetch_into(sessions, "/api/sessions".to_string());
    });

    // An empty body is the normal case: you are making somewhere to put files,
    // not filling in a form about a night you have not had yet.
    let create = move |_| {
        error.set(None);
        leptos::task::spawn_local(async move {
            match api::post_json::<Value>("/api/sessions", &json!({})).await {
                Ok(v) => {
                    selected.set(api::i(&v, "id"));
                    bump_revision();
                }
                Err(e) => error.set(Some(e)),
            }
        });
    };

    view! {
        <div class="max-w-[1000px] mx-auto p-sp-5 space-y-sp-4">
            <div class="flex items-baseline gap-sp-3">
                <h2 class="section-title">"Sessions"</h2>
                <p class="text-xs text-text-faint flex-1">
                    "A session is one night's calibrated lights. Calibrate in Siril, PixInsight or \
                     N.I.N.A., make a session, then add the results — the date, the equipment and \
                     the projects are read from what you put in."
                </p>
                <button class="btn btn--primary shrink-0" on:click=create>"New session"</button>
            </div>

            {move || error.get().map(|e| view! {
                <div class="text-sm text-state-err">{e}</div>
            })}

            {move || match sessions.get() {
                Load::Ready(list) if list.is_empty() => view! {
                    <div class="panel p-sp-6 text-center">
                        <div class="text-sm text-text-dim">"No sessions yet."</div>
                        <div class="mt-sp-2 text-xs text-text-faint">
                            "Create one to start adding calibrated lights."
                        </div>
                    </div>
                }.into_any(),
                Load::Ready(list) => view! {
                    <div class="grid gap-sp-3" style="grid-template-columns: repeat(auto-fill, minmax(300px, 1fr))">
                        {list.iter().map(|s| {
                            let id = api::i(s, "id").unwrap_or(0);
                            view! { <SessionCard session=s.clone() on_open=move |_| selected.set(Some(id)) /> }
                        }).collect_view()}
                    </div>
                }.into_any(),
                Load::Failed(e) => view! {
                    <div class="text-sm text-state-err">{e}</div>
                }.into_any(),
                _ => view! { <div class="text-sm text-text-faint">"Loading…"</div> }.into_any(),
            }}
        </div>
    }
}

#[component]
fn SessionCard<F>(session: Value, on_open: F) -> impl IntoView
where
    F: Fn(leptos::ev::MouseEvent) + 'static,
{
    let title = session_title(&session);
    let created = api::format_timestamp(&api::s(&session, "created_at"));
    let night = api::opt_s(&session, "effective_night_of");
    let dated = api::opt_s(&session, "night_of").is_some();
    let lights = api::i(&session, "light_count").unwrap_or(0);
    let projects = api::i(&session, "project_count").unwrap_or(0);
    let uncalibrated = api::i(&session, "uncalibrated_count").unwrap_or(0);
    let trains = api::i(&session, "train_count").unwrap_or(0);
    let kept = api::f(&session, "kept_exposure_s").unwrap_or(0.0);
    let site = api::opt_s(&session, "site_name");

    view! {
        <button class="panel p-sp-4 text-left hover:border-border-accent transition-colors duration-fast"
                on:click=on_open>
            <div class="flex items-baseline gap-sp-2">
                <span class="text-md text-text truncate">{title}</span>
                // Two sessions on one night are legitimate, so a session whose
                // date came from its files rather than from you says so.
                {(night.is_some() && !dated).then(|| view! {
                    <span class="badge text-text-faint shrink-0">"from files"</span>
                })}
            </div>

            <div class="mt-sp-1 text-xs text-text-faint font-mono">
                {night.clone().unwrap_or_else(|| "no date yet".into())}
                {site.map(|s| format!(" · {s}"))}
            </div>

            {(lights > 0).then(|| view! {
                <div class="mt-sp-3 flex flex-wrap gap-sp-1">
                    <span class="badge font-mono">{lights}" lights"</span>
                    {(projects > 0).then(|| view! {
                        <span class="badge font-mono text-accent">
                            {projects}" project"{if projects == 1 { "" } else { "s" }}
                        </span>
                    })}
                    {(uncalibrated > 0).then(|| view! {
                        <span class="badge font-mono text-state-warn"
                              title="integer samples and no sign of calibration in the header">
                            {uncalibrated}" look uncalibrated"
                        </span>
                    })}
                </div>
            })}

            <div class="mt-sp-3 flex items-baseline gap-sp-2">
                <span class="text-md font-mono text-text">{api::format_duration(kept)}</span>
                <span class="text-xs text-text-faint">"kept"</span>
                // More than one train in a session is worth noticing at a glance;
                // it is usually right, and occasionally the wrong folder.
                {(trains > 1).then(|| view! {
                    <span class="badge text-state-warn ml-auto">{trains}" trains"</span>
                })}
            </div>

            <div class="mt-sp-2 text-xs text-text-faint">"created "{created}</div>
        </button>
    }
}

// ── One session ──────────────────────────────────────────────────────────────

#[component]
fn SessionDetail(id: i64, selected: RwSignal<Option<i64>>) -> impl IntoView {
    let session = RwSignal::new(Load::<Value>::Idle);
    let error = RwSignal::new(None::<String>);
    let revision = use_context::<RwSignal<u32>>().unwrap_or_else(|| RwSignal::new(0));

    Effect::new(move |_| {
        revision.get();
        fetch_into(session, format!("/api/sessions/{id}"));
    });

    let delete = move |_| {
        error.set(None);
        leptos::task::spawn_local(async move {
            match api::delete(&format!("/api/sessions/{id}")).await {
                Ok(()) => {
                    selected.set(None);
                    bump_revision();
                }
                // The server's refusal names the counts; it is the whole message.
                Err(e) => error.set(Some(e)),
            }
        });
    };

    view! {
        <div class="max-w-[1000px] mx-auto p-sp-5 space-y-sp-4">
            <div class="flex items-center gap-sp-3">
                <button class="btn shrink-0" on:click=move |_| selected.set(None)>"← Sessions"</button>
                <span class="text-md text-text truncate flex-1">
                    {move || session.get().ready().map(session_title).unwrap_or_default()}
                </span>
                <button class="btn btn--danger shrink-0" on:click=delete>"Delete session"</button>
            </div>

            {move || error.get().map(|e| view! {
                <div class="panel p-sp-3 text-sm text-state-err">{e}</div>
            })}

            {move || match session.get() {
                Load::Ready(s) => view! {
                    <>
                        <SessionHeader id=id session=s.clone() />
                        <AddFrames session_id=id session=s />
                        <SessionFields session_id=id />
                        <section class="panel p-sp-4 space-y-sp-3">
                            <div>
                                <h2 class="section-title">"Masters that fit these lights"</h2>
                                <p class="mt-sp-1 text-xs text-text-faint">
                                    "From the shared library, for each kind of light in this \
                                     session: the bias and dark to calibrate the same setup with, \
                                     and why. When none fits, the nearest misses say what differs."
                                </p>
                            </div>
                            <MasterSuggestions scope=SuggestScope::Session(id) />
                        </section>
                        <SessionFrames session_id=id />
                        <ExportPanel session_id=id />
                    </>
                }.into_any(),
                Load::Failed(e) => view! {
                    <div class="text-sm text-state-err">{e}</div>
                }.into_any(),
                _ => view! { <div class="text-sm text-text-faint">"Loading…"</div> }.into_any(),
            }}
        </div>
    }
}

/// What the session is, split into what you said and what the files said.
#[component]
fn SessionHeader(id: i64, session: Value) -> impl IntoView {
    let name = RwSignal::new(api::opt_s(&session, "name").unwrap_or_default());
    let night = RwSignal::new(api::opt_s(&session, "night_of").unwrap_or_default());
    let notes = RwSignal::new(api::opt_s(&session, "notes").unwrap_or_default());
    let saving = RwSignal::new(false);
    let saved = RwSignal::new(false);

    let save = move |_| {
        saving.set(true);
        saved.set(false);
        let body = json!({
            "name": name.get(),
            "night_of": night.get(),
            "notes": notes.get(),
        });
        leptos::task::spawn_local(async move {
            let _ = api::patch_json::<Value>(&format!("/api/sessions/{id}"), &body).await;
            saving.set(false);
            saved.set(true);
            bump_revision();
        });
    };

    let created = api::format_timestamp(&api::s(&session, "created_at"));
    let first = api::opt_s(&session, "first_obs_utc").map(|v| api::format_timestamp(&v));
    let last = api::opt_s(&session, "last_obs_utc").map(|v| api::format_timestamp(&v));
    let derived_night = api::opt_s(&session, "effective_night_of");
    let has_own_date = api::opt_s(&session, "night_of").is_some();

    let trains: Vec<Value> = session
        .get("trains")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let projects: Vec<Value> = session
        .get("projects")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let nav = use_nav();

    view! {
        <section class="panel p-sp-4">
            <div class="grid gap-sp-5" style="grid-template-columns: 1fr 1fr">
                <div class="space-y-sp-3">
                    <h2 class="section-title">"About this session"</h2>

                    <div>
                        <label class="text-xs text-text-muted mb-sp-1 block">"Name"</label>
                        <input
                            class="input"
                            placeholder="optional — e.g. NGC 7000 narrowband"
                            prop:value=move || name.get()
                            on:input=move |ev| name.set(event_target_value(&ev))
                        />
                    </div>

                    <div>
                        <label class="text-xs text-text-muted mb-sp-1 block">"Date (night of)"</label>
                        <input
                            type="date"
                            class="input"
                            prop:value=move || night.get()
                            on:input=move |ev| night.set(event_target_value(&ev))
                        />
                        <p class="mt-sp-1 text-xs text-text-faint">
                            {if has_own_date {
                                "Set by hand. Frames are filed under this whatever their headers say."
                            } else {
                                "Left blank, so it follows the frames you add. Set it to pin it."
                            }}
                        </p>
                    </div>

                    <div>
                        <label class="text-xs text-text-muted mb-sp-1 block">"Notes"</label>
                        <textarea
                            class="input min-h-[70px]"
                            placeholder="seeing, cloud, anything worth remembering"
                            prop:value=move || notes.get()
                            on:input=move |ev| notes.set(event_target_value(&ev))
                        />
                    </div>

                    <div class="flex items-center gap-sp-2">
                        <button class="btn btn--primary" disabled=move || saving.get() on:click=save>
                            {move || if saving.get() { "Saving…" } else { "Save" }}
                        </button>
                        {move || saved.get().then(|| view! {
                            <span class="text-xs text-state-ok">"Saved"</span>
                        })}
                    </div>
                </div>

                <div class="space-y-sp-2">
                    <h2 class="section-title">"Read from the frames"</h2>
                    <Field label="Created" value=created />
                    <Field label="Night of" value=derived_night.unwrap_or_default() />
                    <Field label="First frame" value=first.unwrap_or_default() />
                    <Field label="Last frame" value=last.unwrap_or_default() />

                    <div class="pt-sp-2">
                        <div class="text-xs text-text-faint mb-sp-1">"Optical trains"</div>
                        {if trains.is_empty() {
                            view! { <span class="text-sm text-text-faint">"—"</span> }.into_any()
                        } else {
                            view! {
                                <div class="flex flex-wrap gap-sp-1">
                                    {trains.iter().map(|t| view! {
                                        <span class="badge">{api::s(t, "name")}</span>
                                    }).collect_view()}
                                </div>
                            }.into_any()
                        }}
                    </div>

                    <div class="pt-sp-2">
                        <div class="text-xs text-text-faint mb-sp-1">"Projects"</div>
                        {if projects.is_empty() {
                            view! { <span class="text-sm text-text-faint">"—"</span> }.into_any()
                        } else {
                            view! {
                                <div class="flex flex-wrap gap-sp-1">
                                    {projects.iter().map(|p| {
                                        let project_id = api::i(p, "id").unwrap_or(0);
                                        let n = api::i(p, "frame_count").unwrap_or(0);
                                        view! {
                                            <button class="badge cursor-pointer hover:border-border-accent"
                                                    on:click=move |_| nav.open_project(project_id)>
                                                {api::s(p, "display_name")}
                                                <span class="text-text-faint font-mono">" "{n}</span>
                                            </button>
                                        }
                                    }).collect_view()}
                                </div>
                            }.into_any()
                        }}
                    </div>
                </div>
            </div>
        </section>
    }
}

// ── Adding frames ────────────────────────────────────────────────────────────

#[component]
fn AddFrames(session_id: i64, session: Value) -> impl IntoView {
    let scan_path = RwSignal::new(String::new());
    let delete_source = RwSignal::new(false);
    let overrides = Overrides::new();
    let active_job = RwSignal::new(None::<i64>);
    let progress = RwSignal::new(None::<Value>);
    let error = RwSignal::new(None::<String>);

    let title = session_title(&session);

    follow_job(active_job, progress);

    let start_scan = move |_| {
        let path = scan_path.get();
        if path.is_empty() {
            return;
        }
        error.set(None);
        progress.set(None);
        let mut body = overrides.to_json(session_id);
        if let Some(map) = body.as_object_mut() {
            map.insert("path".into(), json!(path));
            map.insert("delete_source".into(), json!(delete_source.get()));
        }
        leptos::task::spawn_local(async move {
            match api::post_json::<Value>("/api/ingest/scan", &body).await {
                Ok(v) => active_job.set(api::i(&v, "job_id")),
                Err(e) => error.set(Some(e)),
            }
        });
    };

    let cancel = move |_| {
        let Some(id) = active_job.get() else { return };
        leptos::task::spawn_local(async move {
            let _ = api::delete(&format!("/api/ingest/{id}")).await;
        });
    };

    view! {
        <section class="panel p-sp-4 space-y-sp-4">
            <div>
                <h2 class="section-title mb-sp-1">"Add calibrated lights to "{title}</h2>
                <p class="text-xs text-text-faint">
                    "Point it at your calibrated output — Siril's process folder, PixInsight's \
                     calibrated folder exported as FITS. Only lights are kept: raw darks, flats \
                     and bias, masters and integrations are skipped and listed with the reason. \
                     Master bias and darks go in the Masters tab."
                </p>
            </div>

            <div>
                <label class="text-xs text-text-muted mb-sp-1 block">"Scan a folder on the server"</label>
                <div class="flex gap-sp-2">
                    <input
                        class="input"
                        placeholder="/home/you/Pictures/Captures/2026-07-25"
                        prop:value=move || scan_path.get()
                        on:input=move |ev| scan_path.set(event_target_value(&ev))
                    />
                    <button
                        class="btn btn--primary shrink-0"
                        disabled=move || scan_path.get().is_empty()
                        on:click=start_scan
                    >"Scan"</button>
                </div>

                <label class="mt-sp-3 flex items-start gap-sp-2 cursor-pointer">
                    <input
                        type="checkbox"
                        class="mt-[3px]"
                        prop:checked=move || delete_source.get()
                        on:change=move |ev| delete_source.set(event_target_checked(&ev))
                    />
                    <span class="text-sm text-text-dim">
                        "Delete originals after import"
                        <span class="block text-xs text-text-faint">
                            "Off by default. Files are copied and verified first; the original is \
                             only removed once the copy's hash matches. Files already in the \
                             library, and files that were skipped, are never deleted."
                        </span>
                    </span>
                </label>

                {move || error.get().map(|e| view! {
                    <div class="mt-sp-3 text-sm text-state-err">{e}</div>
                })}
            </div>

            <UploadPanel session_id=session_id overrides=overrides />

            <OverridesPanel overrides=overrides />

            {move || progress.get().map(|p| view! {
                <ProgressPanel progress=p on_cancel=cancel />
            })}

            {move || {
                let p = progress.get()?;
                (api::s(&p, "state") == "needs_confirmation").then(|| {
                    let job = api::i(&p, "job_id").unwrap_or(0);
                    view! { <MismatchDialog job_id=job progress=p on_answer=move || progress.set(None) /> }
                })
            }}

            {move || {
                let p = progress.get()?;
                (api::i(&p, "warnings").unwrap_or(0) > 0).then(|| view! { <NoticePanel progress=p /> })
            }}

            {move || active_job.get().map(|id| view! { <JobItems job_id=id /> })}
        </section>
    }
}

/// Says what was odd about frames that were imported anyway.
///
/// A night that disagrees with the session's is legitimate — a run spanning a
/// weekend — and a light that looks uncalibrated or was already archived under
/// another hash may be on purpose. The frames are in, and this is the record of
/// it. Nothing to answer, which is why it has no buttons.
#[component]
fn NoticePanel(progress: Value) -> impl IntoView {
    let warned = api::i(&progress, "warnings").unwrap_or(0);
    let notices: Vec<Value> = progress
        .get("notices")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    view! {
        <div class="panel p-sp-4 border-border-accent">
            <h3 class="section-title text-state-warn mb-sp-2">
                {warned}" frame"{if warned == 1 { " was" } else { "s were" }}
                " imported with a warning"
            </h3>

            <div class="space-y-sp-1 mb-sp-2">
                {notices.iter().map(|m| {
                    let n = api::i(m, "count").unwrap_or(0);
                    view! {
                        <div class="flex items-baseline gap-sp-2 text-sm">
                            <span class="badge font-mono shrink-0">{n}</span>
                            <span class="text-text-dim">{api::s(m, "reason")}</span>
                        </div>
                    }
                }).collect_view()}
            </div>

            <p class="text-xs text-text-faint">
                "They are in the session. If that was not what you meant, move or trash them from \
                 the frame list."
            </p>
        </div>
    }
}

/// Asks before mixing a different rig into one session.
///
/// Mixing is legitimate — two rigs on one night — but the train decides which
/// project a frame counts towards, so it is worth a question. Nothing has been
/// written and no file has moved while it is open, so declining is genuinely
/// free.
#[component]
fn MismatchDialog<F>(job_id: i64, progress: Value, on_answer: F) -> impl IntoView
where
    F: Fn() + Copy + 'static,
{
    let busy = RwSignal::new(false);
    let held = api::i(&progress, "held").unwrap_or(0);
    let mismatches: Vec<Value> = progress
        .get("mismatches")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let answer = move |confirm: bool| {
        busy.set(true);
        leptos::task::spawn_local(async move {
            let verb = if confirm { "confirm" } else { "discard" };
            let _ =
                api::post_json::<Value>(&format!("/api/ingest/{job_id}/{verb}"), &json!({})).await;
            busy.set(false);
            on_answer();
            bump_revision();
        });
    };

    view! {
        <div class="panel p-sp-4 border-border-accent">
            <h3 class="section-title text-state-warn mb-sp-2">
                {held}" frame"{if held == 1 { "" } else { "s" }}" did not match this session"
            </h3>

            <div class="space-y-sp-1 mb-sp-3">
                {mismatches.iter().map(|m| {
                    let n = api::i(m, "count").unwrap_or(0);
                    view! {
                        <div class="flex items-baseline gap-sp-2 text-sm">
                            <span class="badge font-mono shrink-0">{n}</span>
                            <span class="text-text-dim">{api::s(m, "reason")}</span>
                        </div>
                    }
                }).collect_view()}
            </div>

            <p class="text-xs text-text-faint mb-sp-3">
                "Nothing has been added yet. Adding them anyway is fine if you meant it — a session \
                 can legitimately hold two rigs."
            </p>

            <div class="flex gap-sp-2">
                <button class="btn btn--primary" disabled=move || busy.get()
                        on:click=move |_| answer(true)>"Add them anyway"</button>
                <button class="btn" disabled=move || busy.get()
                        on:click=move |_| answer(false)>"Leave them out"</button>
            </div>
        </div>
    }
}

/// Optional user-asserted facts, applied to both the scan and the uploader.
///
/// Collapsed by default: unlike the session itself, these are the exception
/// rather than the routine.
#[component]
fn OverridesPanel(overrides: Overrides) -> impl IntoView {
    let show = RwSignal::new(false);
    let any_set = move || {
        !overrides.target.get().trim().is_empty()
            || overrides.mosaic.get()
            || !overrides.panel.get().trim().is_empty()
    };

    view! {
        <div class="border-t border-border-base pt-sp-3">
            <button class="flex items-baseline gap-sp-2 w-full text-left"
                    on:click=move |_| show.update(|v| *v = !*v)>
                <span class="section-title">"Override what the headers say"</span>
                {move || any_set().then(|| view! { <span class="badge text-accent">"active"</span> })}
                <span class="ml-auto text-xs text-text-faint">
                    {move || if show.get() { "hide" } else { "show" }}
                </span>
            </button>

            {move || show.get().then(|| view! {
                <div class="mt-sp-3">
                    <p class="text-xs text-text-faint mb-sp-4">
                        "All optional. Anything left blank is read from the FITS headers as usual."
                    </p>

                    <div class="grid gap-sp-4" style="grid-template-columns: 1fr 1fr">
                        <div>
                            <label class="text-xs text-text-muted mb-sp-1 block">"Target"</label>
                            <input
                                class="input"
                                placeholder="e.g. M 31"
                                prop:value=move || overrides.target.get()
                                on:input=move |ev| overrides.target.set(event_target_value(&ev))
                            />
                            <p class="mt-sp-1 text-xs text-text-faint">
                                "Files every light in this import under one target, whatever OBJECT \
                                 says. Use it when the header holds a sequence name, or nothing."
                            </p>
                        </div>

                        <div>
                            <label class="text-xs text-text-muted mb-sp-1 block">"Panel number"</label>
                            <input
                                class="input"
                                type="number"
                                min="0"
                                placeholder="from the header"
                                prop:value=move || overrides.panel.get()
                                on:input=move |ev| overrides.panel.set(event_target_value(&ev))
                            />
                            <p class="mt-sp-1 text-xs text-text-faint">
                                "Puts every light in this import on one panel. Panel numbers are \
                                 normally read from OBJECT — both "
                                <span class="font-mono">"M 31-2"</span>" and "
                                <span class="font-mono">"M 31 Panel 2"</span>
                                " — so this is only for software that records neither."
                            </p>
                        </div>
                    </div>

                    <label class="mt-sp-4 flex items-start gap-sp-2 cursor-pointer">
                        <input
                            type="checkbox"
                            class="mt-[3px]"
                            prop:checked=move || overrides.mosaic.get()
                            on:change=move |ev| overrides.mosaic.set(event_target_checked(&ev))
                        />
                        <span class="text-sm text-text-dim">
                            "Split panels by pointing"
                            <span class="block text-xs text-text-faint">
                                "A last resort for frames with no panel number anywhere. Pointings \
                                 outside every known panel become new panels. Off by default \
                                 because reframing a target between sessions looks identical to a \
                                 mosaic, and splitting it would silently divide the target's \
                                 integration total."
                            </span>
                        </span>
                    </label>

                    {move || any_set().then(|| view! {
                        <button
                            class="btn mt-sp-3"
                            on:click=move |_| {
                                overrides.target.set(String::new());
                                overrides.mosaic.set(false);
                                overrides.panel.set(String::new());
                            }
                        >"Clear overrides"</button>
                    })}
                </div>
            })}
        </div>
    }
}

/// Drag-and-drop upload for one-off files.
#[component]
fn UploadPanel(session_id: i64, overrides: Overrides) -> impl IntoView {
    let dragging = RwSignal::new(false);
    let uploading = RwSignal::new(false);
    let results = RwSignal::new(Vec::<Value>::new());
    let error = RwSignal::new(None::<String>);

    let upload_files = move |files: web_sys::FileList| {
        uploading.set(true);
        results.set(Vec::new());
        error.set(None);
        let url = format!("/api/ingest/upload{}", overrides.to_query(session_id));
        leptos::task::spawn_local(async move {
            match api::upload(&url, &files).await {
                Ok(v) => results.set(
                    v.get("results").and_then(|r| r.as_array()).cloned().unwrap_or_default(),
                ),
                Err(e) => error.set(Some(e)),
            }
            uploading.set(false);
            bump_revision();
        });
    };

    view! {
        <div>
            <label class="text-xs text-text-muted mb-sp-1 block">"Or upload files"</label>

            <div
                class=move || format!(
                    "border-2 border-dashed rounded-lg p-sp-5 text-center transition-colors duration-fast {}",
                    if dragging.get() { "border-border-accent bg-accent-soft" } else { "border-border-base" }
                )
                on:dragover=move |ev| { ev.prevent_default(); dragging.set(true); }
                on:dragleave=move |_| dragging.set(false)
                on:drop=move |ev| {
                    ev.prevent_default();
                    dragging.set(false);
                    if let Some(dt) = ev.data_transfer() {
                        if let Some(files) = dt.files() {
                            upload_files(files);
                        }
                    }
                }
            >
                <div class="text-sm text-text-dim">"Drop calibrated light FITS here"</div>
                <div class="mt-sp-2 text-xs text-text-faint">
                    "For a whole night, prefer the folder scan — it is much faster."
                </div>
                <label class="btn mt-sp-3 inline-flex cursor-pointer">
                    "Choose files"
                    <input
                        type="file" multiple accept=".fits,.fit,.fts" class="hidden"
                        on:change=move |ev| {
                            let input: web_sys::HtmlInputElement = event_target(&ev);
                            if let Some(files) = input.files() {
                                upload_files(files);
                            }
                        }
                    />
                </label>
            </div>

            {move || uploading.get().then(|| view! {
                <div class="mt-sp-3 text-sm text-text-muted">"Uploading…"</div>
            })}
            {move || error.get().map(|e| view! {
                <div class="mt-sp-3 text-sm text-state-err">{e}</div>
            })}
            {move || {
                let list = results.get();
                (!list.is_empty()).then(|| view! {
                    <div class="mt-sp-3"><ImportResults results=list /></div>
                })
            }}
        </div>
    }
}

/// Failures and skips from one job, which is the only part of a large import
/// worth reading line by line.
#[component]
fn JobItems(job_id: i64) -> impl IntoView {
    let items = RwSignal::new(Load::<Vec<Value>>::Idle);
    let show = RwSignal::new(false);

    Effect::new(move |_| {
        if show.get() {
            fetch_into(items, format!("/api/ingest/{job_id}/items"));
        }
    });

    view! {
        <div class="border-t border-border-base pt-sp-3">
            <button class="btn w-full" on:click=move |_| show.update(|v| *v = !*v)>
                {move || if show.get() { "Hide per-file results" } else { "Show per-file results" }}
            </button>

            {move || show.get().then(|| match items.get() {
                Load::Ready(list) => {
                    // A committed item belongs here only when it was imported
                    // with a warning, which is exactly the per-file detail this
                    // list exists to show.
                    let problems: Vec<&Value> = list.iter()
                        .filter(|i| match api::s(i, "state").as_str() {
                            "failed" | "skipped" | "held" => true,
                            "committed" => api::opt_s(i, "warning").is_some(),
                            _ => false,
                        })
                        .collect();
                    if problems.is_empty() {
                        return view! {
                            <div class="mt-sp-3 text-sm text-state-ok">
                                "Every file was handled without incident."
                            </div>
                        }.into_any();
                    }
                    view! {
                        <div class="mt-sp-3 space-y-sp-1 max-h-[300px] overflow-y-auto">
                            {problems.iter().map(|i| {
                                let state = api::s(i, "state");
                                let color = match state.as_str() {
                                    "failed" => "text-state-err",
                                    "held" | "committed" => "text-state-warn",
                                    _ => "text-text-muted",
                                };
                                let label = if state == "committed" {
                                    "imported · warning".to_string()
                                } else {
                                    state
                                };
                                let stage = api::opt_s(i, "stage_failed");
                                let path = api::s(i, "source_path");
                                let err = api::opt_s(i, "error")
                                    .or_else(|| api::opt_s(i, "warning").map(|w| w.replace('\n', "; ")));
                                view! {
                                    <div class="flex items-baseline gap-sp-2 text-sm">
                                        <span class=format!("badge {color}")>
                                            {label}{stage.map(|s| format!(" · {s}"))}
                                        </span>
                                        <span class="text-text-dim truncate max-w-[280px]">{path}</span>
                                        {err.map(|e| view! {
                                            <span class="text-xs text-text-faint truncate">{e}</span>
                                        })}
                                    </div>
                                }
                            }).collect_view()}
                        </div>
                    }.into_any()
                }
                Load::Failed(e) => view! {
                    <div class="mt-sp-3 text-sm text-state-err">{e}</div>
                }.into_any(),
                _ => view! {
                    <div class="mt-sp-3 text-sm text-text-faint">"Loading…"</div>
                }.into_any(),
            })}
        </div>
    }
}

// ── Taking the session away ──────────────────────────────────────────────────

/// One ZIP holding the night: its calibrated lights, optionally the masters
/// that fit them, and a manifest of everything the database knows that the
/// FITS files do not.
///
/// The size is fetched before the button is offered rather than after it is
/// pressed. A session is routinely tens of gigabytes, and "142 files · 8.4 GiB"
/// is the difference between a decision and a surprise.
#[component]
fn ExportPanel(session_id: i64) -> impl IntoView {
    let frames = RwSignal::new(true);
    let masters = RwSignal::new(false);
    let compress = RwSignal::new(false);
    let plan = RwSignal::new(Load::<Value>::Idle);

    let query = move || {
        format!(
            "frames={}&masters={}&compress={}",
            frames.get(),
            masters.get(),
            compress.get()
        )
    };

    // Re-planning on every toggle keeps the size and the link telling the same
    // story: the link carries exactly the options the estimate was made with.
    Effect::new(move |_| {
        fetch_into(
            plan,
            format!("/api/sessions/{session_id}/export/plan?{}", query()),
        );
    });

    let checkbox = move |signal: RwSignal<bool>, title: &'static str, help: &'static str| {
        view! {
            <label class="flex items-start gap-sp-2 cursor-pointer">
                <input
                    type="checkbox"
                    class="mt-[3px]"
                    prop:checked=move || signal.get()
                    on:change=move |ev| signal.set(event_target_checked(&ev))
                />
                <span class="text-sm text-text-dim">
                    {title}
                    <span class="block text-xs text-text-faint">{help}</span>
                </span>
            </label>
        }
    };

    view! {
        <section class="panel p-sp-4">
            <h2 class="section-title">"Export"</h2>
            <p class="mt-sp-1 text-xs text-text-faint">
                "One zip: the session's calibrated lights in its own folder tree, plus a \
                 manifest.json holding the site, the conditions, the projects and every frame's \
                 metadata. The download streams — nothing is written to the library first."
            </p>

            <div class="mt-sp-3 space-y-sp-2">
                {checkbox(frames, "Include the light frames",
                    "Untick for a manifest-only export; the manifest describes every frame either way.")}
                {checkbox(masters, "Include the masters that fit them",
                    "The best bias and dark from the shared library for each kind of light here. \
                     Off by default: they are large, and probably already where the archive is going.")}
                {checkbox(compress, "Compress",
                    "Off by default. Calibrated FITS barely compresses, so this usually buys a long \
                     wait and a few percent.")}
            </div>

            {move || match plan.get() {
                Load::Ready(p) => {
                    let files = api::i(&p, "file_count").unwrap_or(0);
                    let bytes = api::f(&p, "total_bytes").unwrap_or(0.0);
                    let missing = p.get("missing").and_then(|v| v.as_array())
                        .map(|a| a.len()).unwrap_or(0);
                    view! {
                        <div class="mt-sp-4 flex items-center gap-sp-3 flex-wrap">
                            <a
                                class="btn btn--primary"
                                href=move || format!("/api/sessions/{session_id}/export?{}", query())
                                download=true
                            >"Download .zip"</a>
                            <span class="text-sm text-text-muted">
                                {files}" file"{if files == 1 { "" } else { "s" }}
                                " · "{api::format_bytes(bytes)}
                            </span>
                            {(missing > 0).then(|| view! {
                                // Said here rather than only in the manifest: a
                                // gap in the archive is worth knowing about
                                // before it is somebody else's problem.
                                <span class="text-sm text-state-warn">
                                    {missing}" file"{if missing == 1 { "" } else { "s" }}
                                    " the library records could not be read and will be left out"
                                </span>
                            })}
                        </div>
                    }.into_any()
                }
                // The server's refusal is the whole message.
                Load::Failed(e) => view! {
                    <div class="mt-sp-4 text-sm text-state-err">{e}</div>
                }.into_any(),
                _ => view! {
                    <div class="mt-sp-4 text-sm text-text-faint">"Measuring…"</div>
                }.into_any(),
            }}
        </section>
    }
}

// ── What is in the session ───────────────────────────────────────────────────

/// Which project a frame row counts towards, in words.
fn project_of(frame: &Value) -> String {
    api::opt_s(frame, "project_name").unwrap_or_else(|| "Not identified yet".to_string())
}

/// The session's lights, grouped by project, each removable.
#[component]
fn SessionFrames(session_id: i64) -> impl IntoView {
    let frames = RwSignal::new(Load::<Value>::Idle);
    let revision = use_context::<RwSignal<u32>>().unwrap_or_else(|| RwSignal::new(0));

    Effect::new(move |_| {
        revision.get();
        fetch_into(
            frames,
            format!("/api/frames?session_id={session_id}&limit=1000&include_rejected=true&sort=date_asc"),
        );
    });

    let trash = move |id: i64| {
        leptos::task::spawn_local(async move {
            let _ = api::delete(&format!("/api/frames/{id}")).await;
            bump_revision();
        });
    };

    view! {
        <section class="panel p-sp-4">
            <h2 class="section-title mb-sp-3">"Lights in this session"</h2>

            {move || match frames.get() {
                Load::Ready(v) => {
                    let list: Vec<Value> = v.get("frames")
                        .and_then(|f| f.as_array()).cloned().unwrap_or_default();
                    if list.is_empty() {
                        return view! {
                            <div class="text-sm text-text-faint">
                                "Nothing yet. Add calibrated lights above."
                            </div>
                        }.into_any();
                    }
                    let mut groups: Vec<(String, Vec<Value>)> = Vec::new();
                    for f in list {
                        let key = project_of(&f);
                        match groups.iter_mut().find(|(k, _)| *k == key) {
                            Some((_, rows)) => rows.push(f),
                            None => groups.push((key, vec![f])),
                        }
                    }
                    view! {
                        <div class="space-y-sp-4">
                            {groups.into_iter().map(|(name, rows)| {
                                let kept: f64 = rows.iter()
                                    .filter(|f| !api::b(f, "is_rejected"))
                                    .filter_map(|f| api::f(f, "exposure_s")).sum();
                                view! {
                                    <div>
                                        <div class="flex items-baseline gap-sp-2 mb-sp-1">
                                            <span class="text-sm text-text">{name}</span>
                                            <span class="text-xs text-text-faint font-mono">
                                                {rows.len()}" lights · "{api::format_duration(kept)}
                                            </span>
                                        </div>
                                        <div class="max-h-[280px] overflow-y-auto">
                                            {rows.iter().map(|f| {
                                                let id = api::i(f, "id").unwrap_or(0);
                                                let when = api::format_timestamp(&api::s(f, "date_obs_utc"));
                                                let exp = api::f(f, "exposure_s").unwrap_or(0.0);
                                                let filter = api::opt_s(f, "filter_name");
                                                let rejected = api::b(f, "is_rejected");
                                                let raw = api::b(f, "looks_uncalibrated");
                                                view! {
                                                    <div class=format!(
                                                        "flex items-center gap-sp-2 py-sp-1 border-b border-border-base text-sm {}",
                                                        if rejected { "opacity-40" } else { "" })>
                                                        <span class="text-xs font-mono text-text-faint w-[120px] shrink-0">{when}</span>
                                                        <span class="font-mono text-text-dim w-[52px] shrink-0">
                                                            {api::format_exposure(exp)}
                                                        </span>
                                                        {filter.map(|f| view! { <span class="badge shrink-0">{f}</span> })}
                                                        <QualityChips frame=f.clone() />
                                                        {raw.then(|| view! {
                                                            <span class="badge text-state-warn shrink-0"
                                                                  title="integer samples and no sign of calibration in the header">
                                                                "raw?"
                                                            </span>
                                                        })}
                                                        <button class="btn btn--danger ml-auto shrink-0"
                                                                on:click=move |_| trash(id)>"Delete"</button>
                                                    </div>
                                                }
                                            }).collect_view()}
                                        </div>
                                    </div>
                                }
                            }).collect_view()}
                        </div>
                    }.into_any()
                }
                Load::Failed(e) => view! {
                    <div class="text-sm text-state-err">{e}</div>
                }.into_any(),
                _ => view! { <div class="text-sm text-text-faint">"Loading…"</div> }.into_any(),
            }}

            <p class="mt-sp-3 text-xs text-text-faint">
                "Deleted frames go to the trash and can be restored from the Library tab."
            </p>
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unidentified_light_is_grouped_as_such() {
        assert_eq!(project_of(&json!({ "project_name": "M 31 · Esprit" })), "M 31 · Esprit");
        assert_eq!(project_of(&json!({ "project_name": null })), "Not identified yet");
    }
}
