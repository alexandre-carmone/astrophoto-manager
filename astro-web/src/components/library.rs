//! The library tab: a filterable thumbnail grid with a detail panel.
//!
//! This is where the tool answers "what have I actually got", so the filter
//! sidebar covers every axis the user thinks in — target, gear, date, sky
//! quality, and frame quality — and the running total is always visible.

use leptos::prelude::*;
use serde_json::{Value, json};

use crate::api;
use crate::components::common::{Field, FilterChip, Load, QualityChips, bump_revision, fetch_into};
use crate::components::fields::SuggestionCard;

/// Everything the sidebar can constrain. Held as one struct so a change to any
/// field triggers exactly one refetch.
#[derive(Clone, Debug, Default, PartialEq)]
struct Filters {
    frame_type: Option<String>,
    target_id: Option<i64>,
    filter_id: Option<i64>,
    train_id: Option<i64>,
    session_id: Option<i64>,
    date_from: String,
    date_to: String,
    bortle_max: Option<i64>,
    hfr_max: Option<f64>,
    search: String,
    include_rejected: bool,
    sort: String,
}

impl Filters {
    fn to_query(&self) -> String {
        let mut parts = vec![format!("limit=300")];
        macro_rules! push {
            ($opt:expr, $name:literal) => {
                if let Some(v) = &$opt {
                    parts.push(format!("{}={}", $name, v));
                }
            };
        }
        push!(self.frame_type, "frame_type");
        push!(self.target_id, "target_id");
        push!(self.filter_id, "filter_id");
        push!(self.train_id, "optical_train_id");
        push!(self.session_id, "session_id");
        push!(self.bortle_max, "bortle_max");
        push!(self.hfr_max, "hfr_max");

        if !self.date_from.is_empty() {
            parts.push(format!("date_from={}", self.date_from));
        }
        if !self.date_to.is_empty() {
            // The stored timestamp has a time component, so an inclusive
            // end-of-day bound needs the whole day appended.
            parts.push(format!("date_to={}T23:59:59Z", self.date_to));
        }
        if !self.search.is_empty() {
            parts.push(format!("search={}", self.search));
        }
        if self.include_rejected {
            parts.push("include_rejected=true".into());
        }
        if !self.sort.is_empty() {
            parts.push(format!("sort={}", self.sort));
        }
        format!("/api/frames?{}", parts.join("&"))
    }
}

#[component]
pub fn LibraryTab() -> impl IntoView {
    let filters = RwSignal::new(Filters::default());
    let frames = RwSignal::new(Load::<Value>::Idle);
    let selected = RwSignal::new(None::<Value>);
    let revision = use_context::<RwSignal<u32>>().unwrap_or_else(|| RwSignal::new(0));

    Effect::new(move |_| {
        revision.get();
        let url = filters.get().to_query();
        fetch_into(frames, url);
    });

    // Reference data for the sidebar dropdowns.
    let targets = RwSignal::new(Load::<Vec<Value>>::Idle);
    let equipment = RwSignal::new(Load::<Value>::Idle);
    let trains = RwSignal::new(Load::<Vec<Value>>::Idle);
    let sessions = RwSignal::new(Load::<Vec<Value>>::Idle);
    Effect::new(move |_| {
        revision.get();
        fetch_into(targets, "/api/targets".to_string());
        fetch_into(equipment, "/api/equipment".to_string());
        fetch_into(trains, "/api/trains".to_string());
        fetch_into(sessions, "/api/sessions".to_string());
    });

    view! {
        <div class="h-full flex min-h-0">
            <Sidebar filters=filters targets=targets equipment=equipment
                     trains=trains sessions=sessions />
            <section class="flex-1 min-w-0 flex flex-col">
                <ResultBar frames=frames filters=filters />
                <div class="flex-1 min-h-0 overflow-y-auto p-sp-3 space-y-sp-3">
                    <ReviewQueue />
                    <TrashPanel />
                    <Grid frames=frames selected=selected />
                </div>
            </section>
            {move || selected.get().map(|frame| view! {
                <DetailPanel frame=frame selected=selected targets=targets
                             equipment=equipment trains=trains sessions=sessions />
            })}
        </div>
    }
}

// ── Sidebar ──────────────────────────────────────────────────────────────────

const LABEL: &str = "text-xs text-text-muted mb-sp-1 block";
const SECTION: &str = "px-sp-3 py-sp-3 border-b border-border-base";

