//! The gear tab: cameras, telescopes, filters, optical trains, and the train
//! event timeline.
//!
//! Two controls here have real consequences and are treated accordingly:
//! toggling a camera's cooling re-partitions its whole dark library, and
//! recording a train event invalidates flats on the other side of it. Both are
//! labelled with what they will do rather than presented as inert settings.

use leptos::prelude::*;
use serde_json::{Value, json};

use crate::api;
use crate::components::common::{Field, Load, bump_revision, fetch_into};

#[component]
pub fn GearTab() -> impl IntoView {
    let equipment = RwSignal::new(Load::<Value>::Idle);
    let trains = RwSignal::new(Load::<Vec<Value>>::Idle);
    let selected_train = RwSignal::new(None::<i64>);
    let revision = use_context::<RwSignal<u32>>().unwrap_or_else(|| RwSignal::new(0));

    Effect::new(move |_| {
        revision.get();
        fetch_into(equipment, "/api/equipment".to_string());
        fetch_into(trains, "/api/trains".to_string());
    });

    view! {
        <div class="h-full flex min-h-0">
            <div class="flex-1 min-w-0 overflow-y-auto p-sp-4 space-y-sp-5">
                <section>
                    <h2 class="section-title mb-sp-2">"Optical trains"</h2>
                    <TrainList trains=trains selected=selected_train />
                </section>

                <section>
                    <h2 class="section-title mb-sp-2">"Cameras"</h2>
                    <CameraList equipment=equipment />
                </section>

                <section>
                    <h2 class="section-title mb-sp-2">"Telescopes"</h2>
                    <SimpleList equipment=equipment key="telescopes" />
                </section>

                <section>
                    <h2 class="section-title mb-sp-2">"Filters"</h2>
                    <FilterList equipment=equipment />
                </section>
            </div>

            {move || selected_train.get().map(|id| view! {
                <TrainPanel train_id=id selected=selected_train trains=trains />
            })}
        </div>
    }
}

#[component]
fn TrainList(trains: RwSignal<Load<Vec<Value>>>, selected: RwSignal<Option<i64>>) -> impl IntoView {
    view! {
        {move || match trains.get() {
            Load::Ready(list) if list.is_empty() => view! {
                <div class="text-sm text-text-faint">"No optical trains yet."</div>
            }.into_any(),
            Load::Ready(list) => view! {
                <div class="grid gap-sp-3"
                     style="grid-template-columns: repeat(auto-fill, minmax(300px, 1fr))">
                    {list.iter().map(|t| {
                        let id = api::i(t, "id").unwrap_or(0);
                        let name = api::s(t, "name");
                        let confirmed = api::b(t, "is_confirmed");
                        let frames = api::i(t, "frame_count").unwrap_or(0);
                        let flats = api::i(t, "flat_count").unwrap_or(0);
                        let focal = api::f(t, "effective_focal_length_mm");
                        // An auto-created train is named "<scope> + <camera>", so
                        // spelling the components out again would just repeat the
                        // heading. Only show them once the user renames the train.
                        let components = format!(
                            "{} + {}",
                            api::s(t, "telescope_name"),
                            api::s(t, "camera_name")
                        );
                        let subtitle = (components != name).then_some(components);

                        view! {
                            <button
                                class=move || format!("panel p-sp-3 text-left hover:border-border-strong transition-colors duration-fast {}",
                                    if selected.get() == Some(id) { "border-border-accent" } else { "" })
                                on:click=move |_| selected.set(Some(id))
                            >
                                <div class="flex items-start justify-between gap-sp-2">
                                    <span class="text-md text-text">{name}</span>
                                    // An unconfirmed train is the failure mode
                                    // that silently orphans flats, so it is
                                    // called out rather than left implicit.
                                    {(!confirmed).then(|| view! {
                                        <span class="badge text-state-warn">"unconfirmed"</span>
                                    })}
                                </div>
                                <div class="mt-sp-2 flex flex-wrap gap-sp-1">
                                    <span class="badge">{frames}" frames"</span>
                                    <span class="badge">{flats}" flats"</span>
                                    {focal.map(|f| view! {
                                        <span class="badge font-mono">{format!("{f:.0} mm")}</span>
                                    })}
                                </div>
                                {subtitle.map(|c| view! {
                                    <div class="mt-sp-2 text-xs text-text-muted">{c}</div>
                                })}
                            </button>
                        }
                    }).collect_view()}
                </div>
            }.into_any(),
            Load::Failed(e) => view! { <div class="text-sm text-state-err">{e}</div> }.into_any(),
            _ => view! { <div class="text-sm text-text-faint">"Loading…"</div> }.into_any(),
        }}
    }
}

