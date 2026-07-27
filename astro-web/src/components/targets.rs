//! The targets tab: integration totals per target, broken down by panel and
//! filter.
//!
//! This is the planning view — "what do I still need on this object" — so the
//! per-filter breakdown is the point, not decoration.

use leptos::prelude::*;
use serde_json::Value;

use crate::api;
use crate::components::common::{Integration, Load, fetch_into};

#[component]
pub fn TargetsTab() -> impl IntoView {
    let targets = RwSignal::new(Load::<Vec<Value>>::Idle);
    let integration = RwSignal::new(Load::<Vec<Value>>::Idle);
    let selected = RwSignal::new(None::<i64>);
    let revision = use_context::<RwSignal<u32>>().unwrap_or_else(|| RwSignal::new(0));

    Effect::new(move |_| {
        revision.get();
        fetch_into(targets, "/api/targets".to_string());
        fetch_into(integration, "/api/stats/integration".to_string());
    });

    view! {
        <div class="h-full flex min-h-0">
            <div class="flex-1 min-w-0 overflow-y-auto p-sp-4">
                {move || match targets.get() {
                    Load::Ready(list) if list.is_empty() => view! {
                        <div class="text-sm text-text-faint">
                            "No targets yet — import some light frames to get started."
                        </div>
                    }.into_any(),
                    Load::Ready(list) => view! {
                        <div class="grid gap-sp-3"
                             style="grid-template-columns: repeat(auto-fill, minmax(320px, 1fr))">
                            {list.into_iter().map(|t| view! {
                                <TargetCard target=t selected=selected integration=integration />
                            }).collect_view()}
                        </div>
                    }.into_any(),
                    Load::Failed(e) => view! {
                        <div class="text-sm text-state-err">{e}</div>
                    }.into_any(),
                    _ => view! { <div class="text-sm text-text-faint">"Loading…"</div> }.into_any(),
                }}
            </div>

            {move || selected.get().map(|id| view! {
                <PanelPanel target_id=id selected=selected integration=integration />
            })}
        </div>
    }
}

#[component]
fn TargetCard(
    target: Value,
    selected: RwSignal<Option<i64>>,
    integration: RwSignal<Load<Vec<Value>>>,
) -> impl IntoView {
    let id = api::i(&target, "id").unwrap_or(0);
    let name = api::s(&target, "name");
    let lights = api::i(&target, "light_count").unwrap_or(0);
    let exposure = api::f(&target, "total_exposure_s").unwrap_or(0.0);
    let panels = api::i(&target, "panel_count").unwrap_or(0);
    let last = api::opt_s(&target, "last_obs_utc").map(|d| api::date_of(&d));

    view! {
        <button
            class=move || format!("panel p-sp-3 text-left w-full hover:border-border-strong transition-colors duration-fast {}",
                if selected.get() == Some(id) { "border-border-accent" } else { "" })
            on:click=move |_| selected.set(Some(id))
        >
            <div class="flex items-start justify-between gap-sp-2">
                <span class="text-lg text-text">{name}</span>
                // Only call it a mosaic when there is more than one panel, so the
                // label means something.
                {(panels > 1).then(|| view! {
                    <span class="badge text-accent">{panels}" panels"</span>
                })}
            </div>
            <div class="mt-sp-2">
                <Integration frames=lights seconds=exposure />
            </div>
            <div class="mt-sp-2">
                <FilterBreakdown target_id=id integration=integration />
            </div>
            {last.map(|d| view! {
                <div class="mt-sp-2 text-xs text-text-faint">"Last imaged "{d}</div>
            })}
        </button>
    }
}

