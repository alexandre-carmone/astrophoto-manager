//! Naming the fields you photographed.
//!
//! The server never assigns a target from a plate solve on its own — it offers a
//! guess. This is where the guess is shown and where the answer is given.
//!
//! Two views of the same data, at the two altitudes the decision is made at:
//! [`SessionFields`] shows a whole night as one row per object, which is how you
//! think about a night; [`SuggestionCard`] shows one frame's guess in the detail
//! panel, for when a single frame ends up somewhere it should not have.

use leptos::prelude::*;
use serde_json::{Value, json};

use crate::api;
use crate::components::common::{Load, bump_revision, fetch_into};

/// `"M 31 · Andromeda Galaxy"`, or whatever part of that exists.
fn field_title(group: &Value) -> String {
    match (
        api::opt_s(group, "designation"),
        api::opt_s(group, "common_name"),
    ) {
        (Some(d), Some(c)) => format!("{d} · {c}"),
        (Some(d), None) => d,
        (None, Some(c)) => c,
        (None, None) => "Unidentified".to_string(),
    }
}

/// Where the field is, for the rows the catalogue could not name — it is the
/// only handle the user has on them.
fn field_position(group: &Value) -> String {
    match (
        api::f(group, "ra_j2000_deg"),
        api::f(group, "dec_j2000_deg"),
    ) {
        (Some(ra), Some(dec)) => api::format_ra_dec(ra, dec),
        _ => "no pointing recorded".to_string(),
    }
}

/// A confidence expressed as a word rather than a number.
///
/// The score is a product of three heuristics; showing "0.79" invites a
/// precision it does not have.
fn confidence(score: f64) -> (&'static str, &'static str) {
    if score >= 0.6 {
        ("likely", "text-state-ok")
    } else if score >= 0.4 {
        ("possible", "text-state-info")
    } else {
        ("a guess", "text-state-warn")
    }
}

// ── The session view ─────────────────────────────────────────────────────────

/// Every object in a session, one row each, with the decision attached.
///
/// This is the component that makes an open session workable: a night holds
/// several objects, and each of them gets confirmed or renamed on its own.
#[component]
pub fn SessionFields(session_id: i64) -> impl IntoView {
    let groups = RwSignal::new(Load::<Vec<Value>>::Idle);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let revision = use_context::<RwSignal<u32>>().unwrap_or_else(|| RwSignal::new(0));

    Effect::new(move |_| {
        revision.get();
        fetch_into(groups, format!("/api/suggestions?session_id={session_id}"));
    });

    let rescan = move |_| {
        busy.set(true);
        error.set(None);
        leptos::task::spawn_local(async move {
            let body = json!({ "session_id": session_id });
            if let Err(e) = api::post_json::<Value>("/api/suggestions/rescan", &body).await {
                error.set(Some(e));
            }
            busy.set(false);
            bump_revision();
        });
    };

    let solve = move |_| {
        busy.set(true);
        error.set(None);
        leptos::task::spawn_local(async move {
            let body = json!({ "session_id": session_id });
            if let Err(e) = api::post_json::<Value>("/api/frames/solve", &body).await {
                error.set(Some(e));
            }
            busy.set(false);
            bump_revision();
        });
    };

    view! {
        <section class="panel p-sp-3 space-y-sp-3">
            <div class="flex items-center gap-sp-2">
                <span class="section-title">"Fields in this session"</span>
                <button class="btn ml-auto" prop:disabled=move || busy.get() on:click=solve>
                    "Plate solve"
                </button>
                <button class="btn" prop:disabled=move || busy.get() on:click=rescan>
                    "Re-identify"
                </button>
            </div>

            {move || error.get().map(|e| view! {
                <div class="text-sm text-state-err">{e}</div>
            })}

            {move || match groups.get() {
                Load::Ready(g) if g.is_empty() => view! {
                    <p class="text-xs text-text-faint">
                        "Every light in this session is assigned to a target."
                    </p>
                }.into_any(),
                Load::Ready(g) => view! {
                    <div class="space-y-sp-2">
                        {g.into_iter()
                            .map(|group| view! { <FieldRow group=group /> })
                            .collect_view()}
                    </div>
                }.into_any(),
                Load::Failed(e) => view! {
                    <div class="text-sm text-state-err">{e}</div>
                }.into_any(),
                _ => view! { <div class="text-sm text-text-faint">"Loading…"</div> }.into_any(),
            }}
        </section>
    }
}

