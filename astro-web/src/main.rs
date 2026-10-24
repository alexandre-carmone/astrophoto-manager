//! Astrophoto Manager frontend — Leptos CSR.
//!
//! An archive of calibrated light frames, organised into sessions (nights) and
//! projects (a target through one optical train), beside a shared library of
//! master bias and master dark frames.

use leptos::prelude::*;
use wasm_bindgen::JsCast;

mod api;
mod components;

use components::common::{Load, Nav, Tab, fetch_into};

fn main() {
    console_error_panic_hook::set_once();

    // Mount *into* `#app`, not onto `<body>`.
    //
    // `mount_to_body` appends the app as a sibling of the `<div id="app">`
    // placeholder rather than replacing it. Both carry `height: 100%`, so the
    // empty placeholder fills the viewport and the entire UI lands exactly one
    // screen below the fold — which presents as a black page until you scroll.
    let root = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id("app"))
        .expect("index.html must contain <div id=\"app\">")
        .unchecked_into::<web_sys::HtmlElement>();

    // `mount_to` hands back a handle that unmounts the app when dropped.
    leptos::mount::mount_to(root, App).forget();
}

#[component]
fn App() -> impl IntoView {
    let nav = Nav::new();
    provide_context(nav);
    let tab = nav.tab;
    // Bumped whenever something changes the library, so every tab can re-fetch
    // without knowing who changed what.
    let revision = RwSignal::new(0u32);
    provide_context(revision);

    let overview = RwSignal::new(Load::<serde_json::Value>::Idle);
    Effect::new(move |_| {
        revision.get();
        fetch_into(overview, "/api/stats/overview".to_string());
    });

    view! {
        <div class="h-full flex flex-col bg-bg text-text">
            <Header overview=overview tab=tab />
            <main class="flex-1 min-h-0 overflow-hidden">
                {move || match tab.get() {
                    Tab::Library => view! { <components::library::LibraryTab /> }.into_any(),
                    Tab::Sessions => view! { <components::sessions::SessionsTab /> }.into_any(),
                    Tab::Projects => view! { <components::projects::ProjectsTab /> }.into_any(),
                    Tab::Masters => view! { <components::masters::MastersTab /> }.into_any(),
                    Tab::Gear => view! { <components::gear::GearTab /> }.into_any(),
                }}
            </main>
        </div>
    }
}

const TAB_BASE: &str = "px-sp-3 py-sp-2 rounded-md text-md transition-colors duration-fast";
const TAB_ON: &str = "bg-accent-soft text-accent";
const TAB_OFF: &str = "text-text-muted hover:text-text hover:bg-bg-hover";

#[component]
fn Header(overview: RwSignal<Load<serde_json::Value>>, tab: RwSignal<Tab>) -> impl IntoView {
    view! {
        <header class="shrink-0 border-b border-border-base bg-bg-elev-1">
            <div class="flex items-center gap-sp-4 px-sp-4 h-[52px]">
                <div class="flex items-baseline gap-sp-2">
                    <span class="text-lg text-accent font-mono">"astro"</span>
                    <span class="text-xs text-text-faint">"library"</span>
                </div>

                <nav class="flex items-center gap-sp-1">
                    {Tab::ALL.iter().map(|t| {
                        let this = *t;
                        view! {
                            <button
                                class=move || format!("{TAB_BASE} {}",
                                    if tab.get() == this { TAB_ON } else { TAB_OFF })
                                on:click=move |_| tab.set(this)
                            >
                                {this.label()}
                            </button>
                        }
                    }).collect_view()}
                </nav>

                <div class="ml-auto flex items-center gap-sp-4 text-xs text-text-muted">
                    {move || match overview.get() {
                        Load::Ready(v) => {
                            let integration = api::f(&v, "total_integration_s").unwrap_or(0.0);
                            let lights = api::i(&v, "lights").unwrap_or(0);
                            let review = api::i(&v, "needs_review").unwrap_or(0);
                            let pending = api::i(&v, "thumbs_pending").unwrap_or(0);
                            let identify = api::i(&v, "suggestions_open").unwrap_or(0);
                            let masters = api::i(&v, "masters_bias").unwrap_or(0)
                                + api::i(&v, "masters_dark").unwrap_or(0);
                            let raw = api::i(&v, "looks_uncalibrated").unwrap_or(0);
                            view! {
                                <span class="badge">{lights}" lights"</span>
                                <span class="badge">{masters}" masters"</span>
                                <span class="badge">{api::format_duration(integration)}" total"</span>
                                <span class="badge">
                                    {api::format_bytes(api::f(&v, "total_bytes").unwrap_or(0.0))}
                                </span>
                                // Only surface the queue while there is one; a
                                // permanent "0 pending" chip is just noise.
                                {(pending > 0).then(|| view! {
                                    <span class="badge text-state-info border-border-base">
                                        {pending}" processing"
                                    </span>
                                })}
                                {(identify > 0).then(|| view! {
                                    <span class="badge text-state-info">
                                        {identify}" to identify"
                                    </span>
                                })}
                                {(review > 0).then(|| view! {
                                    <span class="badge text-state-warn">{review}" to review"</span>
                                })}
                                // A light that looks raw slipped past the point of
                                // the library; worth a permanent nudge until dealt with.
                                {(raw > 0).then(|| view! {
                                    <span class="badge text-state-warn"
                                          title="integer samples and no sign of calibration in the header">
                                        {raw}" look uncalibrated"
                                    </span>
                                })}
                            }.into_any()
                        }
                        Load::Failed(e) => view! {
                            <span class="text-state-err">{e}</span>
                        }.into_any(),
                        _ => view! { <span class="text-text-faint">"…"</span> }.into_any(),
                    }}
                </div>
            </div>
        </header>
    }
}
