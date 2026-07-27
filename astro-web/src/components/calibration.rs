//! The calibration tab: the dark and bias libraries, the flat sets, and a
//! coverage view showing which lights are missing what.
//!
//! The coverage table is the one that earns its keep. A calibration match that
//! fails silently is invisible until you sit down to stack; this makes it
//! visible the same night, with the reason attached.

use leptos::prelude::*;
use serde_json::{Value, json};

use crate::api;
use crate::components::common::{Load, bump_revision, fetch_into};

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Coverage,
    Darks,
    Bias,
    Flats,
}

impl View {
    const ALL: [(View, &'static str); 4] = [
        (View::Coverage, "Coverage"),
        (View::Darks, "Dark library"),
        (View::Bias, "Bias library"),
        (View::Flats, "Flats"),
    ];

    fn group_type(self) -> Option<&'static str> {
        match self {
            View::Coverage => None,
            View::Darks => Some("dark"),
            View::Bias => Some("bias"),
            View::Flats => Some("flat"),
        }
    }
}

#[component]
pub fn CalibrationTab() -> impl IntoView {
    let view_mode = RwSignal::new(View::Coverage);
    let coverage = RwSignal::new(Load::<Vec<Value>>::Idle);
    let groups = RwSignal::new(Load::<Vec<Value>>::Idle);
    let matching = RwSignal::new(false);
    let last_report = RwSignal::new(None::<Value>);
    let revision = use_context::<RwSignal<u32>>().unwrap_or_else(|| RwSignal::new(0));

    Effect::new(move |_| {
        revision.get();
        fetch_into(coverage, "/api/calibration/coverage".to_string());
    });

    Effect::new(move |_| {
        revision.get();
        if let Some(kind) = view_mode.get().group_type() {
            fetch_into(groups, format!("/api/calibration/groups?group_type={kind}"));
        }
    });

    let rematch = move |_| {
        matching.set(true);
        leptos::task::spawn_local(async move {
            let result = api::post_json::<Value>("/api/calibration/match", &json!({})).await;
            matching.set(false);
            match result {
                Ok(report) => {
                    last_report.set(Some(report));
                    bump_revision();
                }
                Err(e) => last_report.set(Some(json!({ "error": e }))),
            }
        });
    };

    view! {
        <div class="h-full flex flex-col min-h-0">
            <div class="shrink-0 flex items-center gap-sp-2 px-sp-4 h-[44px] border-b border-border-base bg-bg-elev-1">
                {View::ALL.iter().map(|(v, label)| {
                    let this = *v;
                    view! {
                        <button
                            class=move || format!("badge cursor-pointer {}",
                                if view_mode.get() == this { "text-accent border-border-accent" } else { "" })
                            on:click=move |_| view_mode.set(this)
                        >{*label}</button>
                    }
                }).collect_view()}

                <button
                    class="btn btn--primary ml-auto"
                    disabled=move || matching.get()
                    on:click=rematch
                >
                    {move || if matching.get() { "Matching…" } else { "Re-run matching" }}
                </button>
            </div>

            {move || last_report.get().map(|r| view! { <ReportBanner report=r /> })}

            <div class="flex-1 min-h-0 overflow-y-auto p-sp-4">
                {move || match view_mode.get() {
                    View::Coverage => view! { <CoverageTable coverage=coverage /> }.into_any(),
                    _ => view! { <GroupTable groups=groups mode=view_mode.get() /> }.into_any(),
                }}
            </div>
        </div>
    }
}

