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
    // The (row index, role) whose candidate picker is open, if any.
    let picking = RwSignal::new(None::<(usize, String)>);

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
                                <th class="py-sp-2 pr-sp-3">"Panel"</th>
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
                            {rows.iter().enumerate().map(|(idx, r)| {
                                let total = api::i(r, "light_count").unwrap_or(0);
                                let panel = api::i(r, "panel_index");
                                let pinned = api::i(r, "pinned").unwrap_or(0);
                                let row = r.clone();
                                view! {
                                    <tr class="border-b border-border-base hover:bg-bg-hover">
                                        <td class="py-sp-2 pr-sp-3">{api::s(r, "target_name")}</td>
                                        <td class="py-sp-2 pr-sp-3 font-mono text-text-muted">
                                            {panel.map(|p| p.to_string()).unwrap_or("—".into())}
                                        </td>
                                        <td class="py-sp-2 pr-sp-3">
                                            <span class=format!("font-mono {}",
                                                api::filter_color(&api::s(r, "filter_name")))>
                                                {api::s(r, "filter_name")}
                                            </span>
                                        </td>
                                        <td class="py-sp-2 pr-sp-3 text-text-muted truncate max-w-[180px]">
                                            {api::s(r, "train_name")}
                                        </td>
                                        <td class="py-sp-2 pr-sp-3 text-right font-mono">
                                            {api::f(r, "exposure_s").map(api::format_exposure)}
                                        </td>
                                        <td class="py-sp-2 pr-sp-3 text-right font-mono">
                                            {total}
                                            {(pinned > 0).then(|| view! {
                                                <span class="badge ml-sp-1 text-accent">"pinned"</span>
                                            })}
                                        </td>
                                        <CoverageCell row=row.clone() idx=idx role="bias"
                                            have=api::i(r, "with_bias").unwrap_or(0)
                                            total=total picking=picking />
                                        <CoverageCell row=row.clone() idx=idx role="dark"
                                            have=api::i(r, "with_dark").unwrap_or(0)
                                            total=total picking=picking />
                                        <CoverageCell row=row idx=idx role="flat"
                                            have=api::i(r, "with_flat").unwrap_or(0)
                                            total=total picking=picking />
                                    </tr>
                                }
                            }).collect_view()}
                        </tbody>
                    </table>
                </div>

                {move || picking.get().map(|(idx, role)| {
                    let rows = coverage.get();
                    let row = rows.ready().and_then(|rs| rs.get(idx).cloned());
                    row.map(|row| view! {
                        <CandidatePicker row=row role=role picking=picking />
                    })
                })}
            }.into_any(),
            Load::Failed(e) => view! { <div class="text-sm text-state-err">{e}</div> }.into_any(),
            _ => view! { <div class="text-sm text-text-faint">"Loading…"</div> }.into_any(),
        }}
    }
}

