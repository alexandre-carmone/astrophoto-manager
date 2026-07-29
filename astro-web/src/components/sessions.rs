//! The sessions tab: where frames come into the library.
//!
//! # Why this replaced the import tab
//!
//! Importing used to be a form you pointed at a folder, and the session a frame
//! ended up in was inferred from `DATE-OBS`. That works for lights and is a
//! guess for everything else: a set of flats belongs to the run you shot it for,
//! and no header records which run that was. Dawn flats land on the next day,
//! darks shot the following evening land on the following night, and the matcher
//! then has to reason around it.
//!
//! So the session came first instead. You create one — name, date and site all
//! optional, because at that point you may not have decided any of them — and
//! then add frames to it. Whatever you add *is* the session: its date, its
//! optical trains and its targets are read back out of the files. Nothing is
//! inferred about where a frame belongs, because you already said.
//!
//! Frames that disagree with the session about the night or the train are held
//! and asked about rather than refused: a two-night session and a two-rig
//! session are both legitimate, and only you know whether this one is.
//!
//! Progress arrives over SSE. Each event carries a complete snapshot rather than
//! a delta, so a client that misses events (or reconnects) resynchronises on the
//! next one without any catch-up protocol.

use leptos::prelude::*;
use serde_json::{Value, json};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::Closure;

use crate::api;
use crate::components::common::{Field, Load, bump_revision, fetch_into};
use crate::components::fields::SessionFields;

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
            parts.push(format!("target={}", encode(target.trim())));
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

/// Percent-encode a query-string value. Target names really do contain spaces
/// and `+`, so they cannot be passed through raw.
fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// How a session is named when it has no name: never blank, always identifiable.
fn session_title(s: &Value) -> String {
    let id = api::i(s, "id").unwrap_or(0);
    match api::opt_s(s, "name") {
        Some(name) => name,
        None => match api::opt_s(s, "effective_night_of") {
            Some(night) => format!("Session #{id} · {night}"),
            None => format!("Session #{id}"),
        },
    }
}