#[component]
fn Sidebar(
    filters: RwSignal<Filters>,
    targets: RwSignal<Load<Vec<Value>>>,
    equipment: RwSignal<Load<Value>>,
    trains: RwSignal<Load<Vec<Value>>>,
    sessions: RwSignal<Load<Vec<Value>>>,
) -> impl IntoView {
    view! {
        <aside class="w-[260px] shrink-0 border-r border-border-base bg-bg-elev-1 overflow-y-auto">
            <div class=SECTION>
                <label class=LABEL>"Search"</label>
                <input
                    class="input"
                    placeholder="target, object, path…"
                    prop:value=move || filters.get().search
                    on:input=move |ev| {
                        let v = event_target_value(&ev);
                        filters.update(|f| f.search = v);
                    }
                />
            </div>

            <div class=SECTION>
                <label class=LABEL>"Frame type"</label>
                <div class="flex flex-wrap gap-sp-1">
                    {["light", "dark", "flat", "bias", "darkflat"].iter().map(|t| {
                        let kind = t.to_string();
                        let label = kind.clone();
                        view! {
                            <button
                                class=move || {
                                    let on = filters.get().frame_type.as_deref() == Some(kind.as_str());
                                    format!("badge cursor-pointer {}",
                                        if on { "text-accent border-border-accent" } else { "" })
                                }
                                on:click={
                                    let kind = t.to_string();
                                    move |_| filters.update(|f| {
                                        // Clicking the active type clears it, so
                                        // the same control both sets and unsets.
                                        f.frame_type = if f.frame_type.as_deref() == Some(kind.as_str()) {
                                            None
                                        } else {
                                            Some(kind.clone())
                                        };
                                    })
                                }
                            >{label}</button>
                        }
                    }).collect_view()}
                </div>
            </div>

            <div class=SECTION>
                <label class=LABEL>"Target"</label>
                <select
                    class="input"
                    on:change=move |ev| {
                        let v = event_target_value(&ev).parse::<i64>().ok();
                        filters.update(|f| f.target_id = v);
                    }
                >
                    <option value="">"All targets"</option>
                    {move || targets.get().ready().map(|list| {
                        list.iter().map(|t| {
                            let id = api::i(t, "id").unwrap_or(0);
                            let name = api::s(t, "name");
                            let n = api::i(t, "light_count").unwrap_or(0);
                            view! { <option value=id.to_string()>{format!("{name} ({n})")}</option> }
                        }).collect_view()
                    })}
                </select>
            </div>

            <div class=SECTION>
                <label class=LABEL>"Filter"</label>
                <select
                    class="input"
                    on:change=move |ev| {
                        let v = event_target_value(&ev).parse::<i64>().ok();
                        filters.update(|f| f.filter_id = v);
                    }
                >
                    <option value="">"All filters"</option>
                    {move || equipment.get().ready().and_then(|e| {
                        e.get("filters")?.as_array().map(|list| {
                            list.iter().map(|f| {
                                let id = api::i(f, "id").unwrap_or(0);
                                let name = api::s(f, "name");
                                view! { <option value=id.to_string()>{name}</option> }
                            }).collect_view()
                        })
                    })}
                </select>
            </div>

            <div class=SECTION>
                <label class=LABEL>"Session"</label>
                <select
                    class="input"
                    on:change=move |ev| {
                        let v = event_target_value(&ev).parse::<i64>().ok();
                        filters.update(|f| f.session_id = v);
                    }
                >
                    <option value="">"All sessions"</option>
                    {move || sessions.get().ready().map(|list| {
                        list.iter().map(|s| view! {
                            <option value=api::i(s, "id").unwrap_or(0).to_string()>
                                {session_label(s)}
                            </option>
                        }).collect_view()
                    })}
                </select>
            </div>

            <div class=SECTION>
                <label class=LABEL>"Optical train"</label>
                <select
                    class="input"
                    on:change=move |ev| {
                        let v = event_target_value(&ev).parse::<i64>().ok();
                        filters.update(|f| f.train_id = v);
                    }
                >
                    <option value="">"All trains"</option>
                    {move || trains.get().ready().map(|list| {
                        list.iter().map(|t| {
                            let id = api::i(t, "id").unwrap_or(0);
                            let name = api::s(t, "name");
                            view! { <option value=id.to_string()>{name}</option> }
                        }).collect_view()
                    })}
                </select>
            </div>

            <div class=SECTION>
                <label class=LABEL>"Date range"</label>
                // min-w-0 on the children: a date input's intrinsic minimum width
                // exceeds half the sidebar, and without this the flex row refuses
                // to shrink and pushes a horizontal scrollbar into the sidebar.
                <div class="flex gap-sp-2">
                    <input
                        type="date" class="input min-w-0"
                        prop:value=move || filters.get().date_from
                        on:input=move |ev| {
                            let v = event_target_value(&ev);
                            filters.update(|f| f.date_from = v);
                        }
                    />
                    <input
                        type="date" class="input min-w-0"
                        prop:value=move || filters.get().date_to
                        on:input=move |ev| {
                            let v = event_target_value(&ev);
                            filters.update(|f| f.date_to = v);
                        }
                    />
                </div>
            </div>

            <div class=SECTION>
                <label class=LABEL>"Sky darkness (max Bortle)"</label>
                <select
                    class="input"
                    on:change=move |ev| {
                        let v = event_target_value(&ev).parse::<i64>().ok();
                        filters.update(|f| f.bortle_max = v);
                    }
                >
                    <option value="">"Any"</option>
                    {(1..=9).map(|b| view! {
                        <option value=b.to_string()>{format!("{b} or darker")}</option>
                    }).collect_view()}
                </select>
            </div>

            <div class=SECTION>
                <label class=LABEL>"Max HFR"</label>
                <input
                    class="input" type="number" step="0.1" placeholder="any"
                    on:input=move |ev| {
                        let v = event_target_value(&ev).parse::<f64>().ok();
                        filters.update(|f| f.hfr_max = v);
                    }
                />
            </div>

            <div class=SECTION>
                <label class="flex items-center gap-sp-2 text-sm text-text-dim cursor-pointer">
                    <input
                        type="checkbox"
                        prop:checked=move || filters.get().include_rejected
                        on:change=move |ev| {
                            let v = event_target_checked(&ev);
                            filters.update(|f| f.include_rejected = v);
                        }
                    />
                    "Show rejected frames"
                </label>
            </div>

            <div class="px-sp-3 py-sp-3">
                <button
                    class="btn w-full"
                    on:click=move |_| filters.set(Filters::default())
                >"Clear filters"</button>
            </div>
        </aside>
    }
}

// ── Result bar ───────────────────────────────────────────────────────────────

