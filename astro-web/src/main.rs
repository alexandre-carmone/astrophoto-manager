//! Astrophoto Manager frontend — Leptos CSR.

use leptos::prelude::*;

mod api;
mod components;

use components::common::{Load, Tab, fetch_into};

fn main() {
    console_error_panic_hook::set_once();
    leptos::mount::mount_to_body(App);
}

#[component]
fn App() -> impl IntoView {
    let tab = RwSignal::new(Tab::Library);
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
                    Tab::Targets => view! { <components::targets::TargetsTab /> }.into_any(),
                    Tab::Calibration => view! { <components::calibration::CalibrationTab /> }.into_any(),
                    Tab::Gear => view! { <components::gear::GearTab /> }.into_any(),
                    Tab::Import => view! { <components::import::ImportTab /> }.into_any(),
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
                            view! {
                                <span class="badge">{lights}" lights"</span>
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
                                {(review > 0).then(|| view! {
                                    <span class="badge text-state-warn">{review}" to review"</span>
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
