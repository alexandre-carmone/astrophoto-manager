//! The calibration tab: every session's calibration sets, the masters built from
//! them, and a coverage view showing which lights are missing what.
//!
//! It is a library-wide view of session-owned material. Since `0011` a set and a
//! master belong to the session they were shot in and calibrate that session's
//! lights only, so what this tab offers is the overview and the forms — which
//! master exists where, which light has a gap — while ownership stays visible on
//! every row.
//!
//! The coverage table is the one that earns its keep. A calibration match that
//! fails silently is invisible until you sit down to stack; this makes it
//! visible the same night, with the reason attached.

use leptos::prelude::*;
use serde_json::{Value, json};

use crate::api;
use crate::components::common::{Load, ProgressPanel, bump_revision, fetch_into, follow_job};

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Coverage,
    Darks,
    Bias,
    Flats,
    /// What has actually been built from the sets.
    Masters,
    /// The stacking and calibration forms.
    Build,
}

impl View {
    const ALL: [(View, &'static str); 6] = [
        (View::Coverage, "Coverage"),
        (View::Darks, "Darks"),
        (View::Bias, "Bias"),
        (View::Flats, "Flats"),
        (View::Masters, "Masters"),
        (View::Build, "Build"),
    ];

    fn group_type(self) -> Option<&'static str> {
        match self {
            View::Darks => Some("dark"),
            View::Bias => Some("bias"),
            View::Flats => Some("flat"),
            _ => None,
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
    // Set by a group card's "Stack" button, so the common case — stacking one
    // set you are already looking at — does not require filling in a scope.
    let preselected_group = RwSignal::new(None::<i64>);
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
                    View::Masters => view! { <MastersView view_mode=view_mode
                        preselected_group=preselected_group /> }.into_any(),
                    View::Build => view! { <BuildView preselected_group=preselected_group />
                    }.into_any(),
                    _ => view! { <GroupTable groups=groups
                        view_mode=view_mode preselected_group=preselected_group /> }.into_any(),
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
                    if kind == "master" {
                        "master_id"
                    } else {
                        "group_id"
                    }
                    .into(),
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
                                    // A built master is visually distinct from a
                                    // raw set: it is already integrated and
                                    // outlier-rejected, which is why the matcher
                                    // prefers one so strongly.
                                    <span class=if kind == "master" {
                                        "badge text-accent border-border-accent"
                                    } else { "badge" }>{kind.clone()}</span>
                                    {(kind == "master" && api::b(c, "is_scalable")).then(|| view! {
                                        <span class="badge text-state-ok"
                                              title="bias-subtracted, so it can be scaled to another exposure">
                                            "scalable"
                                        </span>
                                    })}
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

/// The raw calibration sets, each with the session that owns it.
#[component]
fn GroupTable(
    groups: RwSignal<Load<Vec<Value>>>,
    view_mode: RwSignal<View>,
    preselected_group: RwSignal<Option<i64>>,
) -> impl IntoView {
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
                        let owner = api::opt_s(g, "session_name")
                            .or_else(|| api::opt_s(g, "night_of").map(|n| format!("night of {n}")))
                            .or_else(|| api::i(g, "session_id").map(|i| format!("session #{i}")));
                        let used_by = api::i(g, "used_by").unwrap_or(0);
                        let filter = api::opt_s(g, "filter_name");
                        let train = api::opt_s(g, "train_name");
                        let sig = api::s(g, "calib_sig");
                        let group_id = api::i(g, "id");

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
                                    // Every set is its session's, cooled or not. The
                                    // "reusable" badge that used to live here was the
                                    // cooled dark library, which `0011` ended.
                                </div>

                                {train.map(|t| view! {
                                    <div class="mt-sp-2 text-xs text-text-muted truncate">{t}</div>
                                })}
                                <div class="mt-sp-1 text-xs truncate">
                                    {match owner {
                                        Some(o) => view! {
                                            <span class="text-text-faint">{o}</span>
                                        }.into_any(),
                                        None => view! {
                                            <span class="text-state-warn"
                                                  title="a set with no session is never matched; re-import its frames into one">
                                                "no session"
                                            </span>
                                        }.into_any(),
                                    }}
                                </div>
                                <div class="mt-sp-1 text-xs font-mono text-text-faint truncate">{sig}</div>
                                <div class="mt-sp-2 flex items-center gap-sp-2">
                                    <span class="text-xs text-text-muted">
                                        {if used_by > 0 {
                                            format!("calibrating {used_by} lights")
                                        } else {
                                            "not currently used".to_string()
                                        }}
                                    </span>
                                    {group_id.map(|id| view! {
                                        <button
                                            class="btn ml-auto"
                                            title="combine this set into a master"
                                            on:click=move |_| {
                                                preselected_group.set(Some(id));
                                                view_mode.set(View::Build);
                                            }
                                        >"Stack"</button>
                                    })}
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

// ── Masters ──────────────────────────────────────────────────────────────────

/// What has been built, and what depends on it.
#[component]
fn MastersView(
    view_mode: RwSignal<View>,
    preselected_group: RwSignal<Option<i64>>,
) -> impl IntoView {
    let masters = RwSignal::new(Load::<Vec<Value>>::Idle);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let revision = use_context::<RwSignal<u32>>().unwrap_or_else(|| RwSignal::new(0));

    Effect::new(move |_| {
        revision.get();
        fetch_into(masters, "/api/calibration/masters".to_string());
    });

    let set_retired = move |id: i64, retired: bool| {
        busy.set(true);
        error.set(None);
        leptos::task::spawn_local(async move {
            let body = json!({ "is_retired": retired });
            let result =
                api::patch_json::<Value>(&format!("/api/calibration/masters/{id}"), &body).await;
            busy.set(false);
            match result {
                Ok(_) => bump_revision(),
                Err(e) => error.set(Some(e)),
            }
        });
    };

    view! {
        {move || error.get().map(|e| view! {
            <div class="mb-sp-3 text-sm text-state-err">{e}</div>
        })}

        {move || match masters.get() {
            Load::Ready(rows) if rows.is_empty() => view! {
                <div class="text-sm text-text-faint">
                    "No masters built yet. Open "
                    <button class="text-accent underline"
                            on:click=move |_| view_mode.set(View::Build)>"Build"</button>
                    " to combine a calibration set into one."
                </div>
            }.into_any(),
            Load::Ready(rows) => view! {
                <div class="grid gap-sp-3"
                     style="grid-template-columns: repeat(auto-fill, minmax(320px, 1fr))">
                    {rows.iter().map(|m| {
                        let id = api::i(m, "id").unwrap_or(0);
                        let kind = api::s(m, "master_type");
                        let name = api::opt_s(m, "name");
                        let retired = api::b(m, "is_retired");
                        let used_by = api::i(m, "used_by_count").unwrap_or(0);
                        let sources = api::i(m, "source_frame_count").unwrap_or(0);
                        let source_group = api::i(m, "source_group_id");
                        let size = api::f(m, "file_size").unwrap_or(0.0);
                        let bias_subtracted = api::b(m, "is_bias_subtracted");
                        let scalable = api::b(m, "is_scalable");
                        let exposure = api::f(m, "exposure_s");
                        let temp = api::f(m, "set_temp_c");
                        let filter = api::opt_s(m, "filter_name");
                        let bayer = api::opt_s(m, "bayer_pattern");
                        let built_by = api::s(m, "built_by");
                        // Ownership decides which lights this can ever calibrate, so
                        // it belongs next to the camera rather than buried in detail.
                        let owner = api::opt_s(m, "session_name")
                            .or_else(|| api::opt_s(m, "session_night"))
                            .or_else(|| api::i(m, "session_id").map(|i| format!("session #{i}")));
                        let copied_from = api::i(m, "copied_from_master_id");

                        view! {
                            <div class=format!("panel p-sp-3 {}",
                                if retired { "opacity-50" } else { "" })>
                                <div class="flex items-center justify-between gap-sp-2">
                                    <span class="text-md text-text truncate">
                                        {name.unwrap_or_else(|| format!("Master {kind}"))}
                                    </span>
                                    <span class="badge text-accent">{kind.clone()}</span>
                                </div>

                                <div class="mt-sp-1 text-xs text-text-muted truncate">
                                    {api::s(m, "camera_name")}
                                </div>
                                <div class="text-xs truncate">
                                    {match owner {
                                        Some(o) => view! {
                                            <span class="text-text-faint">"owned by "{o}</span>
                                        }.into_any(),
                                        // Only a pre-migration master gets here, and it
                                        // will never be chosen for anything.
                                        None => view! {
                                            <span class="text-state-warn"
                                                  title="calibration is session-owned: a master with no session is never matched">
                                                "no session — copy it into one to use it"
                                            </span>
                                        }.into_any(),
                                    }}
                                </div>

                                <div class="mt-sp-2 flex flex-wrap gap-sp-1">
                                    <span class="badge">{sources}" frames"</span>
                                    {exposure.map(|e| view! {
                                        <span class="badge font-mono">{api::format_exposure(e)}</span>
                                    })}
                                    {temp.map(|t| view! {
                                        <span class="badge font-mono">{format!("{t:.0} °C")}</span>
                                    })}
                                    {filter.map(|f| view! { <span class="badge">{f}</span> })}
                                    {bayer.map(|b| view! {
                                        <span class="badge font-mono" title="colour filter array preserved">{b}</span>
                                    })}
                                    {copied_from.map(|src| view! {
                                        <span class="badge" title="copied from another session's master">
                                            "copy of #"{src}
                                        </span>
                                    })}
                                    // Whether the bias is gone is what decides
                                    // whether this may be scaled at all, so both
                                    // flags are shown rather than inferred.
                                    {bias_subtracted.then(|| view! {
                                        <span class="badge text-state-ok"
                                              title="the master bias was removed when this was built">
                                            "bias subtracted"
                                        </span>
                                    })}
                                    {scalable.then(|| view! {
                                        <span class="badge text-state-ok"
                                              title="can be scaled to a different exposure">
                                            "scalable"
                                        </span>
                                    })}
                                    {retired.then(|| view! {
                                        <span class="badge text-state-warn">"retired"</span>
                                    })}
                                </div>

                                <div class="mt-sp-2 text-xs text-text-muted">
                                    {if used_by > 0 {
                                        format!("used by {used_by} calibrated frames")
                                    } else {
                                        "not used yet".to_string()
                                    }}
                                    " · "{api::format_bytes(size)}" · "{built_by}
                                </div>

                                <div class="mt-sp-3 flex items-center gap-sp-2">
                                    <a class="btn" href=format!("/api/calibration/masters/{id}/file")
                                       download=true>"Download"</a>
                                    {source_group.map(|gid| view! {
                                        <button
                                            class="btn"
                                            title="build this set again with different settings"
                                            on:click=move |_| {
                                                preselected_group.set(Some(gid));
                                                view_mode.set(View::Build);
                                            }
                                        >"Rebuild"</button>
                                    })}
                                    <button
                                        class="btn ml-auto"
                                        disabled=move || busy.get()
                                        title=if retired {
                                            "make this available to the matcher again"
                                        } else {
                                            "keep the file and its provenance, but stop matching against it"
                                        }
                                        on:click=move |_| set_retired(id, !retired)
                                    >{if retired { "Un-retire" } else { "Retire" }}</button>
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

// ── Build ────────────────────────────────────────────────────────────────────

/// The two forms: combine calibration sets into masters, then apply them.
///
/// Both live here, next to the sets they consume, and both are explicit actions.
/// Nothing on this page happens as a side effect of an import — rejection
/// settings and bit depth are choices with consequences that depend on data the
/// server cannot see, and picking silently would produce masters nobody could
/// argue with.
#[component]
fn BuildView(preselected_group: RwSignal<Option<i64>>) -> impl IntoView {
    view! {
        <div class="grid gap-sp-4" style="grid-template-columns: repeat(auto-fit, minmax(420px, 1fr))">
            <StackForm preselected_group=preselected_group />
            <CalibrateForm />
        </div>
    }
}

/// Rejection algorithms, in the order they make sense to reach for.
const REJECTIONS: [(&str, &str, &str); 5] = [
    (
        "none",
        "None",
        "Combine everything. Fine when you trust the set.",
    ),
    (
        "min_max",
        "Min/max",
        "Drop the N lowest and highest per pixel. Needs no statistics, so it is \
         the only rejection that behaves on three or four frames.",
    ),
    (
        "sigma_clip",
        "Sigma clipping",
        "Drop anything beyond N σ of the median, iterating. The standard choice \
         above about fifteen frames.",
    ),
    (
        "winsorized_sigma",
        "Winsorized sigma",
        "Sigma clipping that measures σ with the tails pulled in, so one strong \
         outlier cannot inflate the threshold meant to reject it. Better below \
         about fifteen frames.",
    ),
    (
        "percentile_clip",
        "Percentile clipping",
        "Reject by distance from the median as a fraction, not in σ. Scale-free, \
         and the sane choice for very small sets.",
    ),
];

const NORMALIZATIONS: [(&str, &str, &str); 4] = [
    ("none", "None", "Combine the frames as they are."),
    (
        "multiplicative",
        "Multiplicative",
        "Match each frame's level by scaling. Correct for flats, whose \
         illumination drifts as the sky brightens.",
    ),
    (
        "additive",
        "Additive",
        "Match each frame's level by offsetting. Correct for darks and bias, \
         where the drift is a pedestal rather than a gain change.",
    ),
    (
        "additive_scale",
        "Additive + scale",
        "Match both level and spread. Rarely needed; makes rejection behave on a \
         heterogeneous set.",
    ),
];

/// The calibration set types a master can be built from. Lights are absent on
/// purpose: a light stack is registration and integration, not this form.
const GROUP_TYPES: [&str; 4] = ["bias", "dark", "darkflat", "flat"];

/// The set-type checkboxes, shared by the tab's scope picker and the session's.
#[component]
fn GroupTypePicker(types: RwSignal<Vec<String>>) -> impl IntoView {
    view! {
        <div class="flex flex-wrap gap-sp-2">
            {GROUP_TYPES.iter().map(|t| {
                let t = t.to_string();
                let t2 = t.clone();
                let label = t.clone();
                view! {
                    <label class="flex items-center gap-sp-1 text-sm">
                        <input type="checkbox"
                            prop:checked=move || types.get().contains(&t2)
                            on:change=move |ev| {
                                let on = event_target_checked(&ev);
                                let t = t.clone();
                                types.update(|v| {
                                    v.retain(|x| *x != t);
                                    if on { v.push(t); }
                                });
                            } />
                        {label}
                    </label>
                }
            }).collect_view()}
        </div>
    }
}

/// The stacking form: every parameter a master is built with, plus a live preview
/// of what the current settings would do.
///
/// `session_id` switches the scope from "pick sets by hand" to "the sets this
/// session's frames landed in", which is the only difference between the
/// calibration tab's copy and the session view's.
#[component]
pub fn StackForm(
    preselected_group: RwSignal<Option<i64>>,
    #[prop(optional)] session_id: Option<i64>,
) -> impl IntoView {
    let scope_all = RwSignal::new(false);
    let types = RwSignal::new(vec![
        "dark".to_string(),
        "flat".to_string(),
        "bias".to_string(),
    ]);
    let combine = RwSignal::new("mean".to_string());
    let rejection = RwSignal::new("winsorized_sigma".to_string());
    let sigma_low = RwSignal::new(3.0f64);
    let sigma_high = RwSignal::new(3.0f64);
    let iterations = RwSignal::new(3i64);
    let drop_low = RwSignal::new(1i64);
    let drop_high = RwSignal::new(1i64);
    let normalization = RwSignal::new("additive".to_string());
    let subtract_bias = RwSignal::new(true);
    let pedestal = RwSignal::new(0.0f64);
    let output = RwSignal::new("f32".to_string());
    let min_frames = RwSignal::new(5i64);
    let include_rejected = RwSignal::new(false);
    let force = RwSignal::new(false);
    let name = RwSignal::new(String::new());
    let notes = RwSignal::new(String::new());

    let plan = RwSignal::new(None::<Value>);
    let error = RwSignal::new(None::<String>);
    let active_job = RwSignal::new(None::<i64>);
    let progress = RwSignal::new(None::<Value>);
    follow_job(active_job, progress);

    // One place builds the request, so what the preview shows and what the job
    // does can never drift apart.
    let request = move || {
        let rejection_value = match rejection.get().as_str() {
            "none" => json!({ "kind": "none" }),
            "min_max" => json!({
                "kind": "min_max", "low": drop_low.get(), "high": drop_high.get()
            }),
            "percentile_clip" => json!({
                "kind": "percentile_clip",
                "low": sigma_low.get() / 10.0, "high": sigma_high.get() / 10.0
            }),
            kind => json!({
                "kind": kind,
                "low": sigma_low.get(), "high": sigma_high.get(),
                "iterations": iterations.get()
            }),
        };
        let scope = match session_id {
            Some(sid) => json!({
                "kind": "session", "session_id": sid, "group_types": types.get()
            }),
            None => match (scope_all.get(), preselected_group.get()) {
                (false, Some(id)) => json!({ "kind": "groups", "group_ids": [id] }),
                _ => json!({ "kind": "all", "group_types": types.get() }),
            },
        };
        json!({
            "scope": scope,
            "params": {
                "combine": combine.get(),
                "rejection": rejection_value,
                "normalization": normalization.get(),
                "pedestal": pedestal.get(),
                "output": output.get(),
            },
            "subtract_bias": subtract_bias.get(),
            "min_frames": min_frames.get(),
            "include_rejected": include_rejected.get(),
            "force": force.get(),
            "name": (!name.get().is_empty()).then(|| name.get()),
            "notes": (!notes.get().is_empty()).then(|| notes.get()),
        })
    };

    // Preview on every change. This is what makes a form with this many knobs
    // comprehensible without documentation: the consequences are on screen
    // before anything is committed.
    Effect::new(move |_| {
        let body = request();
        leptos::task::spawn_local(async move {
            match api::post_json::<Value>("/api/calibration/stack/preview", &body).await {
                Ok(v) => plan.set(Some(v)),
                Err(e) => error.set(Some(e)),
            }
        });
    });

    let submit = move |_| {
        error.set(None);
        progress.set(None);
        let body = request();
        leptos::task::spawn_local(async move {
            match api::post_json::<Value>("/api/calibration/stack", &body).await {
                Ok(v) => active_job.set(api::i(&v, "job_id")),
                Err(e) => error.set(Some(e)),
            }
        });
    };

    let cancel = move |_| {
        if let Some(id) = active_job.get() {
            leptos::task::spawn_local(async move {
                let _ = api::delete(&format!("/api/ingest/{id}")).await;
            });
        }
    };

    let sigma_mode = move || {
        matches!(
            rejection.get().as_str(),
            "sigma_clip" | "winsorized_sigma" | "percentile_clip"
        )
    };

    view! {
        <div class="panel p-sp-4">
            <h2 class="section-title">"Build masters"</h2>
            <p class="mt-sp-1 text-xs text-text-faint">
                {if session_id.is_some() {
                    "Combines this session's calibration sets into master frames — bias, \
                     dark and flat, never the lights. Nothing here runs automatically: the \
                     settings below change the result, and only you can say what the data \
                     needs."
                } else {
                    "Combines a calibration set into one master frame. Nothing here runs \
                     automatically — the settings below change the result, and only you can \
                     say what the data needs."
                }}
            </p>

            <div class="mt-sp-4 space-y-sp-3">
                <div>
                    <label class="text-xs text-text-muted">
                        {if session_id.is_some() { "Sets to build" } else { "Scope" }}
                    </label>
                    {(session_id.is_none()).then(move || view! {
                        <div class="mt-sp-1 flex flex-wrap items-center gap-sp-2">
                            {move || preselected_group.get().map(|id| view! {
                                <button
                                    class=move || format!("badge cursor-pointer {}",
                                        if scope_all.get() { "" } else { "text-accent border-border-accent" })
                                    on:click=move |_| scope_all.set(false)
                                >"Group #"{id}</button>
                            })}
                            <button
                                class=move || format!("badge cursor-pointer {}",
                                    if scope_all.get() || preselected_group.get().is_none() {
                                        "text-accent border-border-accent" } else { "" })
                                on:click=move |_| scope_all.set(true)
                            >"All sets"</button>
                        </div>
                    })}
                    {move || (session_id.is_some()
                        || scope_all.get()
                        || preselected_group.get().is_none())
                        .then(|| view! {
                            <div class="mt-sp-2"><GroupTypePicker types=types /></div>
                        })}
                </div>

                <Choice label="Combine" value=combine options=vec![
                    ("mean", "Mean",
                     "Lowest noise once outliers are gone."),
                    ("median", "Median",
                     "Rejects outliers inherently, at about a quarter stop more noise."),
                ] />

                <Choice label="Rejection" value=rejection
                    options=REJECTIONS.iter().map(|(a, b, c)| (*a, *b, *c)).collect() />

                {move || sigma_mode().then(|| view! {
                    <div class="grid grid-cols-3 gap-sp-2">
                        <NumberField label="Low σ" value=sigma_low step=0.1 />
                        <NumberField label="High σ" value=sigma_high step=0.1 />
                        {(rejection.get() != "percentile_clip").then(|| view! {
                            <IntField label="Iterations" value=iterations />
                        })}
                    </div>
                })}

                {move || (rejection.get() == "min_max").then(|| view! {
                    <div class="grid grid-cols-2 gap-sp-2">
                        <IntField label="Drop lowest" value=drop_low />
                        <IntField label="Drop highest" value=drop_high />
                    </div>
                })}

                <Choice label="Normalization" value=normalization
                    options=NORMALIZATIONS.iter().map(|(a, b, c)| (*a, *b, *c)).collect() />

                <label class="flex items-start gap-sp-2 text-sm">
                    <input type="checkbox" class="mt-[3px]"
                        prop:checked=move || subtract_bias.get()
                        on:change=move |ev| subtract_bias.set(event_target_checked(&ev)) />
                    <span>
                        "Subtract the master bias"
                        <span class="block text-xs text-text-faint">
                            "Removes the bias from darks and flats as they are built. This is \
                             what makes a master dark scalable to other exposures — only the \
                             thermal part of a dark grows with time, so a dark that still holds \
                             its bias cannot legally be scaled. Requires a master bias to exist."
                        </span>
                    </span>
                </label>

                <div class="grid grid-cols-2 gap-sp-2">
                    <NumberField label="Pedestal (ADU)" value=pedestal step=10.0 />
                    <IntField label="Minimum frames" value=min_frames />
                </div>
                <p class="text-xs text-text-faint">
                    "Below the minimum, a master is worse than the raw set it replaces — the \
                     matcher prefers masters, so it would then be choosing the worse option."
                </p>

                <Choice label="Output" value=output options=vec![
                    ("f32", "32-bit float",
                     "No clipping and no rounding. The right default for anything that will \
                      be arithmetic'd again."),
                    ("u16", "16-bit unsigned",
                     "Half the size, but values are rounded and clamped to 0–65535."),
                ] />

                {move || (output.get() == "u16" && subtract_bias.get() && pedestal.get() <= 0.0)
                    .then(|| view! {
                        <div class="text-xs text-state-warn">
                            "A bias-subtracted master is centred near zero, so 16-bit output with \
                             no pedestal will clip roughly half of it. Use 32-bit float, or add a \
                             pedestal of a few hundred ADU."
                        </div>
                    })}

                <div class="flex flex-wrap gap-sp-3">
                    <label class="flex items-center gap-sp-1 text-sm">
                        <input type="checkbox" prop:checked=move || include_rejected.get()
                            on:change=move |ev| include_rejected.set(event_target_checked(&ev)) />
                        "Include rejected frames"
                    </label>
                    <label class="flex items-center gap-sp-1 text-sm">
                        <input type="checkbox" prop:checked=move || force.get()
                            on:change=move |ev| force.set(event_target_checked(&ev)) />
                        "Rebuild existing"
                    </label>
                </div>

                <div class="grid grid-cols-2 gap-sp-2">
                    <TextField label="Name" value=name />
                    <TextField label="Notes" value=notes />
                </div>
            </div>

            {move || plan.get().map(|p| view! { <StackPlanSummary plan=p /> })}
            {move || error.get().map(|e| view! {
                <div class="mt-sp-2 text-sm text-state-err">{e}</div>
            })}

            <button class="btn btn--primary mt-sp-3 w-full"
                    disabled=move || progress.get().is_some_and(|p|
                        matches!(api::s(&p, "state").as_str(), "queued" | "running"))
                    on:click=submit>"Build masters"</button>

            {move || progress.get().map(|p| view! {
                <div class="mt-sp-3">
                    <ProgressPanel progress=p on_cancel=cancel />
                </div>
            })}
        </div>
    }
}

/// What the current settings would do, refreshed as they change.
#[component]
fn StackPlanSummary(plan: Value) -> impl IntoView {
    let groups: Vec<Value> = plan
        .get("groups")
        .and_then(|g| g.as_array())
        .cloned()
        .unwrap_or_default();
    let eligible = api::i(&plan, "eligible_groups").unwrap_or(0);
    let frames = api::i(&plan, "eligible_frames").unwrap_or(0);
    let bytes = api::f(&plan, "read_bytes").unwrap_or(0.0);

    view! {
        <div class="mt-sp-3 border-t border-border-base pt-sp-3">
            <div class="text-sm text-text-dim">
                {eligible}" set"{if eligible == 1 { "" } else { "s" }}
                ", "{frames}" frames, "{api::format_bytes(bytes)}" to read"
            </div>
            {(!groups.is_empty()).then(|| view! {
                <div class="mt-sp-2 space-y-sp-1 max-h-[220px] overflow-y-auto">
                    {groups.iter().map(|g| {
                        let ok = api::b(g, "eligible");
                        let warnings: Vec<String> = g.get("warnings")
                            .and_then(|w| w.as_array())
                            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
                            .unwrap_or_default();
                        view! {
                            <div class="text-xs">
                                <span class=if ok { "text-state-ok" } else { "text-text-faint" }>
                                    {if ok { "✓ " } else { "· " }}
                                </span>
                                <span class=if ok { "text-text-dim" } else { "text-text-faint" }>
                                    {api::s(g, "description")}
                                </span>
                                // The warnings are the actionable part — a set
                                // that will be skipped should say why here,
                                // rather than after a job that does nothing.
                                {warnings.iter().map(|w| view! {
                                    <div class="ml-sp-3 text-text-muted">{w.clone()}</div>
                                }).collect_view()}
                            </div>
                        }
                    }).collect_view()}
                </div>
            })}
        </div>
    }
}

/// The calibration form: applies the assigned masters to lights.
///
/// `session_id` narrows it to one session's lights, which is what the session
/// view's second step is; without it the scope is the whole library, as the
/// Calibration tab has always used it.
#[component]
pub fn CalibrateForm(#[prop(optional)] session_id: Option<i64>) -> impl IntoView {
    let roles = RwSignal::new(vec!["dark".to_string(), "flat".to_string()]);
    let dark_scaling = RwSignal::new("none".to_string());
    let max_ratio = RwSignal::new(4.0f64);
    let fixed_k = RwSignal::new(1.0f64);
    let flat_norm = RwSignal::new("median".to_string());
    let flat_min_divisor = RwSignal::new(0.05f64);
    let pedestal = RwSignal::new(0.0f64);
    let clip_negative = RwSignal::new(false);
    let cosmetic_on = RwSignal::new(false);
    let hot_sigma = RwSignal::new(5.0f64);
    let cold_sigma = RwSignal::new(5.0f64);
    let cfa_aware = RwSignal::new(true);
    let output = RwSignal::new("f32".to_string());
    let allow_missing = RwSignal::new(false);
    let force = RwSignal::new(false);

    let plan = RwSignal::new(None::<Value>);
    let error = RwSignal::new(None::<String>);
    let active_job = RwSignal::new(None::<i64>);
    let progress = RwSignal::new(None::<Value>);
    follow_job(active_job, progress);

    let request = move || {
        let scope = match session_id {
            Some(id) => json!({ "kind": "session", "session_id": id }),
            None => json!({ "kind": "all" }),
        };
        let dark = match dark_scaling.get().as_str() {
            "exposure" => json!({ "kind": "exposure" }),
            "auto" => json!({ "kind": "auto", "max_ratio": max_ratio.get() }),
            "fixed" => json!({ "kind": "fixed", "k": fixed_k.get() }),
            _ => json!({ "kind": "none" }),
        };
        json!({
            "scope": scope,
            "roles": roles.get(),
            "params": {
                "dark_scaling": dark,
                "flat_normalization": { "kind": flat_norm.get() },
                "pedestal": pedestal.get(),
                "clip_negative": clip_negative.get(),
                "cosmetic": cosmetic_on.get().then(|| json!({
                    "hot_sigma": hot_sigma.get(),
                    "cold_sigma": cold_sigma.get(),
                    "cfa_aware": cfa_aware.get(),
                })),
                "flat_min_divisor": flat_min_divisor.get(),
                "output": output.get(),
            },
            "allow_missing": allow_missing.get(),
            "force": force.get(),
        })
    };

    Effect::new(move |_| {
        let body = request();
        leptos::task::spawn_local(async move {
            match api::post_json::<Value>("/api/calibrate/preview", &body).await {
                Ok(v) => plan.set(Some(v)),
                Err(e) => error.set(Some(e)),
            }
        });
    });

    let submit = move |_| {
        error.set(None);
        progress.set(None);
        let body = request();
        leptos::task::spawn_local(async move {
            match api::post_json::<Value>("/api/calibrate", &body).await {
                Ok(v) => active_job.set(api::i(&v, "job_id")),
                Err(e) => error.set(Some(e)),
            }
        });
    };

    let cancel = move |_| {
        if let Some(id) = active_job.get() {
            leptos::task::spawn_local(async move {
                let _ = api::delete(&format!("/api/ingest/{id}")).await;
            });
        }
    };

    view! {
        <div class="panel p-sp-4">
            <h2 class="section-title">"Calibrate lights"</h2>
            <p class="mt-sp-1 text-xs text-text-faint">
                {if session_id.is_some() {
                    "Applies this session's masters to this session's lights: "
                } else {
                    "Applies the masters the matcher assigned: "
                }}
                <span class="font-mono">"(light − bias − k·dark) / flat"</span>
                ". Originals are never modified — each calibrated frame is a new file."
            </p>

            <div class="mt-sp-4 space-y-sp-3">
                <div>
                    <label class="text-xs text-text-muted">"Roles to apply"</label>
                    <div class="mt-sp-1 flex flex-wrap gap-sp-3">
                        {["bias", "dark", "flat"].iter().map(|r| {
                            let r = r.to_string();
                            let r2 = r.clone();
                            let label = r.clone();
                            view! {
                                <label class="flex items-center gap-sp-1 text-sm">
                                    <input type="checkbox"
                                        prop:checked=move || roles.get().contains(&r2)
                                        on:change=move |ev| {
                                            let on = event_target_checked(&ev);
                                            let r = r.clone();
                                            roles.update(|v| {
                                                v.retain(|x| *x != r);
                                                if on { v.push(r); }
                                            });
                                        } />
                                    {label}
                                </label>
                            }
                        }).collect_view()}
                    </div>
                    <p class="mt-sp-1 text-xs text-text-faint">
                        "Dropping flat is a legitimate thing to do when the flats have not \
                         been shot yet."
                    </p>
                </div>

                <Choice label="Dark scaling" value=dark_scaling options=vec![
                    ("none", "None (k = 1)",
                     "The right answer for a dark matched on exposure and temperature. \
                      Scaling one that was not matched hides the mismatch."),
                    ("exposure", "By exposure",
                     "k = light exposure ÷ dark exposure. Needs a bias-subtracted dark: \
                      only the thermal signal grows with time."),
                    ("auto", "Automatic",
                     "Measure k from the two frames' thermal signal, below the stars. \
                      For a dark whose temperature was close but not equal."),
                    ("fixed", "Fixed", "Use a value you choose."),
                ] />

                {move || (dark_scaling.get() == "auto").then(|| view! {
                    <NumberField label="Maximum ratio" value=max_ratio step=0.5 />
                })}
                {move || (dark_scaling.get() == "fixed").then(|| view! {
                    <NumberField label="k" value=fixed_k step=0.1 />
                })}
                {move || (dark_scaling.get() != "none").then(|| view! {
                    <div class="text-xs text-state-warn">
                        "Scaling only works with a bias-subtracted master dark. Lights whose \
                         assigned dark still contains its bias will be reported as failures \
                         rather than calibrated wrongly."
                    </div>
                })}

                <Choice label="Flat normalization" value=flat_norm options=vec![
                    ("median", "Median",
                     "More robust than the mean when the flat has dust motes or a bright edge."),
                    ("mean", "Mean", "Divide the flat by its own average level."),
                    ("cfa_per_channel", "Per CFA channel",
                     "Normalise each Bayer channel separately, so an OSC flat does not bake \
                      its channel imbalance into every light. Off by default: most stackers \
                      expect a single-value flat and do colour balance later."),
                ] />

                <div class="grid grid-cols-2 gap-sp-2">
                    <NumberField label="Divisor floor" value=flat_min_divisor step=0.01 />
                    <NumberField label="Pedestal (ADU)" value=pedestal step=10.0 />
                </div>
                <p class="text-xs text-text-faint">
                    "The divisor floor stops a vignetted corner near zero from turning into a \
                     hundred-thousand-ADU spike."
                </p>

                <label class="flex items-start gap-sp-2 text-sm">
                    <input type="checkbox" class="mt-[3px]"
                        prop:checked=move || clip_negative.get()
                        on:change=move |ev| clip_negative.set(event_target_checked(&ev)) />
                    <span>
                        "Clip negatives to zero"
                        <span class="block text-xs text-text-faint">
                            "Off by default: negative values are real noise, and clipping \
                             them biases the background estimate of whatever stacks these next."
                        </span>
                    </span>
                </label>

                <label class="flex items-start gap-sp-2 text-sm">
                    <input type="checkbox" class="mt-[3px]"
                        prop:checked=move || cosmetic_on.get()
                        on:change=move |ev| cosmetic_on.set(event_target_checked(&ev)) />
                    <span>
                        "Cosmetic correction"
                        <span class="block text-xs text-text-faint">
                            "Replace hot and cold pixels with their neighbours, after the dark \
                             is subtracted and before the flat divides."
                        </span>
                    </span>
                </label>

                {move || cosmetic_on.get().then(|| view! {
                    <div class="pl-sp-4 space-y-sp-2">
                        <div class="grid grid-cols-2 gap-sp-2">
                            <NumberField label="Hot σ" value=hot_sigma step=0.5 />
                            <NumberField label="Cold σ" value=cold_sigma step=0.5 />
                        </div>
                        <label class="flex items-start gap-sp-2 text-sm">
                            <input type="checkbox" class="mt-[3px]"
                                prop:checked=move || cfa_aware.get()
                                on:change=move |ev| cfa_aware.set(event_target_checked(&ev)) />
                            <span>
                                "Colour-array aware"
                                <span class="block text-xs text-text-faint">
                                    "Compare each pixel to its same-colour neighbours. Required \
                                     for a one-shot-colour camera: comparing across a Bayer \
                                     mosaic measures the gap between red and green, which buries \
                                     any real defect."
                                </span>
                            </span>
                        </label>
                    </div>
                })}

                <Choice label="Output" value=output options=vec![
                    ("f32", "32-bit float", "No clipping. Roughly twice the size of a 16-bit original."),
                    ("u16", "16-bit unsigned", "Same size as the original; values are rounded and clamped."),
                ] />

                <div class="flex flex-wrap gap-sp-3">
                    <label class="flex items-center gap-sp-1 text-sm"
                           title="calibrate with whatever masters exist, instead of skipping">
                        <input type="checkbox" prop:checked=move || allow_missing.get()
                            on:change=move |ev| allow_missing.set(event_target_checked(&ev)) />
                        "Proceed without a master"
                    </label>
                    <label class="flex items-center gap-sp-1 text-sm">
                        <input type="checkbox" prop:checked=move || force.get()
                            on:change=move |ev| force.set(event_target_checked(&ev)) />
                        "Recalibrate existing"
                    </label>
                </div>

                <p class="text-xs text-text-faint">
                    "Frames from a cropped readout are skipped: the masters are full-frame and \
                     nothing here re-aligns them."
                </p>
            </div>

            {move || plan.get().map(|p| view! {
                <div class="mt-sp-3 border-t border-border-base pt-sp-3">
                    <div class="text-sm text-text-dim">
                        {api::i(&p, "ready").unwrap_or(0)}" of "
                        {api::i(&p, "total_lights").unwrap_or(0)}" lights ready · "
                        {api::format_bytes(api::f(&p, "estimated_output_bytes").unwrap_or(0.0))}
                        " of output"
                    </div>
                    {p.get("warnings").and_then(|w| w.as_array()).map(|ws| view! {
                        <div class="mt-sp-2 space-y-sp-1">
                            {ws.iter().filter_map(|w| w.as_str()).map(|w| view! {
                                <div class="text-xs text-text-muted">{w.to_string()}</div>
                            }).collect_view()}
                        </div>
                    })}
                </div>
            })}
            {move || error.get().map(|e| view! {
                <div class="mt-sp-2 text-sm text-state-err">{e}</div>
            })}

            <button class="btn btn--primary mt-sp-3 w-full"
                    disabled=move || progress.get().is_some_and(|p|
                        matches!(api::s(&p, "state").as_str(), "queued" | "running"))
                    on:click=submit>"Calibrate"</button>

            {move || progress.get().map(|p| view! {
                <div class="mt-sp-3">
                    <ProgressPanel progress=p on_cancel=cancel />
                </div>
            })}
        </div>
    }
}

// ── Small form controls ──────────────────────────────────────────────────────
//
// Local rather than in `common.rs`: these exist because this page has an unusual
// density of parameters, and a control that carries an explanation under every
// option would be noise anywhere else.

fn event_target_checked(ev: &leptos::ev::Event) -> bool {
    use wasm_bindgen::JsCast;
    ev.target()
        .and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok())
        .map(|i| i.checked())
        .unwrap_or(false)
}

/// A select whose current choice explains itself underneath.
///
/// The explanation is the point. "Winsorized sigma" means nothing on its own,
/// and a form full of such names is a form people set once and never revisit.
#[component]
fn Choice(
    #[prop(into)] label: String,
    value: RwSignal<String>,
    options: Vec<(&'static str, &'static str, &'static str)>,
) -> impl IntoView {
    let descriptions: Vec<(String, String)> = options
        .iter()
        .map(|(k, _, d)| (k.to_string(), d.to_string()))
        .collect();

    view! {
        <div>
            <label class="text-xs text-text-muted">{label}</label>
            <select
                class="input mt-sp-1 w-full"
                on:change=move |ev| value.set(event_target_value(&ev))
            >
                {options.iter().map(|(k, l, _)| {
                    let k = k.to_string();
                    view! {
                        <option value=k.clone() selected=move || value.get() == k>{*l}</option>
                    }
                }).collect_view()}
            </select>
            <p class="mt-sp-1 text-xs text-text-faint">
                {move || descriptions.iter()
                    .find(|(k, _)| *k == value.get())
                    .map(|(_, d)| d.clone())
                    .unwrap_or_default()}
            </p>
        </div>
    }
}

#[component]
fn NumberField(#[prop(into)] label: String, value: RwSignal<f64>, step: f64) -> impl IntoView {
    view! {
        <div>
            <label class="text-xs text-text-muted">{label}</label>
            <input type="number" class="input mt-sp-1 w-full" step=step
                prop:value=move || value.get()
                on:input=move |ev| {
                    if let Ok(v) = event_target_value(&ev).parse::<f64>() {
                        value.set(v);
                    }
                } />
        </div>
    }
}

#[component]
fn IntField(#[prop(into)] label: String, value: RwSignal<i64>) -> impl IntoView {
    view! {
        <div>
            <label class="text-xs text-text-muted">{label}</label>
            <input type="number" class="input mt-sp-1 w-full" step="1"
                prop:value=move || value.get()
                on:input=move |ev| {
                    if let Ok(v) = event_target_value(&ev).parse::<i64>() {
                        value.set(v);
                    }
                } />
        </div>
    }
}

#[component]
fn TextField(#[prop(into)] label: String, value: RwSignal<String>) -> impl IntoView {
    view! {
        <div>
            <label class="text-xs text-text-muted">{label}</label>
            <input type="text" class="input mt-sp-1 w-full"
                prop:value=move || value.get()
                on:input=move |ev| value.set(event_target_value(&ev)) />
        </div>
    }
}