#[component]
fn CameraList(equipment: RwSignal<Load<Value>>) -> impl IntoView {
    let toggle_cooled = move |id: i64, now: bool| {
        leptos::task::spawn_local(async move {
            let _ = api::patch_json::<Value>(
                &format!("/api/cameras/{id}"),
                &json!({ "is_cooled": now, "is_confirmed": true }),
            )
            .await;
            bump_revision();
        });
    };

    view! {
        {move || match equipment.get() {
            Load::Ready(e) => {
                let cameras: Vec<Value> = e.get("cameras")
                    .and_then(|c| c.as_array()).cloned().unwrap_or_default();
                if cameras.is_empty() {
                    return view! {
                        <div class="text-sm text-text-faint">"No cameras yet."</div>
                    }.into_any();
                }
                view! {
                    <div class="grid gap-sp-3"
                         style="grid-template-columns: repeat(auto-fill, minmax(320px, 1fr))">
                        {cameras.iter().map(|c| {
                            let id = api::i(c, "id").unwrap_or(0);
                            let name = api::s(c, "name");
                            let cooled = api::b(c, "is_cooled");
                            let confirmed = api::b(c, "is_confirmed");
                            let color = api::b(c, "is_color");

                            view! {
                                <div class="panel p-sp-3">
                                    <div class="flex items-start justify-between gap-sp-2">
                                        <span class="text-md text-text truncate">{name}</span>
                                        {(!confirmed).then(|| view! {
                                            <span class="badge text-state-warn">"unconfirmed"</span>
                                        })}
                                    </div>

                                    <div class="mt-sp-2 space-y-sp-1">
                                        <Field label="Sensor"
                                            value=format!("{} x {} px",
                                                api::i(c, "sensor_width_px").unwrap_or(0),
                                                api::i(c, "sensor_height_px").unwrap_or(0)) />
                                        <Field label="Pixel size" value=api::f(c, "pixel_size_um_x")
                                            .map(|p| format!("{p:.2} µm")).unwrap_or_default() />
                                        <Field label="Colour"
                                            value=if color {
                                                api::opt_s(c, "bayer_pattern").unwrap_or("OSC".into())
                                            } else { "mono".into() } />
                                        <Field label="Amp glow"
                                            value=if api::b(c, "has_amp_glow") { "yes" } else { "no" } />
                                    </div>

                                    <label class="mt-sp-3 flex items-start gap-sp-2 cursor-pointer">
                                        <input
                                            type="checkbox"
                                            class="mt-[3px]"
                                            prop:checked=cooled
                                            on:change=move |ev| {
                                                toggle_cooled(id, event_target_checked(&ev));
                                            }
                                        />
                                        <span class="text-sm text-text-dim">
                                            "Actively cooled"
                                            <span class="block text-xs text-text-faint">
                                                {if cooled {
                                                    "Darks are reusable across nights, matched on set point."
                                                } else {
                                                    "Darks are only valid within the session they were shot in."
                                                }}
                                            </span>
                                        </span>
                                    </label>
                                </div>
                            }
                        }).collect_view()}
                    </div>
                }.into_any()
            }
            Load::Failed(e) => view! { <div class="text-sm text-state-err">{e}</div> }.into_any(),
            _ => view! { <div class="text-sm text-text-faint">"Loading…"</div> }.into_any(),
        }}
    }
}