#[component]
fn ResultBar(frames: RwSignal<Load<Value>>, filters: RwSignal<Filters>) -> impl IntoView {
    view! {
        <div class="shrink-0 flex items-center gap-sp-3 px-sp-4 h-[44px] border-b border-border-base bg-bg-elev-1">
            {move || match frames.get() {
                Load::Ready(v) => {
                    let list = v.get("frames").and_then(|f| f.as_array()).cloned().unwrap_or_default();
                    let total = api::i(&v, "total").unwrap_or(0);
                    let shown = list.len();
                    // Sum what is on screen, not the whole matching set: it is
                    // the number the user can actually see and verify.
                    let exposure: f64 = list.iter()
                        .filter_map(|f| api::f(f, "exposure_s"))
                        .sum();
                    view! {
                        <span class="text-sm text-text-dim">
                            {if total as usize > shown {
                                format!("{shown} of {total} frames")
                            } else {
                                format!("{total} frames")
                            }}
                        </span>
                        <span class="text-sm text-accent font-mono">
                            {api::format_duration(exposure)}
                        </span>
                    }.into_any()
                }
                Load::Failed(e) => view! { <span class="text-sm text-state-err">{e}</span> }.into_any(),
                _ => view! { <span class="text-sm text-text-faint">"Loading…"</span> }.into_any(),
            }}

            <select
                class="input ml-auto w-[180px]"
                on:change=move |ev| {
                    let v = event_target_value(&ev);
                    filters.update(|f| f.sort = v);
                }
            >
                <option value="">"Newest first"</option>
                <option value="date_asc">"Oldest first"</option>
                <option value="hfr">"Best HFR"</option>
                <option value="eccentricity">"Roundest stars"</option>
                <option value="rating">"Highest rated"</option>
                <option value="exposure">"Longest exposure"</option>
                <option value="session">"By session"</option>
            </select>
        </div>
    }
}

// ── Grid ─────────────────────────────────────────────────────────────────────

#[component]
fn Grid(frames: RwSignal<Load<Value>>, selected: RwSignal<Option<Value>>) -> impl IntoView {
    view! {
        {move || match frames.get() {
            Load::Ready(v) => {
                let list: Vec<Value> = v.get("frames")
                    .and_then(|f| f.as_array())
                    .cloned()
                    .unwrap_or_default();
                if list.is_empty() {
                    return view! {
                        <div class="p-sp-6 text-center text-sm text-text-faint">
                            "No frames match these filters."
                        </div>
                    }.into_any();
                }
                view! {
                    <div class="grid gap-sp-3"
                         style="grid-template-columns: repeat(auto-fill, minmax(180px, 1fr))">
                        {list.into_iter().map(|frame| view! {
                            <FrameTile frame=frame selected=selected />
                        }).collect_view()}
                    </div>
                }.into_any()
            }
            Load::Failed(e) => view! {
                <div class="p-sp-6 text-sm text-state-err">{e}</div>
            }.into_any(),
            _ => view! {
                <div class="p-sp-6 text-sm text-text-faint">"Loading frames…"</div>
            }.into_any(),
        }}
    }
}

#[component]
fn FrameTile(frame: Value, selected: RwSignal<Option<Value>>) -> impl IntoView {
    let id = api::i(&frame, "id").unwrap_or(0);
    let hash = api::s(&frame, "content_hash");
    let thumb_ready = api::s(&frame, "thumb_state") == "ok";
    let rejected = api::b(&frame, "is_rejected");
    let needs_review = api::b(&frame, "needs_review");
    let target = api::opt_s(&frame, "target_name").unwrap_or_else(|| "—".into());
    let filter_name = api::opt_s(&frame, "filter_name");
    let filter_kind = api::s(&frame, "filter_kind");
    let exposure = api::f(&frame, "exposure_s").unwrap_or(0.0);
    let date = api::format_timestamp(&api::s(&frame, "date_obs_utc"));
    let frame_type = api::s(&frame, "frame_type");

    let click_frame = frame.clone();
    let is_selected = move || {
        selected
            .get()
            .and_then(|f| api::i(&f, "id"))
            .map(|s| s == id)
            .unwrap_or(false)
    };

    view! {
        <button
            class=move || format!(
                "panel overflow-hidden text-left transition-colors duration-fast hover:border-border-strong {} {}",
                if is_selected() { "border-border-accent" } else { "" },
                if rejected { "opacity-40" } else { "" },
            )
            on:click=move |_| selected.set(Some(click_frame.clone()))
        >
            <div class="relative aspect-[3/2] bg-bg-input">
                {if thumb_ready {
                    view! {
                        <img
                            src=format!("/api/thumb/{hash}")
                            class="w-full h-full object-cover"
                            loading="lazy"
                        />
                    }.into_any()
                } else {
                    // Frames appear in the grid before their pixels have been
                    // read; the placeholder is what makes a large import feel
                    // immediate rather than stalled.
                    view! {
                        <div class="w-full h-full flex items-center justify-center text-xs text-text-faint">
                            "processing…"
                        </div>
                    }.into_any()
                }}
                {needs_review.then(|| view! {
                    <span class="absolute top-sp-1 right-sp-1 badge text-state-warn bg-bg">"review"</span>
                })}
                {(frame_type != "light").then(|| view! {
                    <span class="absolute top-sp-1 left-sp-1 badge bg-bg">{frame_type.clone()}</span>
                })}
            </div>

            <div class="p-sp-2 space-y-sp-1">
                <div class="flex items-center justify-between gap-sp-2">
                    <span class="text-sm text-text truncate">{target}</span>
                    {filter_name.map(|n| view! { <FilterChip name=n kind=filter_kind.clone() /> })}
                </div>
                <div class="flex items-center justify-between text-xs text-text-muted font-mono">
                    <span>{api::format_exposure(exposure)}</span>
                    <span>{date}</span>
                </div>
                <QualityChips frame=frame.clone() />
            </div>
        </button>
    }
}