#[component]
fn FieldRow(group: Value) -> impl IntoView {
    let renaming = RwSignal::new(false);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);

    let frame_ids: Vec<i64> = group
        .get("frame_ids")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();
    let catalog_id = api::i(&group, "catalog_id");
    let target_id = api::i(&group, "target_id");
    let identified = catalog_id.is_some() || target_id.is_some();
    let hash = api::opt_s(&group, "sample_hash");
    let count = api::i(&group, "frame_count").unwrap_or(0);
    let exposure = api::f(&group, "total_exposure_s").unwrap_or(0.0);
    let score = api::f(&group, "score").unwrap_or(0.0);
    let title = field_title(&group);
    let position = field_position(&group);
    let object_type = api::opt_s(&group, "object_type");

    let accept = {
        let ids = frame_ids.clone();
        move |_| {
            busy.set(true);
            error.set(None);
            let body = json!({
                "frame_ids": ids,
                "catalog_id": catalog_id,
                "target_id": target_id,
            });
            leptos::task::spawn_local(async move {
                if let Err(e) = api::post_json::<Value>("/api/suggestions/accept", &body).await {
                    error.set(Some(e));
                }
                busy.set(false);
                bump_revision();
            });
        }
    };

    let dismiss = {
        let ids = frame_ids.clone();
        move |_| {
            busy.set(true);
            let body = json!({ "ids": ids });
            leptos::task::spawn_local(async move {
                let _ = api::post_json::<Value>("/api/suggestions/reject", &body).await;
                busy.set(false);
                bump_revision();
            });
        }
    };

    view! {
        <div class="flex items-start gap-sp-3 p-sp-2 border border-border-base rounded">
            {hash.map(|h| view! {
                <img src=format!("/api/thumb/{h}") class="w-[64px] h-[64px] object-cover rounded shrink-0" />
            })}

            <div class="min-w-0 flex-1 space-y-sp-1">
                <div class="text-sm text-text truncate">{title}</div>
                <div class="text-xs text-text-faint flex items-center gap-sp-2 flex-wrap">
                    {object_type.map(|t| view! { <span class="badge">{t}</span> })}
                    {identified.then(|| {
                        let (word, color) = confidence(score);
                        view! { <span class=format!("badge {color}")>{word}</span> }
                    })}
                    <span class="font-mono">{position}</span>
                </div>
                {move || error.get().map(|e| view! {
                    <div class="text-xs text-state-err">{e}</div>
                })}
                {move || renaming.get().then(|| view! {
                    <CatalogPicker frame_ids=frame_ids.clone() done=renaming />
                })}
            </div>

            <div class="text-right shrink-0 space-y-sp-1">
                <div class="text-sm font-mono text-text">{api::format_duration(exposure)}</div>
                <div class="text-xs text-text-faint">{count}" frames"</div>
                <div class="flex gap-sp-1 justify-end">
                    // An unidentified field has nothing to accept — only a name
                    // to give it.
                    {identified.then(|| view! {
                        <button class="btn" prop:disabled=move || busy.get() on:click=accept>
                            "Accept"
                        </button>
                    })}
                    <button class="btn" on:click=move |_| renaming.update(|v| *v = !*v)>
                        {if identified { "Rename…" } else { "Name it…" }}
                    </button>
                    // Dismissing an unidentified field is just as useful as
                    // dismissing a wrong guess: it says "stop asking me about
                    // this patch of sky".
                    <button class="btn" prop:disabled=move || busy.get() on:click=dismiss>
                        {if identified { "Not this" } else { "Ignore" }}
                    </button>
                </div>
            </div>
        </div>
    }
}

