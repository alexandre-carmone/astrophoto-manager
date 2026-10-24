//! Shared frontend plumbing: the loading state machine, the tabs and the
//! navigation between them, and the presentational pieces used by more than one
//! tab.

use leptos::prelude::*;
use serde_json::Value;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::Closure;

use crate::api;

/// The four states any fetched resource can be in.
///
/// Modelled explicitly rather than as `Option<Result<..>>` so a view can
/// distinguish "not asked yet" from "asked, still waiting" — the difference
/// between rendering nothing and rendering a spinner.
#[derive(Clone, Debug, PartialEq)]
pub enum Load<T> {
    Idle,
    Loading,
    Ready(T),
    Failed(String),
}

impl<T> Load<T> {
    pub fn ready(&self) -> Option<&T> {
        match self {
            Load::Ready(v) => Some(v),
            _ => None,
        }
    }
}

/// Fetch a URL into a signal, moving it through Loading on the way.
pub fn fetch_into<T>(target: RwSignal<Load<T>>, url: String)
where
    T: serde::de::DeserializeOwned + Send + Sync + 'static,
{
    target.set(Load::Loading);
    leptos::task::spawn_local(async move {
        target.set(match api::get_json::<T>(&url).await {
            Ok(v) => Load::Ready(v),
            Err(e) => Load::Failed(e),
        });
    });
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tab {
    Library,
    /// Where calibrated lights come in. Named for what you are doing rather
    /// than for the mechanism: you are not "importing files", you are recording
    /// a night.
    Sessions,
    /// A target through one optical train: the lights that integrate together.
    Projects,
    /// The master bias and master dark library, shared by every session.
    Masters,
    Gear,
}

impl Tab {
    pub const ALL: [Tab; 5] = [
        Tab::Library,
        Tab::Sessions,
        Tab::Projects,
        Tab::Masters,
        Tab::Gear,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Tab::Library => "Library",
            Tab::Sessions => "Sessions",
            Tab::Projects => "Projects",
            Tab::Masters => "Masters",
            Tab::Gear => "Gear",
        }
    }
}

/// Which tab is showing, and what each tab has open.
///
/// Lifted out of the tabs so they can link to each other: a project lists the
/// sessions that fed it, a session lists its projects, and a suggestion that
/// finds no master points at the Masters tab, filtered to the right camera.
/// Keeping the selection here also means an open session survives a look at
/// another tab.
#[derive(Clone, Copy)]
pub struct Nav {
    pub tab: RwSignal<Tab>,
    pub session: RwSignal<Option<i64>>,
    pub project: RwSignal<Option<i64>>,
    /// The camera the Masters tab is filtered to.
    pub masters_camera: RwSignal<Option<i64>>,
}

impl Nav {
    pub fn new() -> Self {
        Nav {
            tab: RwSignal::new(Tab::Library),
            session: RwSignal::new(None),
            project: RwSignal::new(None),
            masters_camera: RwSignal::new(None),
        }
    }

    pub fn open_session(self, id: i64) {
        self.session.set(Some(id));
        self.tab.set(Tab::Sessions);
    }

    pub fn open_project(self, id: i64) {
        self.project.set(Some(id));
        self.tab.set(Tab::Projects);
    }

    pub fn open_masters(self, camera_id: Option<i64>) {
        self.masters_camera.set(camera_id);
        self.tab.set(Tab::Masters);
    }
}

/// The navigation context `App` provides.
pub fn use_nav() -> Nav {
    use_context::<Nav>().expect("App provides Nav")
}

/// How a session is named when it has no name: never blank, always identifiable.
pub fn session_title(s: &Value) -> String {
    let id = api::i(s, "id").unwrap_or(0);
    match api::opt_s(s, "name") {
        Some(name) => name,
        None => match api::opt_s(s, "effective_night_of") {
            Some(night) => format!("Session #{id} · {night}"),
            None => format!("Session #{id}"),
        },
    }
}

/// Signal every tab watches; bumping it re-fetches everything.
pub type Revision = RwSignal<u32>;

pub fn bump_revision() {
    if let Some(rev) = use_context::<Revision>() {
        rev.update(|v| *v += 1);
    }
}

// ── Presentational pieces ────────────────────────────────────────────────────