/// Choose a calibration set by hand for one coverage class.
///
/// Rejected candidates are listed alongside the eligible ones with the rule that
/// turned them down, because choosing by hand usually means the automatic answer
/// was "nothing" — and the reason is what tells you whether overruling it is
/// safe.
#[component]
fn CandidatePicker(
    row: Value,
    role: String,
    picking: RwSignal<Option<(usize, String)>>,
) -> impl IntoView {
    let candidates = RwSignal::new(Load::<Vec<Value>>::Idle);
    let busy = RwSignal::new(false);
    let sample = api::i(&row, "sample_frame_id").unwrap_or(0);
    let role_for_fetch = role.clone();

    Effect::new(move |_| {
        fetch_into(
            candidates,
            format!("/api/calibration/candidates?light_frame_id={sample}&role={role_for_fetch}"),
        );
    });

    // Scope the assignment to the whole class the row represents, not one frame.
    let selector = {
        let mut m = serde_json::Map::new();
        for key in ["target_id", "filter_id", "optical_train_id", "panel_id"] {
            if let Some(v) = api::i(&row, key) {
                m.insert(key.into(), json!(v));
            }
        }
        if let Some(e) = api::f(&row, "exposure_s") {
            m.insert("exposure_s".into(), json!(e));
        }
        Value::Object(m)
    };

    let apply = {
        let role = role.clone();
        let selector = selector.clone();
        move |kind: String, id: i64| {
            busy.set(true);
            let mut body = selector.clone();
            if let Some(m) = body.as_object_mut() {
                m.insert("role".into(), json!(role));
                m.insert(
                    if kind == "master" { "master_id" } else { "group_id" }.into(),
                    json!(id),
                );
            }
            leptos::task::spawn_local(async move {
                let _ = api::post_json::<Value>("/api/calibration/assign", &body).await;
                busy.set(false);
                picking.set(None);
                bump_revision();
            });
        }
    };

    let unpin = {
        let role = role.clone();
        let selector = selector.clone();
        move |_| {
            busy.set(true);
            let mut body = selector.clone();
            if let Some(m) = body.as_object_mut() {
                m.insert("role".into(), json!(role));
            }
            leptos::task::spawn_local(async move {
                let _ = api::post_json::<Value>("/api/calibration/unpin", &body).await;
                busy.set(false);
                picking.set(None);
                bump_revision();
            });
        }
    };

    view! {
        <div class="panel mt-sp-3 p-sp-4">
            <div class="flex items-center gap-sp-2 mb-sp-1">
                <span class="section-title">"Choose a "{role.clone()}" set"</span>
                <span class="text-xs text-text-muted">
                    {api::s(&row, "target_name")}" · "{api::s(&row, "filter_name")}
                </span>
                <button class="btn ml-auto" on:click=unpin disabled=move || busy.get()>
                    "Back to automatic"
                </button>
                <button class="btn" on:click=move |_| picking.set(None)>"Close"</button>
            </div>
            <p class="text-xs text-text-faint mb-sp-3">
                "Applies to every light in this row and stays put through later re-matching."
            </p>

            {move || match candidates.get() {
                Load::Ready(list) if list.is_empty() => view! {
                    <div class="text-sm text-text-faint">
                        "Nothing of this type exists for this camera and settings at all."
                    </div>
                }.into_any(),
                Load::Ready(list) => view! {
                    <div class="space-y-sp-1">
                        {list.iter().map(|c| {
                            let kind = api::s(c, "kind");
                            let id = api::i(c, "id").unwrap_or(0);
                            let eligible = api::b(c, "eligible");
                            let score = api::f(c, "score");
                            let reason = api::opt_s(c, "reason");
                            let n = api::i(c, "frame_count").unwrap_or(0);
                            let exp = api::f(c, "exposure_s");
                            let temp = api::f(c, "set_temp_c");
                            let apply = apply.clone();
                            let k = kind.clone();
                            view! {
                                <div class="flex items-center gap-sp-2 py-sp-2 border-b border-border-base">
                                    <span class=format!("badge {}",
                                        if eligible { "text-state-ok" } else { "text-state-err" })>
                                        {if eligible { "usable" } else { "rejected" }}
                                    </span>
                                    <span class="badge">{kind}</span>
                                    <span class="text-sm font-mono text-text-dim">{n}" frames"</span>
                                    {exp.map(|e| view! {
                                        <span class="badge font-mono">{api::format_exposure(e)}</span>
                                    })}
                                    {temp.map(|t| view! {
                                        <span class="badge font-mono">{format!("{t:.0} °C")}</span>
                                    })}
                                    {reason.map(|r| view! {
                                        <span class="text-xs text-text-faint truncate flex-1">{r}</span>
                                    })}
                                    {score.map(|s| view! {
                                        <span class="badge font-mono ml-auto">{format!("{s:.1}")}</span>
                                    })}
                                    <button
                                        class="btn btn--primary shrink-0"
                                        disabled=move || busy.get()
                                        on:click=move |_| apply(k.clone(), id)
                                    >"Use this"</button>
                                </div>
                            }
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

/// Full / partial / missing, in one glanceable cell — and the way in to choosing
/// a set by hand.
#[component]
fn CoverageCell(
    row: Value,
    idx: usize,
    role: &'static str,
    have: i64,
    total: i64,
    picking: RwSignal<Option<(usize, String)>>,
) -> impl IntoView {
    let _ = row;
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
    let open = move || picking.get() == Some((idx, role.to_string()));

    view! {
        <td class="py-sp-2 pr-sp-3 text-center">
            <button
                class=move || format!(
                    "font-mono px-sp-2 rounded-sm hover:bg-bg-elev-2 {color} {}",
                    if open() { "bg-bg-elev-2" } else { "" })
                title=format!("choose a {role} set by hand")
                on:click=move |_| picking.update(|p| {
                    let me = Some((idx, role.to_string()));
                    *p = if *p == me { None } else { me };
                })
            >{label}</button>
        </td>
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
