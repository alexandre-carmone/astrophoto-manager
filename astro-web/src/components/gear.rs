//! The gear tab: cameras, telescopes, filters and optical trains.
//!
//! Two things here have real consequences and are treated accordingly: a
//! camera's cooling decides how master darks are compared with its lights, and
//! an optical train is half of every project's identity — a duplicated train
//! splits a project in two. Both are labelled with what they do rather than
//! presented as inert settings.

use leptos::prelude::*;
use serde_json::{Value, json};

use crate::api;
use crate::components::common::{Field, Load, bump_revision, fetch_into, use_nav};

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
                        let projects = api::i(t, "project_count").unwrap_or(0);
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
                                    // that silently splits projects, so it is
                                    // called out rather than left implicit.
                                    {(!confirmed).then(|| view! {
                                        <span class="badge text-state-warn">"unconfirmed"</span>
                                    })}
                                </div>
                                <div class="mt-sp-2 flex flex-wrap gap-sp-1">
                                    <span class="badge">{frames}" frames"</span>
                                    <span class="badge">{projects}" project"{if projects == 1 { "" } else { "s" }}</span>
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
    let nav = use_nav();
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
                                                    "Master darks are matched on set point, within an age limit."
                                                } else {
                                                    "Master darks are matched on the measured sensor temperature."
                                                }}
                                            </span>
                                        </span>
                                    </label>

                                    <button class="btn mt-sp-3"
                                            on:click=move |_| nav.open_masters(Some(id))>
                                        "Masters for this camera"
                                    </button>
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

/// Train detail: confirmation and merging.
#[component]
fn TrainPanel(
    train_id: i64,
    selected: RwSignal<Option<i64>>,
    trains: RwSignal<Load<Vec<Value>>>,
) -> impl IntoView {
    let merge_target = RwSignal::new(None::<i64>);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);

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
        error.set(None);
        leptos::task::spawn_local(async move {
            let result = api::post_json::<Value>(
                &format!("/api/trains/{train_id}/merge"),
                &json!({ "source_id": source }),
            )
            .await;
            busy.set(false);
            match result {
                Ok(_) => {
                    merge_target.set(None);
                    bump_revision();
                }
                Err(e) => error.set(Some(e)),
            }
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
                    "A project is a target through one train, so a duplicate train — a header \
                     typo, a renamed equipment profile — silently splits every project shot \
                     through it. Confirm the ones you recognise and merge the ones you do not."
                </p>
            </div>

            <div class="p-sp-3">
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
                >"Merge"</button>
                <p class="mt-sp-2 text-xs text-text-faint">
                    "Its frames move here, its projects join this train's, keeping the name \
                     either one was given, and the files are re-filed under this train."
                </p>
                {move || error.get().map(|e| view! { <div class="mt-sp-2 text-sm text-state-err">{e}</div> })}
            </div>
        </aside>
    }
}
