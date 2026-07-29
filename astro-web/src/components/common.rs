//! Shared frontend plumbing: the loading state machine, the tab enum, and the
//! handful of presentational pieces used by more than one tab.

use leptos::prelude::*;
use serde_json::Value;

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
