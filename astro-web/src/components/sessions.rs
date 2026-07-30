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
//! Frames that disagree with the session are never refused, but the two ways of
//! disagreeing are answered differently. A frame from another night is imported
//! and reported afterwards: a session spanning a weekend is ordinary, and the
//! night changes nothing about how the frame is filed. A frame from another
//! optical train is held and asked about first, because the train decides which
//! calibration masters it will be matched against.
//!
//! Progress arrives over SSE. Each event carries a complete snapshot rather than
//! a delta, so a client that misses events (or reconnects) resynchronises on the
//! next one without any catch-up protocol.

use leptos::prelude::*;
use serde_json::{Value, json};

use crate::api;
use crate::components::calibration::{CalibrateForm, StackForm};
use crate::components::common::{
    Field, Load, ProgressPanel, bump_revision, fetch_into, follow_job,
};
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
    /// What these files are. Empty means "read it from the header", which is
    /// right whenever the header says.
    ///
    /// Unlike the other three this is not in the collapsed overrides panel: it
    /// is the one assertion that decides whether a file can be imported *at
    /// all*, so it sits above the scan and upload controls where you choose
    /// before you pick the files rather than after they were refused.
    frame_type: RwSignal<String>,
}

impl Overrides {
    fn new() -> Self {
        Overrides {
            target: RwSignal::new(String::new()),
            mosaic: RwSignal::new(false),
            panel: RwSignal::new(String::new()),
            frame_type: RwSignal::new(String::new()),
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
        let kind = self.frame_type.get();
        if !kind.is_empty() {
            map.insert("frame_type".into(), json!(kind));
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
        let kind = self.frame_type.get();
        if !kind.is_empty() {
            parts.push(format!("frame_type={kind}"));
        }
        format!("?{}", parts.join("&"))
    }
}

/// The frame types you can assert, and what to call them on a button.
const FRAME_TYPES: [(&str, &str); 6] = [
    ("", "From the header"),
    ("light", "Lights"),
    ("dark", "Darks"),
    ("flat", "Flats"),
    ("bias", "Bias"),
    ("darkflat", "Dark-flats"),
];

/// The same, for a master. No "light": a light is not a master, and offering it
/// would be offering a mistake.
const MASTER_TYPES: [(&str, &str); 5] = [
    ("", "From the header"),
    ("dark", "Dark"),
    ("flat", "Flat"),
    ("bias", "Bias"),
    ("darkflat", "Dark-flat"),
];

/// A row of buttons, one per type, exactly one of them current.
///
/// Buttons rather than a `<select>` because this is the first decision of the
/// import and not an afterthought: every option is visible without opening
/// anything, and choosing one is a single click.
#[component]
fn TypePicker(
    #[prop(into)] options: Vec<(&'static str, &'static str)>,
    selected: RwSignal<String>,
) -> impl IntoView {
    view! {
        <div class="flex flex-wrap gap-sp-1">
            {options.into_iter().map(|(value, label)| {
                let is_current = move || selected.get() == value;
                view! {
                    <button
                        class=move || format!(
                            "btn {}",
                            if is_current() { "btn--primary" } else { "" }
                        )
                        on:click=move |_| selected.set(value.to_string())
                    >{label}</button>
                }
            }).collect_view()}
        </div>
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
    let master_count = api::i(&session, "master_count").unwrap_or(0);

    let counts = [
        ("lights", api::i(&session, "light_count").unwrap_or(0)),
        ("darks", api::i(&session, "dark_count").unwrap_or(0)),
        ("flats", api::i(&session, "flat_count").unwrap_or(0)),
        ("bias", api::i(&session, "bias_count").unwrap_or(0)),
        (
            "dark-flats",
            api::i(&session, "darkflat_count").unwrap_or(0),
        ),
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

            {(frames > 0 || master_count > 0).then(|| view! {
                <div class="mt-sp-3 flex flex-wrap gap-sp-1">
                    {counts.iter().filter(|(_, n)| *n > 0).map(|(label, n)| view! {
                        <span class="badge font-mono">{*n}" "{*label}</span>
                    }).collect_view()}
                    // Set apart from the frame counts, because a master is not a
                    // frame the session holds — it is a file the session uses.
                    {(master_count > 0).then(|| view! {
                        <span class="badge font-mono text-accent">
                            {master_count}" master"{if master_count == 1 { "" } else { "s" }}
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
                        <AddFrames session_id=id session=s.clone() />
                        <SessionMasters session_id=id session=s />
                        <BuildMastersPanel session_id=id />
                        <SessionFields session_id=id />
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
                <h2 class="section-title mb-sp-1">"Add frames to "{title}</h2>
                <p class="text-xs text-text-faint">
                    "Lights, darks, flats, bias and dark-flats all go in here. Everything you add \
                     belongs to this session — nothing is worked out from the dates."
                </p>
            </div>

            <div>
                <label class="text-xs text-text-muted mb-sp-1 block">"What are these files?"</label>
                <TypePicker options=FRAME_TYPES.to_vec() selected=overrides.frame_type />
                <p class="mt-sp-1 text-xs text-text-faint">
                    {move || match overrides.frame_type.get().as_str() {
                        // The default, and the right answer whenever IMAGETYP is
                        // present and understood — which is most of the time.
                        "" => "Each file is classified from its own IMAGETYP. Choose a type \
                               instead when your files carry none — a DSLR conversion, or \
                               anything a script has rewritten — or when the header is simply \
                               wrong.".to_string(),
                        kind => format!(
                            "Every file in this import is filed as {}, whatever its header says.",
                            FRAME_TYPES.iter().find(|(v, _)| *v == kind)
                                .map(|(_, l)| l.to_lowercase())
                                .unwrap_or_else(|| kind.to_string())
                        ),
                    }}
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
/// A night that disagrees with the session's is the usual case: perfectly
/// legitimate — a run spanning a weekend, dawn flats filed with the night
/// before — so the frames are in, and this is the record of it. Nothing to
/// answer, which is why it has no buttons.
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
/// Mixing is legitimate — lights and flats from two trains belong together often
/// enough — but the train decides which calibration masters a frame is matched
/// against, so it is worth a question. Nothing has been written and no file has
/// moved while it is open, so declining is genuinely free.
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
                // Echoes the chosen type, so a wrong choice is caught at the
                // moment of dropping rather than in the results list.
                <div class="text-sm text-text-dim">
                    {move || match overrides.frame_type.get().as_str() {
                        "" => "Drop FITS files here".to_string(),
                        kind => format!(
                            "Drop {} here",
                            FRAME_TYPES.iter().find(|(v, _)| *v == kind)
                                .map(|(_, l)| l.to_lowercase())
                                .unwrap_or_else(|| kind.to_string())
                        ),
                    }}
                </div>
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
                    // A committed item carries an `error` only when it was
                    // imported with a warning, which is exactly the per-file
                    // detail this list exists to show.
                    let problems: Vec<&Value> = list.iter()
                        .filter(|i| match api::s(i, "state").as_str() {
                            "failed" | "skipped" | "held" => true,
                            "committed" => api::opt_s(i, "error").is_some(),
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
                                let err = api::opt_s(i, "error");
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

// ── Masters the session owns ─────────────────────────────────────────────────

/// What the user asserts about a master that was built somewhere else.
///
/// Everything here is optional except by implication: the type is read from
/// `IMAGETYP` when the stacking tool wrote one, and the two flags default to the
/// safe answer. They are separate signals rather than a form struct so the two
/// entry points — a server path and a browser upload — apply identically, the
/// same way [`Overrides`] is shared by the scan and the uploader.
#[derive(Clone, Copy)]
struct MasterForm {
    /// Empty means "read it from the header".
    master_type: RwSignal<String>,
    bias_subtracted: RwSignal<bool>,
    scalable: RwSignal<bool>,
    frames: RwSignal<String>,
    built_by: RwSignal<String>,
    name: RwSignal<String>,
    notes: RwSignal<String>,
}

impl MasterForm {
    fn new() -> Self {
        MasterForm {
            master_type: RwSignal::new(String::new()),
            bias_subtracted: RwSignal::new(false),
            scalable: RwSignal::new(false),
            frames: RwSignal::new(String::new()),
            built_by: RwSignal::new(String::new()),
            name: RwSignal::new(String::new()),
            notes: RwSignal::new(String::new()),
        }
    }

    /// Scaling is only legal once the bias is gone, and only for a dark. The
    /// server refuses the other combinations outright, so the checkbox is
    /// disabled rather than allowed to produce a rejection.
    fn scalable_allowed(self) -> bool {
        self.bias_subtracted.get() && matches!(self.master_type.get().as_str(), "" | "dark")
    }

    fn is_scalable(self) -> bool {
        self.scalable.get() && self.scalable_allowed()
    }

    fn to_json(self, session_id: i64) -> Value {
        let mut map = serde_json::Map::new();
        map.insert("session_id".into(), json!(session_id));
        map.insert(
            "is_bias_subtracted".into(),
            json!(self.bias_subtracted.get()),
        );
        map.insert("is_scalable".into(), json!(self.is_scalable()));
        let kind = self.master_type.get();
        if !kind.is_empty() {
            map.insert("master_type".into(), json!(kind));
        }
        for (key, value) in [
            ("name", self.name.get()),
            ("notes", self.notes.get()),
            ("built_by", self.built_by.get()),
        ] {
            if !value.trim().is_empty() {
                map.insert(key.into(), json!(value.trim()));
            }
        }
        if let Ok(n) = self.frames.get().trim().parse::<i64>() {
            map.insert("source_frame_count".into(), json!(n));
        }
        Value::Object(map)
    }

    fn to_query(self, session_id: i64) -> String {
        let mut parts = vec![
            format!("session_id={session_id}"),
            format!("is_bias_subtracted={}", self.bias_subtracted.get()),
            format!("is_scalable={}", self.is_scalable()),
        ];
        let kind = self.master_type.get();
        if !kind.is_empty() {
            parts.push(format!("master_type={kind}"));
        }
        for (key, value) in [
            ("name", self.name.get()),
            ("notes", self.notes.get()),
            ("built_by", self.built_by.get()),
        ] {
            if !value.trim().is_empty() {
                parts.push(format!("{key}={}", encode(value.trim())));
            }
        }
        if let Ok(n) = self.frames.get().trim().parse::<i64>() {
            parts.push(format!("source_frame_count={n}"));
        }
        format!("?{}", parts.join("&"))
    }
}

/// A one-line description of a master, from the fields that decide whether it
/// will be chosen.
fn master_summary(m: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(e) = api::f(m, "exposure_s").filter(|e| *e > 0.0) {
        parts.push(api::format_exposure(e));
    }
    if let Some(t) = api::f(m, "set_temp_c") {
        parts.push(format!("{t:.0} °C"));
    }
    if let Some(f) = api::opt_s(m, "filter_name") {
        parts.push(f);
    }
    let (bx, by) = (
        api::i(m, "bin_x").unwrap_or(1),
        api::i(m, "bin_y").unwrap_or(1),
    );
    parts.push(format!("bin {bx}×{by}"));
    parts.join(" · ")
}

/// The masters this session owns, and the form that adds one.
///
/// Masters get their own panel rather than joining the frame list because they
/// are not frames: they never went through the ingest, they are not in the
/// trash, and what a user has to say about one — has its bias been removed? may
/// it be scaled? — has no equivalent for a light.
#[component]
fn SessionMasters(session_id: i64, session: Value) -> impl IntoView {
    let form = MasterForm::new();
    let path = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let results = RwSignal::new(Vec::<Value>::new());
    let show_form = RwSignal::new(false);
    // Fetched once for the whole panel rather than per card: the session list is
    // the destination picker for every master here, and every master in the
    // library is a candidate to copy in.
    let sessions = RwSignal::new(Load::<Vec<Value>>::Idle);
    let library_masters = RwSignal::new(Load::<Vec<Value>>::Idle);
    let show_copy_in = RwSignal::new(false);
    let revision = use_context::<RwSignal<u32>>().unwrap_or_else(|| RwSignal::new(0));
    Effect::new(move |_| {
        revision.get();
        fetch_into(sessions, "/api/sessions".to_string());
        fetch_into(library_masters, "/api/calibration/masters".to_string());
    });

    let masters: Vec<Value> = session
        .get("masters")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let has_any = !masters.is_empty();

    let import_path = move |_| {
        let p = path.get().trim().to_string();
        if p.is_empty() {
            return;
        }
        busy.set(true);
        error.set(None);
        results.set(Vec::new());
        let mut body = form.to_json(session_id);
        if let Some(map) = body.as_object_mut() {
            map.insert("path".into(), json!(p));
        }
        leptos::task::spawn_local(async move {
            let outcome =
                api::post_json::<Value>("/api/calibration/masters/import-path", &body).await;
            busy.set(false);
            match outcome {
                Ok(v) => {
                    results.set(
                        v.get("results")
                            .and_then(|r| r.as_array())
                            .cloned()
                            .unwrap_or_default(),
                    );
                    path.set(String::new());
                    bump_revision();
                }
                Err(e) => error.set(Some(e)),
            }
        });
    };

    let upload_files = move |files: web_sys::FileList| {
        let data = match web_sys::FormData::new() {
            Ok(f) => f,
            Err(_) => return,
        };
        for i in 0..files.length() {
            if let Some(file) = files.get(i) {
                let _ = data.append_with_blob_and_filename("files", &file, &file.name());
            }
        }
        busy.set(true);
        error.set(None);
        results.set(Vec::new());

        // Same reasoning as the frame uploader: a browser sends multipart parts
        // in DOM order, so anything after the files would arrive too late.
        let url = format!(
            "/api/calibration/masters/import{}",
            form.to_query(session_id)
        );
        leptos::task::spawn_local(async move {
            let sent = match gloo_net::http::Request::post(&url).body(data) {
                Ok(req) => req.send().await.map_err(|e| e.to_string()),
                Err(e) => Err(e.to_string()),
            };
            busy.set(false);
            match sent {
                Ok(resp) => {
                    if let Ok(v) = resp.json::<Value>().await {
                        results.set(
                            v.get("results")
                                .and_then(|r| r.as_array())
                                .cloned()
                                .unwrap_or_default(),
                        );
                    }
                    bump_revision();
                }
                Err(e) => error.set(Some(e)),
            }
        });
    };

    // Copying, in both directions. A master belongs to one session and cannot be
    // moved out of it — the file lives inside the session's directory and the
    // matcher only ever offers it to that session's lights — so "use this
    // elsewhere" means giving the other session its own copy, and "use somebody
    // else's here" is the same operation seen from the other end.
    let copy_to = move |master_id: i64, target: i64| {
        error.set(None);
        busy.set(true);
        leptos::task::spawn_local(async move {
            let body = json!({ "session_id": target });
            let done = api::post_json::<Value>(
                &format!("/api/calibration/masters/{master_id}/copy"),
                &body,
            )
            .await;
            busy.set(false);
            match done {
                Ok(_) => bump_revision(),
                Err(e) => error.set(Some(e)),
            }
        });
    };

    view! {
        <section class="panel p-sp-4 space-y-sp-4">
            <div class="flex items-baseline gap-sp-3">
                <h2 class="section-title">"Masters"</h2>
                <p class="text-xs text-text-faint flex-1">
                    "Already-built master darks, flats and bias — from Siril, WBPP, NINA or an \
                     older season. They calibrate this session's lights exactly like a master \
                     built here would."
                </p>
                <button class="btn shrink-0" on:click=move |_| show_copy_in.update(|v| *v = !*v)>
                    {move || if show_copy_in.get() { "Cancel" } else { "Copy one in" }}
                </button>
                <button class="btn shrink-0" on:click=move |_| show_form.update(|v| *v = !*v)>
                    {move || if show_form.get() { "Cancel" } else { "Add a master" }}
                </button>
            </div>

            {move || show_copy_in.get().then(|| view! {
                <CopyInPanel
                    this_session=session_id
                    masters=library_masters
                    on_copy=move |master_id| copy_to(master_id, session_id)
                />
            })}

            {move || error.get().map(|e| view! {
                <div class="text-sm text-state-err">{e}</div>
            })}

            {move || show_form.get().then(|| view! {
                <div class="border border-border-base rounded-lg p-sp-4 space-y-sp-4">
                    <div>
                        <label class="text-xs text-text-muted mb-sp-1 block">
                            "Which kind of master?"
                        </label>
                        <TypePicker options=MASTER_TYPES.to_vec() selected=form.master_type />
                        <p class="mt-sp-1 text-xs text-text-faint">
                            <span class="font-mono">"Master Dark"</span>", "
                            <span class="font-mono">"MASTERFLAT"</span>" and the plain type \
                             names are all understood, so the default is usually right. \
                             Choose one when the header says nothing useful."
                        </p>
                    </div>

                    <div class="grid gap-sp-4" style="grid-template-columns: 1fr 1fr">
                        <div>
                            <label class="text-xs text-text-muted mb-sp-1 block">
                                "Frames stacked into it"
                            </label>
                            <input
                                class="input"
                                type="number"
                                min="1"
                                placeholder="from the header, if it recorded one"
                                prop:value=move || form.frames.get()
                                on:input=move |ev| form.frames.set(event_target_value(&ev))
                            />
                            <p class="mt-sp-1 text-xs text-text-faint">
                                "The matcher scores a master with an unknown count as a thin set, \
                                 so it is worth filling in when the header lost it."
                            </p>
                        </div>

                        <div>
                            <label class="text-xs text-text-muted mb-sp-1 block">"Built by"</label>
                            <input
                                class="input"
                                placeholder="siril, pixinsight, wbpp, nina…"
                                prop:value=move || form.built_by.get()
                                on:input=move |ev| form.built_by.set(event_target_value(&ev))
                            />
                            <p class="mt-sp-1 text-xs text-text-faint">
                                "Recorded as the master's provenance, so a rebuild years from now \
                                 knows what produced this one."
                            </p>
                        </div>
                    </div>

                    <label class="flex items-start gap-sp-2 cursor-pointer">
                        <input
                            type="checkbox"
                            class="mt-[3px]"
                            prop:checked=move || form.bias_subtracted.get()
                            on:change=move |ev| form.bias_subtracted.set(event_target_checked(&ev))
                        />
                        <span class="text-sm text-text-dim">
                            "Its bias has already been subtracted"
                            <span class="block text-xs text-text-faint">
                                "Nothing in a FITS header records this reliably, so only you know. \
                                 Most tools do subtract the bias when building a master dark; \
                                 leave it off if you are not sure, since the only thing it \
                                 unlocks is exposure scaling."
                            </span>
                        </span>
                    </label>

                    <label class=move || format!(
                        "flex items-start gap-sp-2 {}",
                        if form.scalable_allowed() { "cursor-pointer" } else { "opacity-50" }
                    )>
                        <input
                            type="checkbox"
                            class="mt-[3px]"
                            disabled=move || !form.scalable_allowed()
                            prop:checked=move || form.is_scalable()
                            on:change=move |ev| form.scalable.set(event_target_checked(&ev))
                        />
                        <span class="text-sm text-text-dim">
                            "It may be scaled to other exposures"
                            <span class="block text-xs text-text-faint">
                                "Darks only, and only once the bias is gone: scaling a master that \
                                 still holds its bias pedestal scales the pedestal too, which \
                                 produces a plausible frame rather than an error."
                            </span>
                        </span>
                    </label>

                    <div>
                        <label class="text-xs text-text-muted mb-sp-1 block">"Name"</label>
                        <input
                            class="input"
                            placeholder="optional — e.g. 300s dark library 2026"
                            prop:value=move || form.name.get()
                            on:input=move |ev| form.name.set(event_target_value(&ev))
                        />
                    </div>

                    <div>
                        <label class="text-xs text-text-muted mb-sp-1 block">"Notes"</label>
                        <textarea
                            class="input min-h-[54px]"
                            placeholder="anything worth remembering about how it was built"
                            prop:value=move || form.notes.get()
                            on:input=move |ev| form.notes.set(event_target_value(&ev))
                        />
                    </div>

                    <div class="border-t border-border-base pt-sp-3">
                        <label class="text-xs text-text-muted mb-sp-1 block">
                            "Path to the file on the server"
                        </label>
                        <div class="flex gap-sp-2">
                            <input
                                class="input"
                                placeholder="/home/you/Masters/master_dark_300s.fit"
                                prop:value=move || path.get()
                                on:input=move |ev| path.set(event_target_value(&ev))
                            />
                            <button
                                class="btn btn--primary shrink-0"
                                disabled=move || busy.get() || path.get().trim().is_empty()
                                on:click=import_path
                            >{move || if busy.get() { "Importing…" } else { "Import" }}</button>
                        </div>
                        <p class="mt-sp-1 text-xs text-text-faint">
                            "The file is copied into the library and your original is left where \
                             it is. Prefer this to the uploader — a 32-bit master is easily a \
                             quarter of a gigabyte."
                        </p>
                    </div>

                    <div>
                        <label class="text-xs text-text-muted mb-sp-1 block">"Or upload it"</label>
                        <label class="btn inline-flex cursor-pointer">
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
                </div>
            })}

            {move || {
                let list = results.get();
                (!list.is_empty()).then(|| view! {
                    <div class="space-y-sp-2">
                        {list.iter().map(|r| {
                            let outcome = api::s(r, "outcome");
                            let color = match outcome.as_str() {
                                "imported" => "text-state-ok",
                                "duplicate" => "text-text-muted",
                                _ => "text-state-err",
                            };
                            let detail = api::opt_s(r, "detail");
                            // Warnings are the point of the import report: none
                            // of them stop the master being filed, and every one
                            // of them is a reason it might never be chosen.
                            let warnings: Vec<String> = r.get("warnings")
                                .and_then(|w| w.as_array())
                                .map(|w| w.iter().filter_map(|s| s.as_str().map(String::from)).collect())
                                .unwrap_or_default();
                            view! {
                                <div class="text-sm">
                                    <div class="flex items-baseline gap-sp-2">
                                        <span class=format!("badge {color}")>{outcome}</span>
                                        <span class="text-text-dim truncate">{api::s(r, "file")}</span>
                                        {detail.map(|d| view! {
                                            <span class="text-xs text-text-faint">{d}</span>
                                        })}
                                    </div>
                                    {(!warnings.is_empty()).then(|| view! {
                                        <ul class="mt-sp-1 ml-sp-4 space-y-sp-1">
                                            {warnings.iter().map(|w| view! {
                                                <li class="text-xs text-state-warn">"— "{w.clone()}</li>
                                            }).collect_view()}
                                        </ul>
                                    })}
                                </div>
                            }
                        }).collect_view()}
                    </div>
                })
            }}

            {if !has_any {
                view! {
                    <div class="text-sm text-text-faint">
                        "None yet. Calibration is session-owned, so this session's lights are \
                         calibrated with its own sets and masters only — build them below, or \
                         copy another session's master in."
                    </div>
                }.into_any()
            } else {
                view! {
                    <div class="grid gap-sp-3"
                         style="grid-template-columns: repeat(auto-fill, minmax(300px, 1fr))">
                        {masters.iter().map(|m| {
                            let id = api::i(m, "id").unwrap_or(0);
                            let kind = api::s(m, "master_type");
                            let name = api::opt_s(m, "name");
                            let retired = api::b(m, "is_retired");
                            let hash = api::s(m, "content_hash");
                            let used_by = api::i(m, "used_by_count").unwrap_or(0);
                            let sources = api::i(m, "source_frame_count");
                            let built_by = api::s(m, "built_by");
                            let summary = master_summary(m);
                            let train = api::opt_s(m, "train_name");
                            let bias_subtracted = api::b(m, "is_bias_subtracted");
                            let scalable = api::b(m, "is_scalable");
                            let copied_from = api::i(m, "copied_from_master_id");

                            view! {
                                <div class=format!("panel p-sp-3 {}",
                                    if retired { "opacity-50" } else { "" })>
                                    <div class="flex items-start gap-sp-3">
                                        // Keyed by content hash like a frame's,
                                        // so a master flat's dust motes are
                                        // visible without opening the file.
                                        <img
                                            class="w-[64px] h-[64px] object-cover rounded shrink-0 bg-surface-sunk"
                                            src=format!("/api/thumb/{hash}")
                                            alt=""
                                            loading="lazy"
                                        />
                                        <div class="min-w-0 flex-1">
                                            <div class="flex items-center justify-between gap-sp-2">
                                                <span class="text-sm text-text truncate">
                                                    {name.unwrap_or_else(|| format!("Master {kind}"))}
                                                </span>
                                                <span class="badge text-accent shrink-0">{kind}</span>
                                            </div>
                                            <div class="mt-sp-1 text-xs text-text-muted truncate">
                                                {summary}
                                            </div>
                                            <div class="text-xs text-text-faint truncate">
                                                {train.unwrap_or_else(|| api::s(m, "camera_name"))}
                                            </div>
                                        </div>
                                    </div>

                                    <div class="mt-sp-2 flex flex-wrap gap-sp-1">
                                        {sources.map(|n| view! { <span class="badge">{n}" frames"</span> })}
                                        {bias_subtracted.then(|| view! {
                                            <span class="badge text-state-ok">"bias subtracted"</span>
                                        })}
                                        {scalable.then(|| view! {
                                            <span class="badge text-state-ok">"scalable"</span>
                                        })}
                                        {retired.then(|| view! {
                                            <span class="badge text-state-warn">"retired"</span>
                                        })}
                                        // Provenance worth seeing at a glance: the
                                        // pixels were built for another night.
                                        {copied_from.map(|src| view! {
                                            <span class="badge" title="copied from another session's master">
                                                "copy of #"{src}
                                            </span>
                                        })}
                                    </div>

                                    <div class="mt-sp-2 text-xs text-text-muted">
                                        {if used_by > 0 {
                                            format!("used by {used_by} calibrated frames")
                                        } else {
                                            "not used yet".to_string()
                                        }}
                                        " · "{built_by}
                                    </div>

                                    <div class="mt-sp-3 flex items-center gap-sp-2">
                                        <a class="btn" href=format!("/api/calibration/masters/{id}/file")
                                           download=true>"Download"</a>
                                        <CopyToSession
                                            master_id=id
                                            this_session=session_id
                                            sessions=sessions
                                            on_copy=copy_to
                                        />
                                    </div>
                                </div>
                            }
                        }).collect_view()}
                    </div>
                }.into_any()
            }}
        </section>
    }
}

// ── Taking the session away ──────────────────────────────────────────────────

/// One ZIP holding the night: the frames, the masters it owns, and a manifest of
/// everything the database knows that the FITS files do not.
///
/// The size is fetched before the button is offered rather than after it is
/// pressed. A session is routinely tens of gigabytes, and "142 files · 8.4 GiB"
/// is the difference between a decision and a surprise.
/// One line naming a session, for a picker: its name, or its night, or its id.
fn session_label(s: &Value) -> String {
    let id = api::i(s, "id").unwrap_or(0);
    match (api::opt_s(s, "name"), api::opt_s(s, "night_of")) {
        (Some(name), Some(night)) => format!("{name} · {night}"),
        (Some(name), None) => name,
        (None, Some(night)) => night,
        (None, None) => format!("session #{id}"),
    }
}

/// Copy this master into another session.
///
/// A select rather than a "move" button, because there is nothing to move: the
/// master stays here and the chosen session gets its own file. One change of the
/// select does it, and the select resets — a copy is additive and undone by
/// deleting it, so a confirmation step would cost more than the mistake.
#[component]
fn CopyToSession<F>(
    master_id: i64,
    this_session: i64,
    sessions: RwSignal<Load<Vec<Value>>>,
    on_copy: F,
) -> impl IntoView
where
    F: Fn(i64, i64) + Copy + Send + Sync + 'static,
{
    let choice = RwSignal::new(String::new());
    view! {
        <select
            class="input ml-auto max-w-[190px]"
            title="give another session its own copy of this master"
            prop:value=move || choice.get()
            on:change=move |ev| {
                let value = event_target_value(&ev);
                if let Ok(target) = value.parse::<i64>() {
                    on_copy(master_id, target);
                }
                // Back to the prompt: the select is an action, not a setting.
                choice.set(String::new());
            }
        >
            <option value="">"Copy to session…"</option>
            {move || sessions.get().ready().map(|list| {
                list.iter()
                    .filter(|s| api::i(s, "id") != Some(this_session))
                    .map(|s| view! {
                        <option value=api::i(s, "id").unwrap_or(0).to_string()>
                            {session_label(s)}
                        </option>
                    })
                    .collect_view()
            })}
        </select>
    }
}

/// Pick a master from another session and copy it here.
///
/// The other end of [`CopyToSession`], and the one people reach for: you are
/// looking at tonight's session, you never shot bias, and last month's master bias
/// is right there. What arrives is a copy — a file of this session's own, with the
/// source master recorded in its header — because a master serves one session and
/// the matcher refuses everybody else's.
#[component]
fn CopyInPanel<F>(
    this_session: i64,
    masters: RwSignal<Load<Vec<Value>>>,
    on_copy: F,
) -> impl IntoView
where
    F: Fn(i64) + Copy + Send + Sync + 'static,
{
    view! {
        <div class="border border-border-base rounded-lg p-sp-4 space-y-sp-2">
            <p class="text-xs text-text-faint">
                "Masters owned by other sessions. Copying one gives this session its own \
                 file with the same pixels — the original stays where it is, and the copy \
                 records which master it came from."
            </p>
            {move || match masters.get() {
                Load::Ready(list) => {
                    let others: Vec<Value> = list
                        .into_iter()
                        .filter(|m| {
                            api::i(m, "session_id") != Some(this_session)
                                && !api::b(m, "is_retired")
                        })
                        .collect();
                    if others.is_empty() {
                        return view! {
                            <div class="text-sm text-text-faint">
                                "No other session has a master to copy."
                            </div>
                        }.into_any();
                    }
                    view! {
                        <div class="space-y-sp-1 max-h-[280px] overflow-y-auto">
                            {others.iter().map(|m| {
                                let id = api::i(m, "id").unwrap_or(0);
                                let kind = api::s(m, "master_type");
                                let owner = api::opt_s(m, "session_name")
                                    .or_else(|| api::opt_s(m, "session_night"))
                                    .or_else(|| api::i(m, "session_id").map(|i| format!("session #{i}")))
                                    .unwrap_or_else(|| "no session".to_string());
                                let summary = master_summary(m);
                                let name = api::opt_s(m, "name");
                                view! {
                                    <div class="flex items-center gap-sp-2 text-sm">
                                        <span class="badge text-accent shrink-0">{kind.clone()}</span>
                                        <span class="text-text-dim truncate">
                                            {name.unwrap_or_else(|| format!("Master {kind}"))}
                                        </span>
                                        <span class="text-xs text-text-faint truncate flex-1">
                                            {summary}" · "{owner}
                                        </span>
                                        <button class="btn shrink-0"
                                                on:click=move |_| on_copy(id)>"Copy here"</button>
                                    </div>
                                }
                            }).collect_view()}
                        </div>
                    }.into_any()
                }
                Load::Failed(e) => view! {
                    <div class="text-sm text-state-err">{e}</div>
                }.into_any(),
                _ => view! {
                    <div class="text-sm text-text-faint">"Loading…"</div>
                }.into_any(),
            }}
        </div>
    }
}

/// The two steps that turn a night's files into calibrated lights, without
/// leaving the session: build its masters, then apply them.
///
/// Both forms are the Calibration tab's, reused rather than reimplemented — the
/// parameters are what decide what a master *is* and what calibration does to a
/// light, and a second copy of them would drift. All this panel changes is the
/// scope: this session's calibration sets, and this session's lights.
///
/// They sit side by side in the order they are done, because the second only
/// works after the first. Stacking re-runs the matcher when it finishes, so by
/// the time a build reports "done" the lights already know which masters they
/// have, and the calibrate form's plan — *"42 of 60 lights ready"* — updates on
/// its own.
///
/// Collapsed until asked for: they are tall forms, and most visits to a session
/// are not building anything.
#[component]
fn BuildMastersPanel(session_id: i64) -> impl IntoView {
    let open = RwSignal::new(false);
    // The tab's per-group "Stack" preselection has no meaning here; the scope is
    // always the session. The signal exists only to satisfy the shared form.
    let no_group = RwSignal::new(None::<i64>);

    view! {
        <section class="space-y-sp-3">
            {move || (!open.get()).then(|| view! {
                <div class="panel p-sp-4 flex items-baseline gap-sp-3">
                    <h2 class="section-title">"Build & calibrate"</h2>
                    <p class="text-xs text-text-faint flex-1">
                        "Stack this session's bias, darks and flats into masters, then apply \
                         them to its lights — with the usual combine, rejection, scaling and \
                         cosmetic settings."
                    </p>
                    <button class="btn btn--primary shrink-0" on:click=move |_| open.set(true)>
                        "Build & calibrate"
                    </button>
                </div>
            })}
            {move || open.get().then(|| view! {
                <>
                    <div class="grid gap-sp-4"
                         style="grid-template-columns: repeat(auto-fit, minmax(420px, 1fr))">
                        <StackForm preselected_group=no_group session_id=session_id />
                        <CalibrateForm session_id=session_id />
                    </div>
                    <button class="btn" on:click=move |_| open.set(false)>"Hide"</button>
                </>
            })}
        </section>
    }
}

#[component]
fn ExportPanel(session_id: i64) -> impl IntoView {
    let frames = RwSignal::new(true);
    let masters = RwSignal::new(true);
    let calibrated = RwSignal::new(false);
    let compress = RwSignal::new(false);
    let plan = RwSignal::new(Load::<Value>::Idle);

    let query = move || {
        format!(
            "frames={}&masters={}&calibrated={}&compress={}",
            frames.get(),
            masters.get(),
            calibrated.get(),
            compress.get()
        )
    };

    // "The calibrated lights, ready to stack" is the second thing anyone wants
    // out of a session, and reaching it means unticking two boxes and ticking a
    // third — three chances to download fifty gigabytes by accident.
    let calibrated_only = move |_| {
        frames.set(false);
        masters.set(false);
        calibrated.set(true);
    };

    // Re-planning on every toggle keeps the size and the link telling the same
    // story: the link carries exactly the options the estimate was made with.
    Effect::new(move |_| {
        fetch_into(
            plan,
            format!("/api/sessions/{session_id}/export/plan?{}", query()),
        );
    });

    view! {
        <section class="panel p-sp-4">
            <h2 class="section-title">"Export"</h2>
            <p class="mt-sp-1 text-xs text-text-faint">
                "One zip: whichever of the categories below you keep, in the session's own \
                 folder tree, plus a manifest.json holding the site, the conditions and every \
                 frame's metadata. The download streams — nothing is written to the library \
                 first."
            </p>

            <div class="mt-sp-3">
                <button class="btn" on:click=calibrated_only>
                    "Calibrated lights only"
                </button>
            </div>

            <div class="mt-sp-3 space-y-sp-2">
                <label class="flex items-start gap-sp-2 cursor-pointer">
                    <input
                        type="checkbox"
                        class="mt-[3px]"
                        prop:checked=move || frames.get()
                        on:change=move |ev| frames.set(event_target_checked(&ev))
                    />
                    <span class="text-sm text-text-dim">
                        "Include the frames as acquired"
                        <span class="block text-xs text-text-faint">
                            "The lights, flats, darks and bias this night produced. Untick to \
                             take away only what was built from them; the manifest still \
                             describes every frame either way."
                        </span>
                    </span>
                </label>

                <label class="flex items-start gap-sp-2 cursor-pointer">
                    <input
                        type="checkbox"
                        class="mt-[3px]"
                        prop:checked=move || masters.get()
                        on:change=move |ev| masters.set(event_target_checked(&ev))
                    />
                    <span class="text-sm text-text-dim">
                        "Include the master calibration frames this session owns"
                        <span class="block text-xs text-text-faint">
                            "They live outside the session folder because they are shared, so a \
                             plain copy of the tree would leave them behind."
                        </span>
                    </span>
                </label>

                <label class="flex items-start gap-sp-2 cursor-pointer">
                    <input
                        type="checkbox"
                        class="mt-[3px]"
                        prop:checked=move || calibrated.get()
                        on:change=move |ev| calibrated.set(event_target_checked(&ev))
                    />
                    <span class="text-sm text-text-dim">
                        "Include the calibrated lights"
                        <span class="block text-xs text-text-faint">
                            "Off by default: they are derived from what is already in the \
                             archive, and they roughly double its size."
                        </span>
                    </span>
                </label>

                <label class="flex items-start gap-sp-2 cursor-pointer">
                    <input
                        type="checkbox"
                        class="mt-[3px]"
                        prop:checked=move || compress.get()
                        on:change=move |ev| compress.set(event_target_checked(&ev))
                    />
                    <span class="text-sm text-text-dim">
                        "Compress"
                        <span class="block text-xs text-text-faint">
                            "Off by default. FITS from a cooled sensor barely compresses, so \
                             this usually buys a long wait and a few percent."
                        </span>
                    </span>
                </label>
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
                // The server's refusal is the whole message — "this session holds
                // no file that could be found on disk" needs no rewording.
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