// ── Detail panel ─────────────────────────────────────────────────────────────

#[component]
fn DetailPanel(
    frame: Value,
    selected: RwSignal<Option<Value>>,
    targets: RwSignal<Load<Vec<Value>>>,
    equipment: RwSignal<Load<Value>>,
    trains: RwSignal<Load<Vec<Value>>>,
    sessions: RwSignal<Load<Vec<Value>>>,
) -> impl IntoView {
    let id = api::i(&frame, "id").unwrap_or(0);
    let hash = api::s(&frame, "content_hash");

    let calibration = RwSignal::new(Load::<Vec<Value>>::Idle);
    let headers = RwSignal::new(Load::<Vec<Value>>::Idle);
    let show_headers = RwSignal::new(false);

    Effect::new(move |_| {
        fetch_into(calibration, format!("/api/frames/{id}/calibration"));
    });
    Effect::new(move |_| {
        if show_headers.get() {
            fetch_into(headers, format!("/api/frames/{id}/headers"));
        }
    });

    let reject = {
        let currently_rejected = api::b(&frame, "is_rejected");
        move |_| {
            leptos::task::spawn_local(async move {
                let _ = api::patch_json::<Value>(
                    &format!("/api/frames/{id}"),
                    &json!({ "is_rejected": !currently_rejected }),
                )
                .await;
                bump_revision();
                selected.set(None);
            });
        }
    };

    let set_rating = move |stars: i64| {
        leptos::task::spawn_local(async move {
            let _ = api::patch_json::<Value>(
                &format!("/api/frames/{id}"),
                &json!({ "rating": stars }),
            )
            .await;
            bump_revision();
        });
    };

    let current_rating = api::i(&frame, "rating").unwrap_or(0);

    // Re-queue just this frame. Cheap to offer, because it rides the same
    // deferred queue an import uses.
    let solve_again = move |_| {
        leptos::task::spawn_local(async move {
            let _ = api::post_json::<Value>(
                "/api/frames/solve",
                &json!({ "frame_ids": [id], "force": true }),
            )
            .await;
            bump_revision();
        });
    };

    // Deletion is reversible, so it needs a confirm step but not a scary one:
    // the second click says where the frame is going and for how long.
    let confirming = RwSignal::new(false);
    let delete = move |_| {
        leptos::task::spawn_local(async move {
            let _ = api::delete(&format!("/api/frames/{id}")).await;
            bump_revision();
            selected.set(None);
        });
    };

    view! {
        <aside class="w-[360px] shrink-0 border-l border-border-base bg-bg-elev-1 overflow-y-auto">
            <div class="flex items-center gap-sp-2 px-sp-3 h-[44px] border-b border-border-base">
                <span class="section-title">"Frame "{id}</span>
                <button class="btn ml-auto" on:click=move |_| selected.set(None)>"Close"</button>
            </div>

            {(api::s(&frame, "thumb_state") == "ok").then(|| view! {
                <img src=format!("/api/thumb/{hash}") class="w-full" />
            })}

            <div class="p-sp-3 space-y-sp-1 border-b border-border-base">
                <Field label="Target" value=api::s(&frame, "target_name") />
                <Field label="Panel" value=api::i(&frame, "panel_index")
                    .map(|p| format!("{p}")).unwrap_or_default() />
                <Field label="Type" value=api::s(&frame, "frame_type") />
                <Field label="Filter" value=api::s(&frame, "filter_name") />
                <Field label="Exposure" value=api::f(&frame, "exposure_s")
                    .map(api::format_exposure).unwrap_or_default() />
                <Field label="Gain / offset" value=format!("{} / {}",
                    api::i(&frame, "gain").map(|g| g.to_string()).unwrap_or("—".into()),
                    api::i(&frame, "offset_adu").map(|o| o.to_string()).unwrap_or("—".into())) />
                <Field label="Binning" value=format!("{}x{}",
                    api::i(&frame, "bin_x").unwrap_or(1), api::i(&frame, "bin_y").unwrap_or(1)) />
                <Field label="Sensor temp" value=api::f(&frame, "ccd_temp_c")
                    .map(|t| format!("{t:.1} °C")).unwrap_or_default() />
                <Field label="Set point" value=api::f(&frame, "set_temp_c")
                    .map(|t| format!("{t:.1} °C")).unwrap_or_default() />
                <Field label="Observed" value=api::format_timestamp(&api::s(&frame, "date_obs_utc")) />
                <Field label="Session" value={
                    let night = api::s(&frame, "night_of");
                    match api::opt_s(&frame, "session_name") {
                        Some(name) if night.is_empty() => name,
                        Some(name) => format!("{name} · {night}"),
                        None => night,
                    }
                } />
                <Field label="Site" value=api::s(&frame, "site_name") />
                <Field label="Bortle" value=api::i(&frame, "effective_bortle")
                    .map(|b| b.to_string()).unwrap_or_default() />
                <Field label="Train" value=api::s(&frame, "train_name") />
                <Field label="Camera" value=api::s(&frame, "camera_name") />
                <Field label="Plate scale" value=api::f(&frame, "pixel_scale_asec")
                    .map(|s| format!("{s:.2} \"/px")).unwrap_or_default() />
                <Field label="Path" value=api::s(&frame, "path") />
            </div>

            <div class="p-sp-3 border-b border-border-base">
                <div class="section-title mb-sp-2">"Pointing"</div>
                <div class="space-y-sp-1">
                    <Field label="RA / Dec" value={
                        match (api::f(&frame, "ra_j2000_deg"), api::f(&frame, "dec_j2000_deg")) {
                            (Some(ra), Some(dec)) => api::format_ra_dec(ra, dec),
                            _ => String::new(),
                        }
                    } />
                    <Field label="Source" value={
                        // Blank rather than "unknown" when there are no
                        // coordinates at all: there is no source to name.
                        if api::f(&frame, "ra_j2000_deg").is_some() {
                            api::coord_source_label(
                                &api::s(&frame, "coord_source"),
                                api::opt_s(&frame, "solver").as_deref(),
                            ).to_string()
                        } else {
                            String::new()
                        }
                    } />
                    <Field label="Field of view" value={
                        match (api::f(&frame, "fov_w_deg"), api::f(&frame, "fov_h_deg")) {
                            (Some(w), Some(h)) => format!("{w:.2}° × {h:.2}°"),
                            _ => String::new(),
                        }
                    } />
                    <Field label="Rotation" value=api::f(&frame, "rotation_deg")
                        .map(|r| format!("{r:.1}°")).unwrap_or_default() />
                </div>
                {(api::s(&frame, "solve_state") == "failed").then(|| view! {
                    <div class="flex items-center gap-sp-2 pt-sp-2">
                        <span class="badge text-state-warn">"solve failed"</span>
                        <button class="btn ml-auto" on:click=solve_again>"Solve again"</button>
                    </div>
                })}
            </div>

            // Present only once this light has been calibrated. The original
            // above is untouched by that — this is a separate file.
            {api::i(&frame, "calibrated_id").map(|id| view! {
                <div class="p-sp-3 border-b border-border-base flex items-center gap-sp-2">
                    <span class="badge text-state-ok">"calibrated"</span>
                    <a class="btn ml-auto" download=true
                       href=format!("/api/calibrated/{id}/file")>"Download"</a>
                </div>
            })}

            <SuggestionCard frame=frame.clone() />

            <div class="p-sp-3 border-b border-border-base">
                <div class="section-title mb-sp-2">"Quality"</div>
                <div class="space-y-sp-1">
                    <Field label="HFR" value=api::f(&frame, "hfr_px")
                        .map(|v| format!("{v:.2} px")).unwrap_or_default() />
                    <Field label="FWHM" value=api::f(&frame, "fwhm_arcsec")
                        .map(|v| format!("{v:.2} \"")).unwrap_or_default() />
                    <Field label="Eccentricity" value=api::f(&frame, "eccentricity")
                        .map(|v| format!("{v:.3}")).unwrap_or_default() />
                    <Field label="Stars" value=api::i(&frame, "star_count")
                        .map(|v| v.to_string()).unwrap_or_default() />
                    <Field label="Background" value=api::f(&frame, "background_median")
                        .map(|v| format!("{v:.0} ADU")).unwrap_or_default() />
                </div>
            </div>

            <div class="p-sp-3 border-b border-border-base">
                <div class="section-title mb-sp-2">"Calibration"</div>
                <CalibrationSummary calibration=calibration />
            </div>

            <div class="p-sp-3 border-b border-border-base space-y-sp-2">
                <div class="section-title">"Curation"</div>
                <div class="flex items-center gap-sp-1">
                    {(0..=5).map(|n| view! {
                        <button
                            class=move || format!("badge cursor-pointer {}",
                                if n <= current_rating && n > 0 { "text-accent" } else { "text-text-faint" })
                            on:click=move |_| set_rating(n)
                        >{if n == 0 { "clear".to_string() } else { "★".to_string() }}</button>
                    }).collect_view()}
                </div>
                <button class="btn w-full" on:click=reject>
                    {if api::b(&frame, "is_rejected") { "Un-reject frame" } else { "Reject frame" }}
                </button>
            </div>

            <EditFrame frame=frame.clone() selected=selected targets=targets
                       equipment=equipment trains=trains sessions=sessions />

            <div class="p-sp-3 border-b border-border-base">
                {move || if confirming.get() {
                    view! {
                        <div class="space-y-sp-2">
                            <p class="text-xs text-text-faint">
                                "This moves the frame to the trash. It stays there, restorable, \
                                 until the retention window runs out."
                            </p>
                            <div class="flex gap-sp-2">
                                <button class="btn btn--danger flex-1" on:click=delete>"Delete"</button>
                                <button class="btn flex-1"
                                        on:click=move |_| confirming.set(false)>"Cancel"</button>
                            </div>
                        </div>
                    }.into_any()
                } else {
                    view! {
                        <button class="btn btn--danger w-full"
                                on:click=move |_| confirming.set(true)>"Delete frame"</button>
                    }.into_any()
                }}
            </div>

            <div class="p-sp-3">
                <button
                    class="btn w-full"
                    on:click=move |_| show_headers.update(|v| *v = !*v)
                >
                    {move || if show_headers.get() { "Hide FITS header" } else { "Show FITS header" }}
                </button>
                {move || show_headers.get().then(|| view! {
                    <div class="mt-sp-2 max-h-[400px] overflow-y-auto font-mono text-xs">
                        {match headers.get() {
                            Load::Ready(cards) => cards.iter().map(|c| view! {
                                <div class="flex gap-sp-2 py-[1px]">
                                    <span class="text-accent-dim w-[90px] shrink-0">
                                        {api::s(c, "keyword")}
                                    </span>
                                    <span class="text-text-dim break-all">{api::s(c, "value")}</span>
                                </div>
                            }).collect_view().into_any(),
                            Load::Failed(e) => view! {
                                <div class="text-state-err">{e}</div>
                            }.into_any(),
                            _ => view! { <div class="text-text-faint">"Loading…"</div> }.into_any(),
                        }}
                    </div>
                })}
            </div>
        </aside>
    }
}