/// Per-filter integration bar for one target.
///
/// The bar widths are relative to the largest channel, which is what makes an
/// unbalanced LRGB or SHO set visible instantly.
#[component]
fn FilterBreakdown(target_id: i64, integration: RwSignal<Load<Vec<Value>>>) -> impl IntoView {
    view! {
        {move || {
            let rows: Vec<Value> = integration.get().ready()
                .map(|all| all.iter()
                    .filter(|r| api::i(r, "target_id") == Some(target_id))
                    .cloned()
                    .collect())
                .unwrap_or_default();
            if rows.is_empty() {
                return ().into_any();
            }

            // Aggregate across panels: this card is about the target overall.
            let mut by_filter: Vec<(String, f64)> = Vec::new();
            for r in &rows {
                let name = api::opt_s(r, "filter_name").unwrap_or_else(|| "—".into());
                let secs = api::f(r, "kept_exposure_s").unwrap_or(0.0);
                match by_filter.iter_mut().find(|(n, _)| *n == name) {
                    Some((_, total)) => *total += secs,
                    None => by_filter.push((name, secs)),
                }
            }
            let max = by_filter.iter().map(|(_, v)| *v).fold(0.0f64, f64::max).max(1.0);
            by_filter.sort_by(|a, b| b.1.total_cmp(&a.1));

            view! {
                <div class="space-y-sp-1">
                    {by_filter.into_iter().map(|(name, secs)| {
                        let pct = (secs / max * 100.0).clamp(2.0, 100.0);
                        let color = api::filter_color(&name);
                        view! {
                            <div class="flex items-center gap-sp-2">
                                <span class=format!("text-xs font-mono w-[42px] shrink-0 {color}")>
                                    {name}
                                </span>
                                <div class="flex-1 h-[6px] bg-bg-input rounded-pill overflow-hidden">
                                    <div
                                        class="h-full bg-accent-dim rounded-pill"
                                        style=format!("width: {pct:.1}%")
                                    />
                                </div>
                                <span class="text-xs font-mono text-text-muted w-[60px] text-right">
                                    {api::format_duration(secs)}
                                </span>
                            </div>
                        }
                    }).collect_view()}
                </div>
            }.into_any()
        }}
    }
}

/// Panel-level detail for a mosaic (or the single panel of a simple target).
#[component]
fn PanelPanel(
    target_id: i64,
    selected: RwSignal<Option<i64>>,
    integration: RwSignal<Load<Vec<Value>>>,
) -> impl IntoView {
    let panels = RwSignal::new(Load::<Vec<Value>>::Idle);
    Effect::new(move |_| {
        fetch_into(panels, format!("/api/targets/{target_id}/panels"));
    });

    view! {
        <aside class="w-[380px] shrink-0 border-l border-border-base bg-bg-elev-1 overflow-y-auto">
            <div class="flex items-center gap-sp-2 px-sp-3 h-[44px] border-b border-border-base">
                <span class="section-title">"Panels"</span>
                <button class="btn ml-auto" on:click=move |_| selected.set(None)>"Close"</button>
            </div>

            <div class="p-sp-3 space-y-sp-3">
                {move || match panels.get() {
                    Load::Ready(list) => list.iter().map(|p| {
                        let index = api::i(p, "panel_index").unwrap_or(0);
                        let panel_id = api::i(p, "id").unwrap_or(0);
                        let frames = api::i(p, "frame_count").unwrap_or(0);
                        let exposure = api::f(p, "total_exposure_s").unwrap_or(0.0);
                        let ra = api::f(p, "ra_j2000_deg");
                        let dec = api::f(p, "dec_j2000_deg");

                        let per_filter: Vec<Value> = integration.get().ready()
                            .map(|all| all.iter()
                                .filter(|r| api::i(r, "panel_id") == Some(panel_id))
                                .cloned()
                                .collect())
                            .unwrap_or_default();

                        view! {
                            <div class="panel p-sp-3">
                                <div class="flex items-center justify-between">
                                    <span class="text-md text-text">"Panel "{index}</span>
                                    <Integration frames=frames seconds=exposure />
                                </div>
                                {ra.zip(dec).map(|(ra, dec)| view! {
                                    <div class="mt-sp-1 text-xs font-mono text-text-faint">
                                        {format!("RA {ra:.4}°  Dec {dec:+.4}°")}
                                    </div>
                                })}
                                <div class="mt-sp-2 space-y-sp-1">
                                    {per_filter.iter().map(|r| {
                                        let name = api::opt_s(r, "filter_name")
                                            .unwrap_or_else(|| "—".into());
                                        let kept = api::f(r, "kept_exposure_s").unwrap_or(0.0);
                                        let n = api::i(r, "frame_count").unwrap_or(0);
                                        let rejected = api::i(r, "rejected_count").unwrap_or(0);
                                        let color = api::filter_color(&name);
                                        view! {
                                            <div class="flex items-center gap-sp-2 text-xs">
                                                <span class=format!("font-mono w-[42px] {color}")>{name}</span>
                                                <span class="text-text-dim font-mono">
                                                    {api::format_duration(kept)}
                                                </span>
                                                <span class="text-text-faint ml-auto">
                                                    {n}" frames"
                                                    {(rejected > 0).then(|| format!(", {rejected} rejected"))}
                                                </span>
                                            </div>
                                        }
                                    }).collect_view()}
                                </div>
                            </div>
                        }
                    }).collect_view().into_any(),
                    Load::Failed(e) => view! {
                        <div class="text-sm text-state-err">{e}</div>
                    }.into_any(),
                    _ => view! { <div class="text-sm text-text-faint">"Loading…"</div> }.into_any(),
                }}
            </div>
        </aside>
    }
}
