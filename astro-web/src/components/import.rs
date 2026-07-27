//! The import tab: folder scan, drag-and-drop upload, live progress, and the
//! review queue.
//!
//! Progress arrives over SSE. Each event carries a complete snapshot rather than
//! a delta, so a client that misses events (or reconnects) resynchronises on the
//! next one without any catch-up protocol.

use leptos::prelude::*;
use serde_json::{Value, json};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::Closure;

use crate::api;
use crate::components::common::{Load, bump_revision, fetch_into};

#[component]
pub fn ImportTab() -> impl IntoView {
    let scan_path = RwSignal::new(String::new());
    let delete_source = RwSignal::new(false);
    let active_job = RwSignal::new(None::<i64>);
    let progress = RwSignal::new(None::<Value>);
    let error = RwSignal::new(None::<String>);
    let jobs = RwSignal::new(Load::<Vec<Value>>::Idle);
    let revision = use_context::<RwSignal<u32>>().unwrap_or_else(|| RwSignal::new(0));

    Effect::new(move |_| {
        revision.get();
        fetch_into(jobs, "/api/ingest/jobs".to_string());
    });

    // Follow the active job over SSE. The EventSource is closed when the job
    // reaches a terminal state or when this effect re-runs.
    Effect::new(move |prev: Option<Option<web_sys::EventSource>>| {
        if let Some(Some(old)) = prev {
            old.close();
        }
        let Some(job_id) = active_job.get() else {
            return None;
        };
        let source = web_sys::EventSource::new(&format!("/api/ingest/{job_id}/events")).ok()?;

        let on_message = Closure::<dyn FnMut(web_sys::MessageEvent)>::new(
            move |ev: web_sys::MessageEvent| {
                let Some(text) = ev.data().as_string() else { return };
                let Ok(value) = serde_json::from_str::<Value>(&text) else { return };
                let state = api::s(&value, "state");
                progress.set(Some(value));
                if matches!(state.as_str(), "done" | "failed" | "cancelled") {
                    // The library changed; let every tab know.
                    bump_revision();
                }
            },
        );
        source.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
        // Leaked deliberately: the closure must outlive this scope for as long
        // as the EventSource can fire, and the source is closed above.
        on_message.forget();

        Some(source)
    });

    let start_scan = move |_| {
        let path = scan_path.get();
        if path.is_empty() {
            return;
        }
        error.set(None);
        progress.set(None);
        let body = json!({ "path": path, "delete_source": delete_source.get() });
        leptos::task::spawn_local(async move {
            match api::post_json::<Value>("/api/ingest/scan", &body).await {
                Ok(v) => active_job.set(api::i(&v, "job_id")),
                Err(e) => error.set(Some(e)),
            }
        });
    };

    let cancel = move |_| {
        let Some(id) = active_job.get() else { return };
        leptos::task::spawn_local(async move {
            let _ = gloo_net::http::Request::delete(&format!("/api/ingest/{id}"))
                .send()
                .await;
        });
    };

    view! {
        <div class="h-full overflow-y-auto">
            <div class="max-w-[900px] mx-auto p-sp-5 space-y-sp-5">

                <section class="panel p-sp-4">
                    <h2 class="section-title mb-sp-3">"Scan a folder on the server"</h2>
                    <div class="flex gap-sp-2">
                        <input
                            class="input"
                            placeholder="/home/you/Pictures/Captures"
                            prop:value=move || scan_path.get()
                            on:input=move |ev| scan_path.set(event_target_value(&ev))
                        />
                        <button
                            class="btn btn--primary shrink-0"
                            disabled=move || scan_path.get().is_empty()
                            on:click=start_scan
                        >"Scan"</button>
                    </div>

                    <label class="mt-sp-3 flex items-start gap-sp-2 cursor-pointer">
                        <input
                            type="checkbox"
                            class="mt-[3px]"
                            prop:checked=move || delete_source.get()
                            on:change=move |ev| delete_source.set(event_target_checked(&ev))
                        />
                        <span class="text-sm text-text-dim">
                            "Delete originals after import"
                            <span class="block text-xs text-text-faint">
                                "Off by default. Files are copied and verified first; the original is \
                                 only removed once the copy's hash matches. Files already in the \
                                 library are never deleted."
                            </span>
                        </span>
                    </label>

                    {move || error.get().map(|e| view! {
                        <div class="mt-sp-3 text-sm text-state-err">{e}</div>
                    })}
                </section>

                <UploadPanel />

                {move || progress.get().map(|p| view! {
                    <ProgressPanel progress=p on_cancel=cancel />
                })}

                {move || active_job.get().map(|id| view! { <JobItems job_id=id /> })}

                <ReviewQueue />

                <section class="panel p-sp-4">
                    <h2 class="section-title mb-sp-3">"Recent imports"</h2>
                    {move || match jobs.get() {
                        Load::Ready(list) if list.is_empty() => view! {
                            <div class="text-sm text-text-faint">"Nothing imported yet."</div>
                        }.into_any(),
                        Load::Ready(list) => list.iter().take(15).map(|j| {
                            let id = api::i(j, "id").unwrap_or(0);
                            let state = api::s(j, "state");
                            let kind = api::s(j, "kind");
                            let imported = api::i(j, "imported").unwrap_or(0);
                            let duplicates = api::i(j, "duplicates").unwrap_or(0);
                            let skipped = api::i(j, "skipped").unwrap_or(0);
                            let failed = api::i(j, "failed").unwrap_or(0);
                            let root = api::opt_s(j, "root_path").unwrap_or_else(|| "upload".into());
                            let color = match state.as_str() {
                                "done" => "text-state-ok",
                                "failed" | "cancelled" => "text-state-err",
                                _ => "text-state-info",
                            };
                            view! {
                                <div class="flex items-center gap-sp-2 py-sp-2 border-b border-border-base text-sm">
                                    <span class="text-text-faint font-mono w-[36px]">"#"{id}</span>
                                    <span class=format!("badge {color}")>{state}</span>
                                    <span class="badge">{kind}</span>
                                    <span class="text-text-muted truncate flex-1">{root}</span>
                                    <span class="text-text-dim font-mono text-xs shrink-0">
                                        {imported}" new"
                                        {(duplicates > 0).then(|| format!(", {duplicates} dup"))}
                                        {(skipped > 0).then(|| format!(", {skipped} skipped"))}
                                    </span>
                                    {(failed > 0).then(|| view! {
                                        <span class="badge text-state-err">{failed}" failed"</span>
                                    })}
                                </div>
                            }
                        }).collect_view().into_any(),
                        Load::Failed(e) => view! {
                            <div class="text-sm text-state-err">{e}</div>
                        }.into_any(),
                        _ => view! { <div class="text-sm text-text-faint">"Loading…"</div> }.into_any(),
                    }}
                </section>
            </div>
        </div>
    }
}