/// What this frame is calibrated with, and the rules that decided it.
#[component]
fn CalibrationSummary(calibration: RwSignal<Load<Vec<Value>>>) -> impl IntoView {
    view! {
        {move || match calibration.get() {
            Load::Ready(list) if list.is_empty() => view! {
                <div class="text-sm text-text-faint">
                    "No calibration matched. See the Calibration tab for why."
                </div>
            }.into_any(),
            Load::Ready(list) => list.iter().map(|a| {
                let role = api::s(a, "role");
                let score = api::f(a, "score").unwrap_or(0.0);
                let master = api::opt_s(a, "master_name");
                let count = api::i(a, "group_frame_count");
                let pinned = api::b(a, "is_pinned");
                // Reasons are the matcher's own rule list, unwrapped by the API.
                let reasons: Vec<Value> = a.get("reasons")
                    .and_then(|r| r.as_array())
                    .cloned()
                    .unwrap_or_default();

                view! {
                    <div class="mb-sp-3">
                        <div class="flex items-center gap-sp-2">
                            <span class="text-sm text-text-dim w-[70px]">{role}</span>
                            <span class="text-sm text-text truncate">
                                {master.unwrap_or_else(|| match count {
                                    Some(n) => format!("{n} raw frames"),
                                    None => "—".into(),
                                })}
                            </span>
                            // Score 0 is a perfect match; anything above it is a
                            // compromise the user may want to see explained.
                            <span class=format!("badge ml-auto {}",
                                if score <= 0.0 { "text-state-ok" } else { "text-text-muted" })>
                                {format!("{score:.1}")}
                            </span>
                            {pinned.then(|| view! { <span class="badge text-accent">"pinned"</span> })}
                        </div>
                        {(!reasons.is_empty()).then(|| view! {
                            <div class="mt-sp-1 pl-[70px] space-y-[1px]">
                                {reasons.iter().map(|r| {
                                    let name = api::s(r, "name").replace('_', " ");
                                    let detail = api::opt_s(r, "detail");
                                    let penalty = api::f(r, "penalty").unwrap_or(0.0);
                                    view! {
                                        <div class="text-xs text-text-faint">
                                            {detail.unwrap_or(name)}
                                            " (+"{format!("{penalty:.1}")}")"
                                        </div>
                                    }
                                }).collect_view()}
                            </div>
                        })}
                    </div>
                }
            }).collect_view().into_any(),
            Load::Failed(e) => view! { <div class="text-sm text-state-err">{e}</div> }.into_any(),
            _ => view! { <div class="text-sm text-text-faint">"Loading…"</div> }.into_any(),
        }}
    }
}