#[component]
fn FilterList(equipment: RwSignal<Load<Value>>) -> impl IntoView {
    view! {
        {move || equipment.get().ready().and_then(|e| {
            let filters = e.get("filters")?.as_array()?.clone();
            Some(view! {
                <div class="flex flex-wrap gap-sp-2">
                    {filters.iter().map(|f| {
                        let name = api::s(f, "name");
                        let kind = api::s(f, "kind");
                        let color = api::filter_color(&kind);
                        // The kind is only worth showing when it differs from the
                        // name; otherwise the chip reads "Ha Ha".
                        let suffix = (kind != name).then_some(kind.clone());
                        view! {
                            <span class=format!("badge {color}")>
                                {name}
                                {suffix.map(|k| view! { <span class="text-text-faint">{k}</span> })}
                            </span>
                        }
                    }).collect_view()}
                </div>
            })
        })}
    }
}

#[component]
fn SimpleList(equipment: RwSignal<Load<Value>>, key: &'static str) -> impl IntoView {
    view! {
        {move || equipment.get().ready().and_then(|e| {
            let items = e.get(key)?.as_array()?.clone();
            Some(view! {
                <div class="flex flex-wrap gap-sp-2">
                    {items.iter().map(|it| {
                        let name = api::s(it, "name");
                        let focal = api::f(it, "focal_length_mm");
                        view! {
                            <span class="badge">
                                {name}
                                {focal.map(|f| view! {
                                    <span class="text-text-faint">{format!("{f:.0}mm")}</span>
                                })}
                            </span>
                        }
                    }).collect_view()}
                </div>
            })
        })}
    }
}