#[component]
fn ReportBanner(report: Value) -> impl IntoView {
    if let Some(err) = report.get("error").and_then(|e| e.as_str()) {
        return view! {
            <div class="px-sp-4 py-sp-2 bg-bg-elev-2 border-b border-border-base text-sm text-state-err">
                {err.to_string()}
            </div>
        }
        .into_any();
    }

    let considered = api::i(&report, "lights_considered").unwrap_or(0);
    let written = api::i(&report, "assignments_written").unwrap_or(0);
    let unmatched: Vec<Value> = report
        .get("unmatched")
        .and_then(|u| u.as_array())
        .cloned()
        .unwrap_or_default();

    view! {
        <div class="px-sp-4 py-sp-2 bg-bg-elev-2 border-b border-border-base">
            <div class="text-sm text-text-dim">
                {considered}" lights considered, "{written}" assignments written"
                {(!unmatched.is_empty()).then(|| format!(", {} gaps", unmatched.len()))}
            </div>
            // The gaps are the actionable part, so they are listed rather than
            // just counted.
            {(!unmatched.is_empty()).then(|| view! {
                <div class="mt-sp-1 space-y-[2px]">
                    {unmatched.iter().take(8).map(|u| {
                        let role = api::s(u, "role");
                        let desc = api::s(u, "description");
                        let why = api::opt_s(u, "nearest_miss");
                        view! {
                            <div class="text-xs text-text-muted">
                                <span class="text-state-warn">"no "{role}</span>
                                " for "{desc}
                                {why.map(|w| view! { <span class="text-text-faint">" — "{w}</span> })}
                            </div>
                        }
                    }).collect_view()}
                </div>
            })}
        </div>
    }
    .into_any()
}

/// Which lights have which calibration roles covered.
#[component]
fn CoverageTable(coverage: RwSignal<Load<Vec<Value>>>) -> impl IntoView {
    view! {
        {move || match coverage.get() {
            Load::Ready(rows) if rows.is_empty() => view! {
                <div class="text-sm text-text-faint">"No light frames in the library yet."</div>
            }.into_any(),
            Load::Ready(rows) => view! {
                <div class="overflow-x-auto">
                    <table class="w-full text-sm">
                        <thead>
                            <tr class="text-left text-xs text-text-muted border-b border-border-base">
                                <th class="py-sp-2 pr-sp-3">"Target"</th>
                                <th class="py-sp-2 pr-sp-3">"Filter"</th>
                                <th class="py-sp-2 pr-sp-3">"Train"</th>
                                <th class="py-sp-2 pr-sp-3 text-right">"Exp"</th>
                                <th class="py-sp-2 pr-sp-3 text-right">"Lights"</th>
                                <th class="py-sp-2 pr-sp-3 text-center">"Bias"</th>
                                <th class="py-sp-2 pr-sp-3 text-center">"Dark"</th>
                                <th class="py-sp-2 text-center">"Flat"</th>
                            </tr>
                        </thead>
                        <tbody>
                            {rows.iter().map(|r| {
                                let total = api::i(r, "light_count").unwrap_or(0);
                                view! {
                                    <tr class="border-b border-border-base hover:bg-bg-hover">
                                        <td class="py-sp-2 pr-sp-3">{api::s(r, "target_name")}</td>
                                        <td class="py-sp-2 pr-sp-3">
                                            <span class=format!("font-mono {}",
                                                api::filter_color(&api::s(r, "filter_name")))>
                                                {api::s(r, "filter_name")}
                                            </span>
                                        </td>
                                        <td class="py-sp-2 pr-sp-3 text-text-muted truncate max-w-[200px]">
                                            {api::s(r, "train_name")}
                                        </td>
                                        <td class="py-sp-2 pr-sp-3 text-right font-mono">
                                            {api::f(r, "exposure_s").map(api::format_exposure)}
                                        </td>
                                        <td class="py-sp-2 pr-sp-3 text-right font-mono">{total}</td>
                                        <CoverageCell have=api::i(r, "with_bias").unwrap_or(0) total=total />
                                        <CoverageCell have=api::i(r, "with_dark").unwrap_or(0) total=total />
                                        <CoverageCell have=api::i(r, "with_flat").unwrap_or(0) total=total />
                                    </tr>
                                }
                            }).collect_view()}
                        </tbody>
                    </table>
                </div>
            }.into_any(),
            Load::Failed(e) => view! { <div class="text-sm text-state-err">{e}</div> }.into_any(),
            _ => view! { <div class="text-sm text-text-faint">"Loading…"</div> }.into_any(),
        }}
    }
}

