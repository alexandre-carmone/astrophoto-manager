//! Shared frontend plumbing: the loading state machine, the tab enum, and the
//! handful of presentational pieces used by more than one tab.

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
    /// Where frames come in. Named for what you are doing rather than for the
    /// mechanism: you are not "importing files", you are recording a night.
    Sessions,
    Targets,
    Calibration,
    Gear,
}

impl Tab {
    pub const ALL: [Tab; 5] = [
        Tab::Library,
        Tab::Sessions,
        Tab::Targets,
        Tab::Calibration,
        Tab::Gear,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Tab::Library => "Library",
            Tab::Sessions => "Sessions",
            Tab::Targets => "Targets",
            Tab::Calibration => "Calibration",
            Tab::Gear => "Gear",
        }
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

/// Follow a job's SSE stream into `progress`, closing the previous stream when
/// `job` changes.
///
/// Extracted rather than repeated because three call sites — import, stack and
/// calibrate — need identical behaviour, including the leaked-closure lifetime
/// dance, and a second copy of that is a second chance to get it wrong.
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

/// The counter labels for one kind of job.
///
/// The server publishes every job onto one bus with one set of counter columns,
/// because the shapes really are the same. What differs is what a unit *is* —
/// "42 imported" and "42 masters built" are the same number meaning different
/// things — so the wording lives here rather than in the payload.
struct JobWords {
    title: &'static str,
    unit: &'static str,
    imported: &'static str,
    duplicates: &'static str,
    done_note: Option<&'static str>,
}

fn words_for(kind: &str) -> JobWords {
    match kind {
        "stack" => JobWords {
            title: "Stacking",
            unit: "groups",
            imported: "masters built",
            duplicates: "already built",
            done_note: Some(
                "New masters outrank the raw sets they were built from, so calibration \
                 assignments have been updated — except any you pinned by hand.",
            ),
        },
        "calibrate" => JobWords {
            title: "Calibrating",
            unit: "lights",
            imported: "calibrated",
            duplicates: "already calibrated",
            done_note: Some(
                "Calibrated frames are written alongside the originals, which are never \
                 modified. Download them from the Masters view or the frame detail panel.",
            ),
        },
        _ => JobWords {
            title: "Import progress",
            unit: "files",
            imported: "imported",
            duplicates: "already in library",
            done_note: Some(
                "Thumbnails and star measurements are computed in the background — frames \
                 are browsable immediately and the images fill in as they finish.",
            ),
        },
    }
}

/// Progress for a job of any kind.
#[component]
pub fn ProgressPanel<F>(progress: Value, on_cancel: F) -> impl IntoView
where
    F: Fn(leptos::ev::MouseEvent) + 'static,
{
    let words = words_for(&api::s(&progress, "kind"));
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
                <h2 class="section-title">{words.title}</h2>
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
                <span class="badge">{processed}" / "{total}" "{words.unit}</span>
                <span class="badge text-state-ok">{imported}" "{words.imported}</span>
                {(held > 0).then(|| view! {
                    <span class="badge text-state-warn">{held}" awaiting confirmation"</span>
                })}
                // Imported, but with something to say about them: counted inside
                // `imported` above, so this is a note and not another bucket.
                {(warnings > 0).then(|| view! {
                    <span class="badge text-state-warn">{warnings}" with a warning"</span>
                })}
                {(duplicates > 0).then(|| view! {
                    <span class="badge">{duplicates}" "{words.duplicates}</span>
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

            {(state == "done").then(|| words.done_note.map(|note| view! {
                <p class="mt-sp-3 text-xs text-text-faint">{note}</p>
            }))}
        </div>
    }
}