#[component]
fn ProgressPanel<F>(progress: Value, on_cancel: F) -> impl IntoView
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
    let running = matches!(state.as_str(), "queued" | "discovering" | "running");
    // While discovery is still walking the tree the denominator grows, so the
    // bar is deliberately shown as indeterminate rather than jumping backwards.
    let pct = if total > 0 {
        (processed as f64 / total as f64 * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };

    view! {
        <section class="panel p-sp-4">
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

            <div class="mt-sp-3 flex flex-wrap gap-sp-2 text-sm">
                <span class="badge">{processed}" / "{total}" processed"</span>
                <span class="badge text-state-ok">{imported}" imported"</span>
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
                    "Thumbnails and star measurements are computed in the background — frames are \
                     browsable immediately and the images fill in as they finish."
                </p>
            })}
        </section>
    }
}

/// Drag-and-drop upload for one-off files.
#[component]
fn UploadPanel() -> impl IntoView {
    let dragging = RwSignal::new(false);
    let uploading = RwSignal::new(false);
    let results = RwSignal::new(Vec::<Value>::new());

    let upload_files = move |files: web_sys::FileList| {
        let form = match web_sys::FormData::new() {
            Ok(f) => f,
            Err(_) => return,
        };
        for i in 0..files.length() {
            if let Some(file) = files.get(i) {
                let _ = form.append_with_blob_and_filename("files", &file, &file.name());
            }
        }
        uploading.set(true);
        results.set(Vec::new());

        leptos::task::spawn_local(async move {
            let outcome = gloo_net::http::Request::post("/api/ingest/upload")
                .body(form)
                .map_err(|e| e.to_string());
            let response = match outcome {
                Ok(req) => req.send().await.map_err(|e| e.to_string()),
                Err(e) => Err(e),
            };
            uploading.set(false);
            if let Ok(resp) = response {
                if let Ok(v) = resp.json::<Value>().await {
                    results.set(
                        v.get("results")
                            .and_then(|r| r.as_array())
                            .cloned()
                            .unwrap_or_default(),
                    );
                }
            }
            bump_revision();
        });
    };

    view! {
        <section class="panel p-sp-4">
            <h2 class="section-title mb-sp-3">"Upload files"</h2>

            <div
                class=move || format!(
                    "border-2 border-dashed rounded-lg p-sp-6 text-center transition-colors duration-fast {}",
                    if dragging.get() { "border-border-accent bg-accent-soft" } else { "border-border-base" }
                )
                on:dragover=move |ev| { ev.prevent_default(); dragging.set(true); }
                on:dragleave=move |_| dragging.set(false)
                on:drop=move |ev| {
                    ev.prevent_default();
                    dragging.set(false);
                    if let Some(dt) = ev.data_transfer() {
                        if let Some(files) = dt.files() {
                            upload_files(files);
                        }
                    }
                }
            >
                <div class="text-sm text-text-dim">"Drop FITS files here"</div>
                <div class="mt-sp-2 text-xs text-text-faint">
                    "For a whole session, prefer the folder scan above — it is much faster."
                </div>
                <label class="btn mt-sp-3 inline-flex cursor-pointer">
                    "Choose files"
                    <input
                        type="file" multiple accept=".fits,.fit,.fts" class="hidden"
                        on:change=move |ev| {
                            let input: web_sys::HtmlInputElement = event_target(&ev);
                            if let Some(files) = input.files() {
                                upload_files(files);
                            }
                        }
                    />
                </label>
            </div>

            {move || uploading.get().then(|| view! {
                <div class="mt-sp-3 text-sm text-text-muted">"Uploading…"</div>
            })}

            {move || {
                let list = results.get();
                (!list.is_empty()).then(|| view! {
                    <div class="mt-sp-3 space-y-sp-1">
                        {list.iter().map(|r| {
                            let file = api::s(r, "file");
                            let outcome = api::s(r, "outcome");
                            let detail = api::opt_s(r, "detail");
                            let color = match outcome.as_str() {
                                "imported" => "text-state-ok",
                                "duplicate" | "skipped" => "text-text-muted",
                                _ => "text-state-err",
                            };
                            view! {
                                <div class="flex items-baseline gap-sp-2 text-sm">
                                    <span class=format!("badge {color}")>{outcome}</span>
                                    <span class="text-text-dim truncate">{file}</span>
                                    {detail.map(|d| view! {
                                        <span class="text-xs text-text-faint truncate">{d}</span>
                                    })}
                                </div>
                            }
                        }).collect_view()}
                    </div>
                })
            }}
        </section>
    }
}