// ── Editing ──────────────────────────────────────────────────────────────────

/// How a session reads in a dropdown: never blank, never ambiguous.
///
/// Two sessions can share a night now, so the id is always there to tell them
/// apart, and the name — when there is one — is what you actually recognise.
fn session_label(s: &Value) -> String {
    let id = api::i(s, "id").unwrap_or(0);
    let night = api::opt_s(s, "effective_night_of");
    match (api::opt_s(s, "name"), night) {
        (Some(name), Some(night)) => format!("#{id} · {name} · {night}"),
        (Some(name), None) => format!("#{id} · {name}"),
        (None, Some(night)) => format!("#{id} · {night}"),
        (None, None) => format!("#{id} · undated"),
    }
}

/// Correct what a frame is: its session, target, panel, filter or train.
///
/// Collapsed by default, because most frames are classified correctly and the
/// panel is already long. Saving moves the file to match — the tree's shape is
/// derived from exactly these fields, so leaving it behind would make the layout
/// lie about what is in it.
#[component]
fn EditFrame(
    frame: Value,
    selected: RwSignal<Option<Value>>,
    targets: RwSignal<Load<Vec<Value>>>,
    equipment: RwSignal<Load<Value>>,
    trains: RwSignal<Load<Vec<Value>>>,
    sessions: RwSignal<Load<Vec<Value>>>,
) -> impl IntoView {
    let id = api::i(&frame, "id").unwrap_or(0);
    let is_light = api::s(&frame, "frame_type") == "light";
    let target_id = api::i(&frame, "target_id");

    let show = RwSignal::new(false);
    let saving = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);

    // Seeded from the frame so an untouched field is saved as it already is.
    let session = RwSignal::new(api::i(&frame, "session_id"));
    let target = RwSignal::new(target_id);
    let panel = RwSignal::new(api::i(&frame, "panel_id"));
    let filter = RwSignal::new(api::i(&frame, "filter_id"));
    let train = RwSignal::new(api::i(&frame, "optical_train_id"));

    // Panels only make sense within a target, so they are fetched per target.
    let panels = RwSignal::new(Load::<Vec<Value>>::Idle);
    Effect::new(move |_| {
        if let (true, Some(t)) = (show.get(), target.get()) {
            fetch_into(panels, format!("/api/targets/{t}/panels"));
        }
    });

    let save = move |_| {
        saving.set(true);
        error.set(None);
        let mut body = serde_json::Map::new();
        if let Some(v) = session.get() {
            body.insert("session_id".into(), json!(v));
        }
        if let Some(v) = filter.get() {
            body.insert("filter_id".into(), json!(v));
        }
        if let Some(v) = train.get() {
            body.insert("optical_train_id".into(), json!(v));
        }
        // Only lights carry a target or panel; sending them for a dark would be
        // rejected by the schema's own CHECK.
        if is_light {
            if let Some(v) = target.get() {
                body.insert("target_id".into(), json!(v));
            }
            if let Some(v) = panel.get() {
                body.insert("panel_id".into(), json!(v));
            }
        }
        leptos::task::spawn_local(async move {
            let result =
                api::patch_json::<Value>(&format!("/api/frames/{id}"), &Value::Object(body)).await;
            saving.set(false);
            match result {
                Ok(v) => {
                    // Re-seat the selection on the updated row so the panel shows
                    // the new path rather than the one it was filed under before.
                    selected.set(Some(v));
                    bump_revision();
                }
                Err(e) => error.set(Some(e)),
            }
        });
    };

    view! {
        <div class="p-sp-3 border-b border-border-base">
            <button class="btn w-full" on:click=move |_| show.update(|v| *v = !*v)>
                {move || if show.get() { "Cancel edit" } else { "Edit classification" }}
            </button>

            {move || show.get().then(|| view! {
                <div class="mt-sp-3 space-y-sp-3">
                    <div>
                        <label class=LABEL>"Session"</label>
                        <select class="input" on:change=move |ev| {
                            session.set(event_target_value(&ev).parse::<i64>().ok());
                        }>
                            {move || sessions.get().ready().map(|list| {
                                list.iter().map(|s| {
                                    let sid = api::i(s, "id").unwrap_or(0);
                                    view! {
                                        <option value=sid.to_string()
                                                selected=move || session.get() == Some(sid)>
                                            {session_label(s)}
                                        </option>
                                    }
                                }).collect_view()
                            })}
                        </select>
                    </div>

                    {is_light.then(|| view! {
                        <>
                            <div>
                                <label class=LABEL>"Target"</label>
                                <select class="input" on:change=move |ev| {
                                    target.set(event_target_value(&ev).parse::<i64>().ok());
                                    // The old panel belongs to the old target.
                                    panel.set(None);
                                }>
                                    {move || targets.get().ready().map(|list| {
                                        list.iter().map(|t| {
                                            let tid = api::i(t, "id").unwrap_or(0);
                                            view! {
                                                <option value=tid.to_string()
                                                        selected=move || target.get() == Some(tid)>
                                                    {api::s(t, "name")}
                                                </option>
                                            }
                                        }).collect_view()
                                    })}
                                </select>
                            </div>

                            <div>
                                <label class=LABEL>"Panel"</label>
                                <select class="input" on:change=move |ev| {
                                    panel.set(event_target_value(&ev).parse::<i64>().ok());
                                }>
                                    <option value="">"unchanged"</option>
                                    {move || panels.get().ready().map(|list| {
                                        list.iter().map(|p| {
                                            let pid = api::i(p, "id").unwrap_or(0);
                                            let idx = api::i(p, "panel_index").unwrap_or(0);
                                            view! {
                                                <option value=pid.to_string()
                                                        selected=move || panel.get() == Some(pid)>
                                                    {format!("Panel {idx}")}
                                                </option>
                                            }
                                        }).collect_view()
                                    })}
                                </select>
                            </div>
                        </>
                    })}

                    <div>
                        <label class=LABEL>"Filter"</label>
                        <select class="input" on:change=move |ev| {
                            filter.set(event_target_value(&ev).parse::<i64>().ok());
                        }>
                            {move || equipment.get().ready().and_then(|e| {
                                e.get("filters")?.as_array().map(|list| {
                                    list.iter().map(|f| {
                                        let fid = api::i(f, "id").unwrap_or(0);
                                        view! {
                                            <option value=fid.to_string()
                                                    selected=move || filter.get() == Some(fid)>
                                                {api::s(f, "name")}
                                            </option>
                                        }
                                    }).collect_view()
                                })
                            })}
                        </select>
                    </div>

                    <div>
                        <label class=LABEL>"Optical train"</label>
                        <select class="input" on:change=move |ev| {
                            train.set(event_target_value(&ev).parse::<i64>().ok());
                        }>
                            <option value="">"none"</option>
                            {move || trains.get().ready().map(|list| {
                                list.iter().map(|t| {
                                    let tid = api::i(t, "id").unwrap_or(0);
                                    view! {
                                        <option value=tid.to_string()
                                                selected=move || train.get() == Some(tid)>
                                            {api::s(t, "name")}
                                        </option>
                                    }
                                }).collect_view()
                            })}
                        </select>
                    </div>

                    {move || error.get().map(|e| view! {
                        <div class="text-sm text-state-err">{e}</div>
                    })}

                    <button class="btn btn--primary w-full" disabled=move || saving.get()
                            on:click=save>
                        {move || if saving.get() { "Saving…" } else { "Save and re-file" }}
                    </button>
                    <p class="text-xs text-text-faint">
                        "The file moves to match, and calibration matching runs again."
                    </p>
                </div>
            })}
        </div>
    }
}