/// Full / partial / missing, in one glanceable cell.
#[component]
fn CoverageCell(have: i64, total: i64) -> impl IntoView {
    let (label, color) = if total == 0 {
        ("—".to_string(), "text-text-faint")
    } else if have >= total {
        ("✓".to_string(), "text-state-ok")
    } else if have == 0 {
        ("✗".to_string(), "text-state-err")
    } else {
        // Partial coverage usually means a settings change mid-session, which is
        // worth seeing as a fraction rather than a bare cross.
        (format!("{have}/{total}"), "text-state-warn")
    };
    view! {
        <td class=format!("py-sp-2 pr-sp-3 text-center font-mono {color}")>{label}</td>
    }
}

/// The raw calibration sets, grouped the way they will be reused.
#[component]
fn GroupTable(groups: RwSignal<Load<Vec<Value>>>, mode: View) -> impl IntoView {
    view! {
        {move || match groups.get() {
            Load::Ready(rows) if rows.is_empty() => view! {
                <div class="text-sm text-text-faint">"Nothing here yet."</div>
            }.into_any(),
            Load::Ready(rows) => view! {
                <div class="grid gap-sp-3"
                     style="grid-template-columns: repeat(auto-fill, minmax(300px, 1fr))">
                    {rows.iter().map(|g| {
                        let camera = api::s(g, "camera_name");
                        let count = api::i(g, "frame_count").unwrap_or(0);
                        let exposure = api::f(g, "exposure_s");
                        let temp = api::f(g, "set_temp_c");
                        let session = api::opt_s(g, "night_of");
                        let is_cooled = api::b(g, "is_cooled");
                        let used_by = api::i(g, "used_by").unwrap_or(0);
                        let filter = api::opt_s(g, "filter_name");
                        let train = api::opt_s(g, "train_name");
                        let sig = api::s(g, "calib_sig");

                        view! {
                            <div class="panel p-sp-3">
                                <div class="flex items-center justify-between gap-sp-2">
                                    <span class="text-md text-text truncate">{camera}</span>
                                    <span class="badge">{count}" frames"</span>
                                </div>

                                <div class="mt-sp-2 flex flex-wrap gap-sp-1">
                                    {exposure.map(|e| view! {
                                        <span class="badge font-mono">{api::format_exposure(e)}</span>
                                    })}
                                    {temp.map(|t| view! {
                                        <span class="badge font-mono">{format!("{t:.0} °C")}</span>
                                    })}
                                    {filter.map(|f| view! { <span class="badge">{f}</span> })}
                                    // For darks, whether the set is reusable is the
                                    // single most important fact about it.
                                    {(mode == View::Darks).then(|| if is_cooled {
                                        view! {
                                            <span class="badge text-state-ok">"reusable"</span>
                                        }.into_any()
                                    } else {
                                        view! {
                                            <span class="badge text-state-warn" title="uncooled camera: only valid for its own session">
                                                "session only"
                                            </span>
                                        }.into_any()
                                    })}
                                </div>

                                {train.map(|t| view! {
                                    <div class="mt-sp-2 text-xs text-text-muted truncate">{t}</div>
                                })}
                                {session.map(|s| view! {
                                    <div class="mt-sp-1 text-xs text-text-faint">"Night of "{s}</div>
                                })}
                                <div class="mt-sp-1 text-xs font-mono text-text-faint truncate">{sig}</div>
                                <div class="mt-sp-2 text-xs text-text-muted">
                                    {if used_by > 0 {
                                        format!("calibrating {used_by} lights")
                                    } else {
                                        "not currently used".to_string()
                                    }}
                                </div>
                            </div>
                        }
                    }).collect_view()}
                </div>
            }.into_any(),
            Load::Failed(e) => view! { <div class="text-sm text-state-err">{e}</div> }.into_any(),
            _ => view! { <div class="text-sm text-text-faint">"Loading…"</div> }.into_any(),
        }}
    }
}