/// Train detail: confirmation, merging, and the event timeline.
#[component]
fn TrainPanel(
    train_id: i64,
    selected: RwSignal<Option<i64>>,
    trains: RwSignal<Load<Vec<Value>>>,
) -> impl IntoView {
    let events = RwSignal::new(Load::<Vec<Value>>::Idle);
    let new_kind = RwSignal::new("cleaned".to_string());
    let new_date = RwSignal::new(String::new());
    let new_note = RwSignal::new(String::new());
    let merge_target = RwSignal::new(None::<i64>);
    let busy = RwSignal::new(false);

    Effect::new(move |_| {
        fetch_into(events, format!("/api/trains/{train_id}/events"));
    });

    let add_event = move |_| {
        let date = new_date.get();
        if date.is_empty() {
            return;
        }
        busy.set(true);
        let body = json!({
            "occurred_at": format!("{date}T12:00:00.000Z"),
            "kind": new_kind.get(),
            "note": new_note.get(),
        });
        leptos::task::spawn_local(async move {
            let _ = api::post_json::<Value>(&format!("/api/trains/{train_id}/events"), &body).await;
            busy.set(false);
            new_note.set(String::new());
            fetch_into(events, format!("/api/trains/{train_id}/events"));
            // Flat validity just changed, so every view of it is stale.
            bump_revision();
        });
    };

    let confirm = move |_| {
        leptos::task::spawn_local(async move {
            let _ = api::patch_json::<Value>(
                &format!("/api/trains/{train_id}"),
                &json!({ "is_confirmed": true }),
            )
            .await;
            bump_revision();
        });
    };

    let do_merge = move |_| {
        let Some(source) = merge_target.get() else {
            return;
        };
        busy.set(true);
        leptos::task::spawn_local(async move {
            let _ = api::post_json::<Value>(
                &format!("/api/trains/{train_id}/merge"),
                &json!({ "source_id": source }),
            )
            .await;
            busy.set(false);
            bump_revision();
        });
    };

    view! {
        <aside class="w-[380px] shrink-0 border-l border-border-base bg-bg-elev-1 overflow-y-auto">
            <div class="flex items-center gap-sp-2 px-sp-3 h-[44px] border-b border-border-base">
                <span class="section-title">"Optical train"</span>
                <button class="btn ml-auto" on:click=move |_| selected.set(None)>"Close"</button>
            </div>

            <div class="p-sp-3 border-b border-border-base">
                <button class="btn btn--primary w-full" on:click=confirm>
                    "Confirm this train is correct"
                </button>
                <p class="mt-sp-2 text-xs text-text-faint">
                    "Flats are matched to lights through the train they were shot in. \
                     A duplicate train silently orphans every flat, so confirm the ones you recognise \
                     and merge the ones you do not."
                </p>
            </div>

            <div class="p-sp-3 border-b border-border-base">
                <div class="section-title mb-sp-2">"Merge another train into this one"</div>
                <select
                    class="input"
                    on:change=move |ev| merge_target.set(event_target_value(&ev).parse().ok())
                >
                    <option value="">"Choose a duplicate…"</option>
                    {move || trains.get().ready().map(|list| {
                        list.iter()
                            .filter(|t| api::i(t, "id") != Some(train_id))
                            .map(|t| {
                                let id = api::i(t, "id").unwrap_or(0);
                                let name = api::s(t, "name");
                                let n = api::i(t, "frame_count").unwrap_or(0);
                                view! {
                                    <option value=id.to_string()>{format!("{name} ({n} frames)")}</option>
                                }
                            }).collect_view()
                    })}
                </select>
                <button
                    class="btn w-full mt-sp-2"
                    disabled=move || merge_target.get().is_none() || busy.get()
                    on:click=do_merge
                >"Merge and re-match"</button>
            </div>

            <div class="p-sp-3">
                <div class="section-title mb-sp-2">"Train events"</div>
                <p class="text-xs text-text-faint mb-sp-3">
                    "Record when the optics were disturbed. Flats from before the event will no \
                     longer be matched to lights after it, regardless of how recent they are."
                </p>

                <div class="space-y-sp-2 mb-sp-4">
                    <select class="input" on:change=move |ev| new_kind.set(event_target_value(&ev))>
                        <option value="cleaned">"Cleaned"</option>
                        <option value="disassembled">"Disassembled"</option>
                        <option value="rotated">"Rotated"</option>
                        <option value="spacing_changed">"Spacing changed"</option>
                        <option value="other">"Other (does not invalidate flats)"</option>
                    </select>
                    <input
                        type="date" class="input"
                        prop:value=move || new_date.get()
                        on:input=move |ev| new_date.set(event_target_value(&ev))
                    />
                    <input
                        class="input" placeholder="note (optional)"
                        prop:value=move || new_note.get()
                        on:input=move |ev| new_note.set(event_target_value(&ev))
                    />
                    <button
                        class="btn w-full"
                        disabled=move || busy.get() || new_date.get().is_empty()
                        on:click=add_event
                    >"Record event"</button>
                </div>

                {move || match events.get() {
                    Load::Ready(list) if list.is_empty() => view! {
                        <div class="text-xs text-text-faint">"No events recorded."</div>
                    }.into_any(),
                    Load::Ready(list) => list.iter().map(|e| {
                        let kind = api::s(e, "kind");
                        let when = api::date_of(&api::s(e, "occurred_at"));
                        let note = api::opt_s(e, "note");
                        let invalidates = kind != "other";
                        view! {
                            <div class="flex items-baseline gap-sp-2 py-sp-1 border-b border-border-base">
                                <span class="text-xs font-mono text-text-faint w-[80px]">{when}</span>
                                <span class=format!("badge {}",
                                    if invalidates { "text-state-warn" } else { "" })>
                                    {kind.replace('_', " ")}
                                </span>
                                {note.map(|n| view! {
                                    <span class="text-xs text-text-muted truncate">{n}</span>
                                })}
                            </div>
                        }
                    }).collect_view().into_any(),
                    Load::Failed(e) => view! {
                        <div class="text-xs text-state-err">{e}</div>
                    }.into_any(),
                    _ => view! { <div class="text-xs text-text-faint">"Loading…"</div> }.into_any(),
                }}
            </div>
        </aside>
    }
}