// ── Trash ────────────────────────────────────────────────────────────────────

/// Deleted frames, and how long is left to change your mind.
///
/// Hidden entirely when the trash is empty: it is a recovery tool, not something
/// to look at every day.
#[component]
fn TrashPanel() -> impl IntoView {
    let trash = RwSignal::new(Load::<Value>::Idle);
    let show = RwSignal::new(false);
    let revision = use_context::<RwSignal<u32>>().unwrap_or_else(|| RwSignal::new(0));

    Effect::new(move |_| {
        revision.get();
        fetch_into(trash, "/api/trash".to_string());
    });

    let act = move |url: &'static str, body: Value| {
        leptos::task::spawn_local(async move {
            let _ = api::post_json::<Value>(url, &body).await;
            bump_revision();
        });
    };

    view! {
        {move || {
            let v = trash.get();
            let Some(v) = v.ready() else { return ().into_any() };
            let list: Vec<Value> = v.get("frames")
                .and_then(|f| f.as_array()).cloned().unwrap_or_default();
            if list.is_empty() {
                return ().into_any();
            }
            let days = api::i(v, "retention_days").unwrap_or(30);
            let count = list.len();

            view! {
                <section class="panel p-sp-3">
                    <button class="flex items-baseline gap-sp-2 w-full text-left"
                            on:click=move |_| show.update(|s| *s = !*s)>
                        <span class="section-title">"Trash"</span>
                        <span class="badge">{count}" frames"</span>
                        <span class="text-xs text-text-faint">
                            "deleted after "{days}" days"
                        </span>
                        <span class="ml-auto text-xs text-text-faint">
                            {move || if show.get() { "hide" } else { "show" }}
                        </span>
                    </button>

                    {move || show.get().then(|| {
                        let list = list.clone();
                        view! {
                            <div class="mt-sp-3">
                                <div class="max-h-[260px] overflow-y-auto">
                                    {list.iter().map(|f| {
                                        let id = api::i(f, "id").unwrap_or(0);
                                        let left = api::i(f, "days_remaining").unwrap_or(0);
                                        let when = api::format_timestamp(&api::s(f, "date_obs_utc"));
                                        let kind = api::s(f, "frame_type");
                                        let target = api::opt_s(f, "target_name");
                                        let session = api::opt_s(f, "session_name")
                                            .or_else(|| api::opt_s(f, "night_of"));
                                        // Under a day left is the point at which
                                        // "I'll deal with it later" stops working.
                                        let urgency = if left <= 1 { "text-state-err" } else { "text-text-faint" };
                                        view! {
                                            <div class="flex items-center gap-sp-2 py-sp-1 border-b border-border-base text-sm">
                                                <span class="badge shrink-0">{kind}</span>
                                                <span class="text-xs font-mono text-text-faint w-[120px] shrink-0">{when}</span>
                                                {target.map(|t| view! { <span class="text-text-dim truncate">{t}</span> })}
                                                {session.map(|s| view! {
                                                    <span class="text-xs text-text-faint truncate">{s}</span>
                                                })}
                                                <span class=format!("text-xs font-mono ml-auto shrink-0 {urgency}")>
                                                    {left.max(0)}"d left"
                                                </span>
                                                <button class="btn shrink-0"
                                                        on:click=move |_| act("/api/trash/restore", json!({ "ids": [id] }))>
                                                    "Restore"
                                                </button>
                                                <button class="btn btn--danger shrink-0"
                                                        on:click=move |_| act("/api/trash/purge", json!({ "ids": [id] }))>
                                                    "Delete now"
                                                </button>
                                            </div>
                                        }
                                    }).collect_view()}
                                </div>

                                <div class="mt-sp-3 flex gap-sp-2">
                                    <button class="btn btn--danger"
                                            on:click=move |_| act("/api/trash/purge", json!({ "all": true }))>
                                        "Empty trash now"
                                    </button>
                                    <span class="text-xs text-text-faint self-center">
                                        "Emptying is permanent: the files are deleted from disk."
                                    </span>
                                </div>
                            </div>
                        }
                    })}
                </section>
            }.into_any()
        }}
    }
}