// ── Choosing something else ──────────────────────────────────────────────────

/// Search the catalogue, or type a name of your own.
///
/// Both paths matter. The catalogue is how you find the object you meant when
/// the suggestion is wrong; the free-text box is how you call it whatever you
/// like, which the server always honours.
#[component]
fn CatalogPicker(frame_ids: Vec<i64>, done: RwSignal<bool>) -> impl IntoView {
    let query = RwSignal::new(String::new());
    let hits = RwSignal::new(Load::<Vec<Value>>::Idle);
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);

    Effect::new(move |_| {
        let q = query.get();
        if q.trim().len() < 2 {
            hits.set(Load::Idle);
            return;
        }
        fetch_into(
            hits,
            format!("/api/catalog/search?q={}&limit=8", urlencode(&q)),
        );
    });

    // Stored rather than captured by clone: the result rows each need their own
    // handler, and a `StoredValue` is `Copy` where a `Vec` is not.
    let ids = StoredValue::new(frame_ids);

    let apply = move |catalog_id: Option<i64>, name: Option<String>| {
        let ids = ids.get_value();
        busy.set(true);
        error.set(None);
        let body = json!({ "frame_ids": ids, "catalog_id": catalog_id, "name": name });
        leptos::task::spawn_local(async move {
            match api::post_json::<Value>("/api/suggestions/accept", &body).await {
                Ok(_) => done.set(false),
                Err(e) => error.set(Some(e)),
            }
            busy.set(false);
            bump_revision();
        });
    };

    view! {
        <div class="space-y-sp-2 pt-sp-2">
            <input
                class="input w-full"
                placeholder="Search the catalogue, or type any name"
                prop:value=move || query.get()
                on:input=move |e| query.set(event_target_value(&e))
            />

            {move || error.get().map(|e| view! {
                <div class="text-xs text-state-err">{e}</div>
            })}

            {move || match hits.get() {
                Load::Ready(list) if !list.is_empty() => view! {
                    <div class="space-y-sp-1">
                        {list.into_iter().map(|entry| {
                            let id = api::i(&entry, "id");
                            let label = match api::opt_s(&entry, "common_name") {
                                Some(c) => format!("{} · {c}", api::s(&entry, "designation")),
                                None => api::s(&entry, "designation"),
                            };
                            let kind = api::s(&entry, "object_type");
                            view! {
                                <button
                                    class="btn w-full justify-start text-left"
                                    prop:disabled=move || busy.get()
                                    on:click=move |_| apply(id, None)
                                >
                                    <span class="truncate">{label}</span>
                                    <span class="badge ml-auto text-text-faint">{kind}</span>
                                </button>
                            }
                        }).collect_view()}
                    </div>
                }.into_any(),
                Load::Ready(_) => view! {
                    <p class="text-xs text-text-faint">"Nothing in the catalogue matches."</p>
                }.into_any(),
                Load::Failed(e) => view! {
                    <div class="text-xs text-state-err">{e}</div>
                }.into_any(),
                _ => ().into_any(),
            }}

            <div class="flex gap-sp-2">
                <button
                    class="btn flex-1"
                    prop:disabled=move || busy.get() || query.get().trim().is_empty()
                    on:click=move |_| apply(None, Some(query.get().trim().to_string()))
                >
                    "Call it “"{move || query.get()}"”"
                </button>
                <button class="btn" on:click=move |_| done.set(false)>"Cancel"</button>
            </div>
        </div>
    }
}

/// Percent-encode a query string. Only the handful of characters a catalogue
/// search can realistically contain need escaping.
fn urlencode(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' | '.' | '~' => c.to_string(),
            ' ' => "+".to_string(),
            other => other
                .to_string()
                .as_bytes()
                .iter()
                .map(|b| format!("%{b:02X}"))
                .collect(),
        })
        .collect()
}

// ── The single-frame view ────────────────────────────────────────────────────