/// Failures and skips from one job, which is the only part of a large import
/// worth reading line by line.
#[component]
fn JobItems(job_id: i64) -> impl IntoView {
    let items = RwSignal::new(Load::<Vec<Value>>::Idle);
    let show = RwSignal::new(false);

    Effect::new(move |_| {
        if show.get() {
            fetch_into(items, format!("/api/ingest/{job_id}/items"));
        }
    });

    view! {
        <section class="panel p-sp-4">
            <button class="btn w-full" on:click=move |_| show.update(|v| *v = !*v)>
                {move || if show.get() { "Hide per-file results" } else { "Show per-file results" }}
            </button>

            {move || show.get().then(|| match items.get() {
                Load::Ready(list) => {
                    let problems: Vec<&Value> = list.iter()
                        .filter(|i| matches!(api::s(i, "state").as_str(), "failed" | "skipped"))
                        .collect();
                    if problems.is_empty() {
                        return view! {
                            <div class="mt-sp-3 text-sm text-state-ok">
                                "Every file was handled without incident."
                            </div>
                        }.into_any();
                    }
                    view! {
                        <div class="mt-sp-3 space-y-sp-1 max-h-[300px] overflow-y-auto">
                            {problems.iter().map(|i| {
                                let state = api::s(i, "state");
                                let color = if state == "failed" {
                                    "text-state-err"
                                } else {
                                    "text-text-muted"
                                };
                                let stage = api::opt_s(i, "stage_failed");
                                let path = api::s(i, "source_path");
                                let err = api::opt_s(i, "error");
                                view! {
                                    <div class="flex items-baseline gap-sp-2 text-sm">
                                        <span class=format!("badge {color}")>
                                            {state}{stage.map(|s| format!(" · {s}"))}
                                        </span>
                                        <span class="text-text-dim truncate max-w-[280px]">{path}</span>
                                        {err.map(|e| view! {
                                            <span class="text-xs text-text-faint truncate">{e}</span>
                                        })}
                                    </div>
                                }
                            }).collect_view()}
                        </div>
                    }.into_any()
                }
                Load::Failed(e) => view! {
                    <div class="mt-sp-3 text-sm text-state-err">{e}</div>
                }.into_any(),
                _ => view! {
                    <div class="mt-sp-3 text-sm text-text-faint">"Loading…"</div>
                }.into_any(),
            })}
        </section>
    }
}

/// Frames the importer was not confident about.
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
                <section class="panel p-sp-4">
                    <h2 class="section-title mb-sp-1">"Needs review"</h2>
                    <p class="text-xs text-text-faint mb-sp-3">
                        "These frames were imported, but something about them was guessed rather \
                         than read from the header. Confirm or correct them before they affect \
                         calibration matching."
                    </p>
                    <div class="space-y-sp-1 max-h-[400px] overflow-y-auto">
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