// ── Review queue ─────────────────────────────────────────────────────────────

/// Frames the importer was not confident about.
///
/// Lives here rather than with importing: reviewing a guess is looking at your
/// library, and the correction you will usually want is one panel away.
#[component]
fn ReviewQueue() -> impl IntoView {
    let queue = RwSignal::new(Load::<Vec<Value>>::Idle);
    let revision = use_context::<RwSignal<u32>>().unwrap_or_else(|| RwSignal::new(0));

    Effect::new(move |_| {
        revision.get();
        fetch_into(queue, "/api/review".to_string());
    });

    let dismiss = move |id: i64| {
        leptos::task::spawn_local(async move {
            let _ = api::patch_json::<Value>(
                &format!("/api/frames/{id}"),
                &json!({ "needs_review": false }),
            )
            .await;
            bump_revision();
        });
    };

    view! {
        {move || match queue.get() {
            Load::Ready(list) if list.is_empty() => ().into_any(),
            Load::Ready(list) => view! {
                <section class="panel p-sp-3">
                    <h2 class="section-title mb-sp-1">"Needs review"</h2>
                    <p class="text-xs text-text-faint mb-sp-3">
                        "These frames were imported, but something about them was guessed rather \
                         than read from the header. Confirm or correct them before they affect \
                         calibration matching."
                    </p>
                    <div class="space-y-sp-1 max-h-[240px] overflow-y-auto">
                        {list.iter().take(100).map(|f| {
                            let id = api::i(f, "id").unwrap_or(0);
                            let confidence = api::f(f, "auto_confidence").unwrap_or(0.0);
                            let target = api::opt_s(f, "target_name")
                                .unwrap_or_else(|| "unidentified".into());
                            let kind = api::s(f, "frame_type");
                            let when = api::format_timestamp(&api::s(f, "date_obs_utc"));
                            view! {
                                <div class="flex items-center gap-sp-2 py-sp-1 border-b border-border-base text-sm">
                                    <span class="badge">{kind}</span>
                                    <span class="text-text-dim truncate">{target}</span>
                                    <span class="text-xs font-mono text-text-faint">{when}</span>
                                    <span class="badge text-state-warn ml-auto">
                                        {format!("{:.0}% sure", confidence * 100.0)}
                                    </span>
                                    <button class="btn" on:click=move |_| dismiss(id)>"OK"</button>
                                </div>
                            }
                        }).collect_view()}
                    </div>
                </section>
            }.into_any(),
            Load::Failed(e) => view! {
                <div class="text-sm text-state-err">{e}</div>
            }.into_any(),
            _ => ().into_any(),
        }}
    }
}