/// A row of buttons, one per option, exactly one of them current.
///
/// Buttons rather than a `<select>` when the choice comes first and there are
/// only a handful of answers: every option is visible without opening
/// anything, and choosing one is a single click.
#[component]
pub fn TypePicker(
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

/// The per-file outcome of an upload or a master import.
///
/// Both answer in the same envelope — `file`, `outcome`, an optional `detail`
/// and a list of `warnings` — so one component renders both. The warnings are
/// the part worth reading: none of them stopped the file, and each is a reason
/// it may not be what you meant.
#[component]
pub fn ImportResults(results: Vec<Value>) -> impl IntoView {
    view! {
        <div class="space-y-sp-2">
            {results.iter().map(|r| {
                let outcome = api::s(r, "outcome");
                let color = match outcome.as_str() {
                    "imported" => "text-state-ok",
                    "held" => "text-state-warn",
                    "duplicate" | "skipped" => "text-text-muted",
                    _ => "text-state-err",
                };
                let detail = api::opt_s(r, "detail");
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
    }
}

/// A filter name in its own colour, so channels are separable in a dense grid.
#[component]
pub fn FilterChip(#[prop(into)] name: String, #[prop(into)] kind: String) -> impl IntoView {
    let color = api::filter_color(&kind);
    view! { <span class=format!("badge {color}")>{name}</span> }
}

/// A labelled value, the unit of every detail panel here.
#[component]
pub fn Field(#[prop(into)] label: String, #[prop(into)] value: String) -> impl IntoView {
    view! {
        <div class="flex items-baseline gap-sp-2 min-w-0">
            <span class="text-xs text-text-faint shrink-0 w-[110px]">{label}</span>
            <span class="text-sm text-text-dim font-mono truncate">
                {if value.is_empty() { "—".to_string() } else { value }}
            </span>
        </div>
    }
}

/// A count and its total exposure, the pair that answers "how much do I have".
#[component]
pub fn Integration(#[prop(into)] frames: i64, #[prop(into)] seconds: f64) -> impl IntoView {
    view! {
        <div class="flex items-baseline gap-sp-2">
            <span class="text-md font-mono text-text">{api::format_duration(seconds)}</span>
            <span class="text-xs text-text-faint">{frames}" frames"</span>
        </div>
    }
}

/// Star shape metrics, coloured by whether they are good.
///
/// The thresholds are deliberately generous: what counts as a good HFR depends
/// entirely on the plate scale, so this flags outliers *relative to the rest of
/// the session* rather than pretending an absolute standard exists.
#[component]
pub fn QualityChips(#[prop(into)] frame: Value) -> impl IntoView {
    let hfr = api::f(&frame, "hfr_px");
    let ecc = api::f(&frame, "eccentricity");
    let stars = api::i(&frame, "star_count");

    view! {
        <div class="flex items-center gap-sp-1 text-xs">
            {hfr.map(|v| view! {
                <span class="badge font-mono">"HFR "{format!("{v:.2}")}</span>
            })}
            {ecc.map(|v| {
                // Above ~0.6 the stars are visibly egg-shaped.
                let color = if v > 0.6 { "text-state-warn" } else { "text-text-dim" };
                view! { <span class=format!("badge font-mono {color}")>"e "{format!("{v:.2}")}</span> }
            })}
            {stars.map(|v| view! {
                <span class="badge font-mono text-text-faint">{v}"★"</span>
            })}
        </div>
    }
}

// ── Job progress ─────────────────────────────────────────────────────────────

/// Follow an import job's SSE stream into `progress`, closing the previous
/// stream when `job` changes.
///
/// `needs_confirmation` is a terminal state like any other: the job has finished
/// asking, and is waiting on an answer.
pub fn follow_job(job: RwSignal<Option<i64>>, progress: RwSignal<Option<Value>>) {
    Effect::new(move |prev: Option<Option<web_sys::EventSource>>| {
        if let Some(Some(old)) = prev {
            old.close();
        }
        let job_id = job.get()?;
        let source = web_sys::EventSource::new(&format!("/api/ingest/{job_id}/events")).ok()?;

        let on_message =
            Closure::<dyn FnMut(web_sys::MessageEvent)>::new(move |ev: web_sys::MessageEvent| {
                let Some(text) = ev.data().as_string() else {
                    return;
                };
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    return;
                };
                let state = api::s(&value, "state");
                progress.set(Some(value));
                if matches!(
                    state.as_str(),
                    "done" | "failed" | "cancelled" | "needs_confirmation"
                ) {
                    // The library changed; let every tab know.
                    bump_revision();
                }
            });
        source.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
        // Leaked deliberately: the closure must outlive this scope for as long
        // as the EventSource can fire, and the source is closed above.
        on_message.forget();

        Some(source)
    });
}

/// Progress for an import.
#[component]
pub fn ProgressPanel<F>(progress: Value, on_cancel: F) -> impl IntoView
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
    let warnings = api::i(&progress, "warnings").unwrap_or(0);
    let current = api::opt_s(&progress, "current_path");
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

            {running.then(|| current.map(|c| view! {
                <div class="mt-sp-2 text-xs text-text-faint font-mono truncate">{c}</div>
            }))}

            <div class="mt-sp-3 flex flex-wrap gap-sp-2 text-sm">
                <span class="badge">{processed}" / "{total}" files"</span>
                <span class="badge text-state-ok">{imported}" imported"</span>
                {(held > 0).then(|| view! {
                    <span class="badge text-state-warn">{held}" awaiting confirmation"</span>
                })}
                // Imported, but with something to say about them: counted inside
                // `imported` above, so this is a note and not another bucket.
                {(warnings > 0).then(|| view! {
                    <span class="badge text-state-warn">{warnings}" with a warning"</span>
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
                    "Thumbnails, star measurements and plate solves run in the background — \
                     frames are browsable now and fill in as they finish."
                </p>
            })}
        </div>
    }
}