/// One frame's guess, for the detail panel.
///
/// Shown only when the frame has no target and the server has something to
/// offer; an assigned frame has nothing to decide.
#[component]
pub fn SuggestionCard(frame: Value) -> impl IntoView {
    let id = api::i(&frame, "id").unwrap_or(0);
    let renaming = RwSignal::new(false);
    let busy = RwSignal::new(false);

    let open =
        api::s(&frame, "suggestion_state") == "open" && api::i(&frame, "target_id").is_none();
    if !open {
        return ().into_any();
    }

    let catalog_id = api::i(&frame, "suggestion_catalog_id");
    let suggestion_target = api::i(&frame, "suggestion_target_id");
    let score = api::f(&frame, "suggestion_score").unwrap_or(0.0);
    let separation = api::f(&frame, "suggestion_separation_deg");
    let title = match api::opt_s(&frame, "suggestion_common_name") {
        Some(c) => format!("{} · {c}", api::s(&frame, "suggestion_designation")),
        None => api::s(&frame, "suggestion_designation"),
    };

    let accept = move |_| {
        busy.set(true);
        let body = json!({
            "frame_ids": [id],
            "catalog_id": catalog_id,
            "target_id": suggestion_target,
        });
        leptos::task::spawn_local(async move {
            let _ = api::post_json::<Value>("/api/suggestions/accept", &body).await;
            busy.set(false);
            bump_revision();
        });
    };

    let dismiss = move |_| {
        busy.set(true);
        leptos::task::spawn_local(async move {
            let _ =
                api::post_json::<Value>("/api/suggestions/reject", &json!({ "ids": [id] })).await;
            busy.set(false);
            bump_revision();
        });
    };

    let (word, color) = confidence(score);

    view! {
        <div class="p-sp-3 border-b border-border-base space-y-sp-2">
            <div class="section-title">"Looks like"</div>
            <div class="text-sm text-text">{title}</div>
            <div class="text-xs text-text-faint flex items-center gap-sp-2">
                <span class=format!("badge {color}")>{word}</span>
                {separation.map(|s| view! {
                    <span class="font-mono">{format!("{:.2}° off centre", s)}</span>
                })}
            </div>
            <div class="flex gap-sp-1">
                <button class="btn flex-1" prop:disabled=move || busy.get() on:click=accept>
                    "Accept"
                </button>
                <button class="btn" on:click=move |_| renaming.update(|v| *v = !*v)>"Change…"</button>
                <button class="btn" prop:disabled=move || busy.get() on:click=dismiss>
                    "Not this"
                </button>
            </div>
            {move || renaming.get().then(|| view! {
                <CatalogPicker frame_ids=vec![id] done=renaming />
            })}
        </div>
    }
    .into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_title_uses_whatever_names_exist() {
        let with_both = json!({ "designation": "M 31", "common_name": "Andromeda Galaxy" });
        assert_eq!(field_title(&with_both), "M 31 · Andromeda Galaxy");

        let bare = json!({ "designation": "NGC 891" });
        assert_eq!(field_title(&bare), "NGC 891");

        // An unnamed field still gets a label rather than an empty row.
        assert_eq!(field_title(&json!({})), "Unidentified");
    }

    #[test]
    fn an_unidentified_field_is_labelled_by_where_it_points() {
        let group = json!({ "ra_j2000_deg": 10.6847, "dec_j2000_deg": 41.2687 });
        assert_eq!(field_position(&group), "00h42m44s +41°16'07\"");
        assert_eq!(field_position(&json!({})), "no pointing recorded");
    }

    #[test]
    fn confidence_is_a_word_not_a_number() {
        assert_eq!(confidence(0.9).0, "likely");
        assert_eq!(confidence(0.5).0, "possible");
        assert_eq!(confidence(0.3).0, "a guess");
    }

    #[test]
    fn a_search_query_survives_the_query_string() {
        assert_eq!(urlencode("heart nebula"), "heart+nebula");
        assert_eq!(urlencode("Sh2-155"), "Sh2-155");
        // The character that would otherwise start a second query parameter.
        assert_eq!(urlencode("a&b"), "a%26b");
        assert_eq!(urlencode("M 31 — Andromeda").contains('—'), false);
    }
}