#[component]
pub fn SessionsTab() -> impl IntoView {
    let selected = RwSignal::new(None::<i64>);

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
                    "A session is one run: the lights, and the darks, flats and bias that belong \
                     with them. Make one, then add its files — the date and the equipment are read \
                     from what you put in."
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
                            "Create one to start adding frames."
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
    let frames = api::i(&session, "frame_count").unwrap_or(0);
    let trains = api::i(&session, "train_count").unwrap_or(0);
    let kept = api::f(&session, "kept_exposure_s").unwrap_or(0.0);
    let site = api::opt_s(&session, "site_name");

    let counts = [
        ("lights", api::i(&session, "light_count").unwrap_or(0)),
        ("darks", api::i(&session, "dark_count").unwrap_or(0)),
        ("flats", api::i(&session, "flat_count").unwrap_or(0)),
        ("bias", api::i(&session, "bias_count").unwrap_or(0)),
        ("dark-flats", api::i(&session, "darkflat_count").unwrap_or(0)),
    ];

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

            {(frames > 0).then(|| view! {
                <div class="mt-sp-3 flex flex-wrap gap-sp-1">
                    {counts.iter().filter(|(_, n)| *n > 0).map(|(label, n)| view! {
                        <span class="badge font-mono">{*n}" "{*label}</span>
                    }).collect_view()}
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
                        <SessionFrames session_id=id />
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
    let targets: Vec<Value> = session
        .get("targets")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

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
                        <div class="text-xs text-text-faint mb-sp-1">"Targets"</div>
                        {if targets.is_empty() {
                            view! { <span class="text-sm text-text-faint">"—"</span> }.into_any()
                        } else {
                            view! {
                                <div class="flex flex-wrap gap-sp-1">
                                    {targets.iter().map(|t| {
                                        let n = api::i(t, "frame_count").unwrap_or(0);
                                        view! {
                                            <span class="badge">
                                                {api::s(t, "name")}
                                                <span class="text-text-faint font-mono">" "{n}</span>
                                            </span>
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

    // Follow the active job over SSE. The EventSource is closed when the effect
    // re-runs, and `needs_confirmation` is a terminal state like any other — the
    // job is finished asking, and waiting on an answer.
    Effect::new(move |prev: Option<Option<web_sys::EventSource>>| {
        if let Some(Some(old)) = prev {
            old.close();
        }
        let Some(job_id) = active_job.get() else {
            return None;
        };
        let source = web_sys::EventSource::new(&format!("/api/ingest/{job_id}/events")).ok()?;

        let on_message = Closure::<dyn FnMut(web_sys::MessageEvent)>::new(
            move |ev: web_sys::MessageEvent| {
                let Some(text) = ev.data().as_string() else { return };
                let Ok(value) = serde_json::from_str::<Value>(&text) else { return };
                let state = api::s(&value, "state");
                progress.set(Some(value));
                if matches!(
                    state.as_str(),
                    "done" | "failed" | "cancelled" | "needs_confirmation"
                ) {
                    // The library changed; let every tab know.
                    bump_revision();
                }
            },
        );
        source.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
        // Leaked deliberately: the closure must outlive this scope for as long
        // as the EventSource can fire, and the source is closed above.
        on_message.forget();

        Some(source)
    });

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
                <h2 class="section-title mb-sp-1">"Add frames to "{title}</h2>
                <p class="text-xs text-text-faint">
                    "Lights, darks, flats, bias and dark-flats all go in here. Everything you add \
                     belongs to this session — nothing is worked out from the dates."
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
                             library are never deleted."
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

            {move || active_job.get().map(|id| view! { <JobItems job_id=id /> })}
        </section>
    }
}

/// Asks before mixing a different night or a different rig into one session.
///
/// Both are legitimate — a session spanning a weekend, or lights and flats from
/// two trains — so this is a question and not a refusal. Nothing has been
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
            let _ = api::post_json::<Value>(&format!("/api/ingest/{job_id}/{verb}"), &json!({}))
                .await;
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
                 can legitimately span two nights or two rigs."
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
                                 says. Use it when the header holds a sequence name, or nothing. \
                                 Darks, flats and bias are unaffected."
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

#[component]
fn ProgressPanel<F>(progress: Value, on_cancel: F) -> impl IntoView
where
    F: Fn(leptos::ev::MouseEvent) + 'static,
{
    let state = api::s(&progress, "state");
    let total = api::i(&progress, "total").unwrap_or(0);
    let processed = api::i(&progress, "processed").unwrap_or(0);
    let imported = api::i(&progress, "imported").unwrap_or(0);
    let duplicates = api::i(&progress, "duplicates").unwrap_or(0);
    let skipped = api::i(&progress, "skipped").unwrap_or(0);
    let failed = api::i(&progress, "failed").unwrap_or(0);
    let held = api::i(&progress, "held").unwrap_or(0);
    let running = matches!(state.as_str(), "queued" | "discovering" | "running");
    // While discovery is still walking the tree the denominator grows, so the
    // bar is deliberately shown as indeterminate rather than jumping backwards.
    let pct = if total > 0 {
        (processed as f64 / total as f64 * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };

    view! {
        <div class="border-t border-border-base pt-sp-3">
            <div class="flex items-center gap-sp-2 mb-sp-3">
                <h2 class="section-title">"Import progress"</h2>
                <span class="badge">{state.clone()}</span>
                {running.then(|| view! {
                    <button class="btn btn--danger ml-auto" on:click=on_cancel>"Cancel"</button>
                })}
            </div>

            <div class="h-[8px] bg-bg-input rounded-pill overflow-hidden">
                <div
                    class="h-full bg-accent-dim transition-[width] duration-base"
                    style=format!("width: {pct:.1}%")
                />
            </div>

            <div class="mt-sp-3 flex flex-wrap gap-sp-2 text-sm">
                <span class="badge">{processed}" / "{total}" processed"</span>
                <span class="badge text-state-ok">{imported}" imported"</span>
                {(held > 0).then(|| view! {
                    <span class="badge text-state-warn">{held}" awaiting confirmation"</span>
                })}
                {(duplicates > 0).then(|| view! {
                    <span class="badge">{duplicates}" already in library"</span>
                })}
                {(skipped > 0).then(|| view! {
                    <span class="badge">{skipped}" skipped"</span>
                })}
                {(failed > 0).then(|| view! {
                    <span class="badge text-state-err">{failed}" failed"</span>
                })}
            </div>

            {api::opt_s(&progress, "error").map(|e| view! {
                <div class="mt-sp-2 text-sm text-state-err">{e}</div>
            })}

            {(state == "done").then(|| view! {
                <p class="mt-sp-3 text-xs text-text-faint">
                    "Thumbnails and star measurements are computed in the background — frames are \
                     browsable immediately and the images fill in as they finish."
                </p>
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

    let upload_files = move |files: web_sys::FileList| {
        let form = match web_sys::FormData::new() {
            Ok(f) => f,
            Err(_) => return,
        };
        for i in 0..files.length() {
            if let Some(file) = files.get(i) {
                let _ = form.append_with_blob_and_filename("files", &file, &file.name());
            }
        }
        uploading.set(true);
        results.set(Vec::new());

        // Overrides go on the query string: a browser sends multipart parts in
        // DOM order, so a field after the files would arrive too late to apply.
        let url = format!("/api/ingest/upload{}", overrides.to_query(session_id));
        leptos::task::spawn_local(async move {
            let outcome = gloo_net::http::Request::post(&url)
                .body(form)
                .map_err(|e| e.to_string());
            let response = match outcome {
                Ok(req) => req.send().await.map_err(|e| e.to_string()),
                Err(e) => Err(e),
            };
            uploading.set(false);
            if let Ok(resp) = response {
                if let Ok(v) = resp.json::<Value>().await {
                    results.set(
                        v.get("results")
                            .and_then(|r| r.as_array())
                            .cloned()
                            .unwrap_or_default(),
                    );
                }
            }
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
                <div class="text-sm text-text-dim">"Drop FITS files here"</div>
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

            {move || {
                let list = results.get();
                (!list.is_empty()).then(|| view! {
                    <div class="mt-sp-3 space-y-sp-1">
                        {list.iter().map(|r| {
                            let file = api::s(r, "file");
                            let outcome = api::s(r, "outcome");
                            let detail = api::opt_s(r, "detail");
                            let color = match outcome.as_str() {
                                "imported" => "text-state-ok",
                                "held" => "text-state-warn",
                                "duplicate" | "skipped" => "text-text-muted",
                                _ => "text-state-err",
                            };
                            view! {
                                <div class="flex items-baseline gap-sp-2 text-sm">
                                    <span class=format!("badge {color}")>{outcome}</span>
                                    <span class="text-text-dim truncate">{file}</span>
                                    {detail.map(|d| view! {
                                        <span class="text-xs text-text-faint truncate">{d}</span>
                                    })}
                                </div>
                            }
                        }).collect_view()}
                    </div>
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
                    let problems: Vec<&Value> = list.iter()
                        .filter(|i| matches!(api::s(i, "state").as_str(), "failed" | "skipped" | "held"))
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
                                    "held" => "text-state-warn",
                                    _ => "text-text-muted",
                                };
                                let stage = api::opt_s(i, "stage_failed");
                                let path = api::s(i, "source_path");
                                let err = api::opt_s(i, "error");
                                view! {
                                    <div class="flex items-baseline gap-sp-2 text-sm">
                                        <span class=format!("badge {color}")>
                                            {state}{stage.map(|s| format!(" · {s}"))}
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

// ── What is in the session ───────────────────────────────────────────────────

/// The session's frames, grouped by type, each removable.
#[component]
fn SessionFrames(session_id: i64) -> impl IntoView {
    let frames = RwSignal::new(Load::<Value>::Idle);
    let revision = use_context::<RwSignal<u32>>().unwrap_or_else(|| RwSignal::new(0));

    Effect::new(move |_| {
        revision.get();
        fetch_into(
            frames,
            format!("/api/frames?session_id={session_id}&limit=1000&include_rejected=true"),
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
            <h2 class="section-title mb-sp-3">"Frames in this session"</h2>

            {move || match frames.get() {
                Load::Ready(v) => {
                    let list: Vec<Value> = v.get("frames")
                        .and_then(|f| f.as_array()).cloned().unwrap_or_default();
                    if list.is_empty() {
                        return view! {
                            <div class="text-sm text-text-faint">
                                "Nothing yet. Add frames above."
                            </div>
                        }.into_any();
                    }
                    view! {
                        <div class="space-y-sp-4">
                            {["light", "dark", "flat", "bias", "darkflat"].iter().map(|kind| {
                                let rows: Vec<Value> = list.iter()
                                    .filter(|f| api::s(f, "frame_type") == *kind)
                                    .cloned().collect();
                                (!rows.is_empty()).then(|| view! {
                                    <div>
                                        <div class="flex items-baseline gap-sp-2 mb-sp-1">
                                            <span class="badge">{*kind}</span>
                                            <span class="text-xs text-text-faint font-mono">
                                                {rows.len()}" frames"
                                            </span>
                                        </div>
                                        <div class="max-h-[280px] overflow-y-auto">
                                            {rows.iter().map(|f| {
                                                let id = api::i(f, "id").unwrap_or(0);
                                                let when = api::format_timestamp(&api::s(f, "date_obs_utc"));
                                                let exp = api::f(f, "exposure_s").unwrap_or(0.0);
                                                let filter = api::opt_s(f, "filter_name");
                                                let target = api::opt_s(f, "target_name");
                                                let train = api::opt_s(f, "train_name");
                                                view! {
                                                    <div class="flex items-center gap-sp-2 py-sp-1 border-b border-border-base text-sm">
                                                        <span class="text-xs font-mono text-text-faint w-[120px] shrink-0">{when}</span>
                                                        <span class="font-mono text-text-dim w-[52px] shrink-0">
                                                            {api::format_exposure(exp)}
                                                        </span>
                                                        {filter.map(|f| view! { <span class="badge shrink-0">{f}</span> })}
                                                        {target.map(|t| view! { <span class="text-text-dim truncate">{t}</span> })}
                                                        {train.map(|t| view! {
                                                            <span class="text-xs text-text-faint truncate">{t}</span>
                                                        })}
                                                        <button class="btn btn--danger ml-auto shrink-0"
                                                                on:click=move |_| trash(id)>"Delete"</button>
                                                    </div>
                                                }
                                            }).collect_view()}
                                        </div>
                                    </div>
                                })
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
