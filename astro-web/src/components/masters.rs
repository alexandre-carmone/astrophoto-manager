//! The masters tab: the library of master bias and master dark frames.
//!
//! Masters are the one thing the library keeps besides calibrated lights, and
//! the reason is reuse. A master bias or dark describes the camera — its read
//! pattern, its thermal signal at a gain, offset, temperature and exposure — so
//! one master serves every night and every project shot with those settings.
//! Flats are not kept: a flat describes one night's optics and was applied
//! before the lights arrived.
//!
//! So this tab is a library you go to before calibrating: filter by camera, see
//! what each master fits, and ask "which master fits these lights?" for a
//! session, a project, or settings you type in. The same answer appears on the
//! session and project pages through [`MasterSuggestions`], which is the one
//! place in the frontend that reads a typed response: the server serializes
//! `astro_core::calibration::SuggestResponse`, and this deserializes the same
//! type, so a change of shape is a build error rather than an empty panel.

use astro_core::calibration::{
    ClassSuggestion, LightClass, MasterRef, NearMiss, RoleSuggestion, Rule, Scored,
    SuggestResponse,
};
use leptos::prelude::*;
use serde_json::{Value, json};

use crate::api;
use crate::components::common::{
    ImportResults, Load, TypePicker, bump_revision, fetch_into, session_title, use_nav,
};

const LABEL: &str = "text-xs text-text-muted mb-sp-1 block";
const SECTION: &str = "px-sp-3 py-sp-3 border-b border-border-base";

/// The kinds of master the library keeps.
const MASTER_TYPES: [(&str, &str); 3] = [("", "From the header"), ("bias", "Bias"), ("dark", "Dark")];

// ── Pure helpers ─────────────────────────────────────────────────────────────

/// What the list is narrowed to.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MasterFilters {
    /// `""`, `"bias"` or `"dark"`.
    pub master_type: String,
    pub camera_id: Option<i64>,
    pub include_retired: bool,
}

impl MasterFilters {
    pub fn to_url(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if !self.master_type.is_empty() {
            parts.push(format!("master_type={}", self.master_type));
        }
        if let Some(id) = self.camera_id {
            parts.push(format!("camera_id={id}"));
        }
        if self.include_retired {
            parts.push("include_retired=true".into());
        }
        if parts.is_empty() {
            "/api/masters".into()
        } else {
            format!("/api/masters?{}", parts.join("&"))
        }
    }
}

/// What the import form asserts, as plain values.
///
/// Kept apart from the signals that edit it so the encoding — which has to
/// survive both a JSON body and a query string — can be tested on the host.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MasterImportParams {
    pub master_type: String,
    pub bias_subtracted: bool,
    pub scalable: bool,
    pub frames: Option<i64>,
    pub set_temp_c: Option<f64>,
    pub built_by: String,
    pub name: String,
    pub notes: String,
}

impl MasterImportParams {
    /// Scaling is only legal once the bias is gone, and only for a dark. The
    /// server refuses the other combinations outright, so the checkbox is
    /// disabled rather than allowed to produce a refusal.
    pub fn scalable_allowed(&self) -> bool {
        self.bias_subtracted && matches!(self.master_type.as_str(), "" | "dark")
    }

    pub fn is_scalable(&self) -> bool {
        self.scalable && self.scalable_allowed()
    }

    fn texts(&self) -> [(&'static str, &str); 3] {
        [
            ("name", self.name.trim()),
            ("notes", self.notes.trim()),
            ("built_by", self.built_by.trim()),
        ]
    }

    pub fn to_json(&self) -> Value {
        let mut map = serde_json::Map::new();
        map.insert("is_bias_subtracted".into(), json!(self.bias_subtracted));
        map.insert("is_scalable".into(), json!(self.is_scalable()));
        if !self.master_type.is_empty() {
            map.insert("master_type".into(), json!(self.master_type));
        }
        for (key, value) in self.texts() {
            if !value.is_empty() {
                map.insert(key.into(), json!(value));
            }
        }
        if let Some(n) = self.frames {
            map.insert("source_frame_count".into(), json!(n));
        }
        if let Some(t) = self.set_temp_c {
            map.insert("set_temp_c".into(), json!(t));
        }
        Value::Object(map)
    }

    pub fn to_query(&self) -> String {
        let mut parts = vec![
            format!("is_bias_subtracted={}", self.bias_subtracted),
            format!("is_scalable={}", self.is_scalable()),
        ];
        if !self.master_type.is_empty() {
            parts.push(format!("master_type={}", self.master_type));
        }
        for (key, value) in self.texts() {
            if !value.is_empty() {
                parts.push(format!("{key}={}", api::encode(value)));
            }
        }
        if let Some(n) = self.frames {
            parts.push(format!("source_frame_count={n}"));
        }
        if let Some(t) = self.set_temp_c {
            parts.push(format!("set_temp_c={t}"));
        }
        format!("?{}", parts.join("&"))
    }
}

/// The signals behind the import form.
#[derive(Clone, Copy)]
struct MasterForm {
    master_type: RwSignal<String>,
    bias_subtracted: RwSignal<bool>,
    scalable: RwSignal<bool>,
    frames: RwSignal<String>,
    set_temp: RwSignal<String>,
    built_by: RwSignal<String>,
    name: RwSignal<String>,
    notes: RwSignal<String>,
}

impl MasterForm {
    fn new() -> Self {
        MasterForm {
            master_type: RwSignal::new(String::new()),
            bias_subtracted: RwSignal::new(false),
            scalable: RwSignal::new(false),
            frames: RwSignal::new(String::new()),
            set_temp: RwSignal::new(String::new()),
            built_by: RwSignal::new(String::new()),
            name: RwSignal::new(String::new()),
            notes: RwSignal::new(String::new()),
        }
    }

    fn snapshot(self) -> MasterImportParams {
        MasterImportParams {
            master_type: self.master_type.get(),
            bias_subtracted: self.bias_subtracted.get(),
            scalable: self.scalable.get(),
            frames: self.frames.get().trim().parse().ok(),
            set_temp_c: self.set_temp.get().trim().parse().ok(),
            built_by: self.built_by.get(),
            name: self.name.get(),
            notes: self.notes.get(),
        }
    }
}

/// A master's name, or what it is when it has none.
pub fn master_title(m: &Value) -> String {
    api::opt_s(m, "name").unwrap_or_else(|| format!("Master {}", api::s(m, "master_type")))
}

/// One line from the fields that decide which lights a master fits.
pub fn master_summary(m: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(e) = api::f(m, "exposure_s").filter(|e| *e > 0.0) {
        parts.push(api::format_exposure(e));
    }
    match (api::f(m, "set_temp_c"), api::f(m, "ccd_temp_c")) {
        (Some(t), _) => parts.push(api::format_temp(t)),
        (None, Some(t)) => parts.push(format!("sensor {}", api::format_temp(t))),
        _ => {}
    }
    parts.push(format!(
        "g{} o{}",
        api::i(m, "gain").map(|g| g.to_string()).unwrap_or_else(|| "?".into()),
        api::i(m, "offset_adu").map(|o| o.to_string()).unwrap_or_else(|| "?".into()),
    ));
    parts.push(format!(
        "bin {}×{}",
        api::i(m, "bin_x").unwrap_or(1),
        api::i(m, "bin_y").unwrap_or(1)
    ));
    if let Some(mode) = api::opt_s(m, "readout_mode") {
        parts.push(mode);
    }
    parts.join(" · ")
}

/// The same, for the typed reference a suggestion carries.
fn master_ref_title(m: &MasterRef) -> String {
    if let Some(name) = &m.name {
        return name.clone();
    }
    let mut parts = vec![format!("Master {}", m.master_type)];
    if let Some(e) = m.exposure_s {
        parts.push(api::format_exposure(e));
    }
    match (m.set_temp_c, m.ccd_temp_c) {
        (Some(t), _) | (None, Some(t)) => parts.push(api::format_temp(t)),
        _ => {}
    }
    parts.join(" ")
}

/// How the lights of one class were shot, in one line.
pub fn class_summary(c: &LightClass) -> String {
    let mut parts = vec![c.camera_name.clone()];
    parts.push(format!(
        "g{} o{}",
        c.gain.map(|g| g.to_string()).unwrap_or_else(|| "?".into()),
        c.offset_adu.map(|o| o.to_string()).unwrap_or_else(|| "?".into()),
    ));
    parts.push(format!("bin {}×{}", c.bin_x, c.bin_y));
    if let Some(mode) = &c.readout_mode {
        parts.push(mode.clone());
    }
    parts.push(api::format_exposure(c.exposure_s));
    if let Some(t) = c.set_temp_c {
        parts.push(if c.temp_is_setpoint {
            api::format_temp(t)
        } else {
            format!("≈{} (sensor)", api::format_temp(t))
        });
    }
    parts.join(" · ")
}

/// Whose lights to find masters for.
#[derive(Clone, Debug, PartialEq)]
pub enum SuggestScope {
    Session(i64),
    Project(i64),
    Frame(i64),
    /// A query string for `/api/masters/suggest`, describing lights by hand.
    Query(String),
}

impl SuggestScope {
    pub fn url(&self) -> String {
        match self {
            SuggestScope::Session(id) => format!("/api/sessions/{id}/masters"),
            SuggestScope::Project(id) => format!("/api/projects/{id}/masters"),
            SuggestScope::Frame(id) => format!("/api/frames/{id}/masters"),
            SuggestScope::Query(q) => format!("/api/masters/suggest?{q}"),
        }
    }
}

// ── The tab ──────────────────────────────────────────────────────────────────

#[component]
pub fn MastersTab() -> impl IntoView {
    let nav = use_nav();
    let filters = RwSignal::new(MasterFilters {
        camera_id: nav.masters_camera.get_untracked(),
        ..Default::default()
    });
    let masters = RwSignal::new(Load::<Vec<Value>>::Idle);
    let equipment = RwSignal::new(Load::<Value>::Idle);
    let fit = RwSignal::new(None::<SuggestScope>);
    let show_import = RwSignal::new(false);
    let revision = use_context::<RwSignal<u32>>().unwrap_or_else(|| RwSignal::new(0));

    // A link from elsewhere ("import a dark for this camera") lands filtered.
    Effect::new(move |_| {
        let camera = nav.masters_camera.get();
        filters.update(|f| f.camera_id = camera);
    });
    Effect::new(move |_| {
        revision.get();
        fetch_into(masters, filters.get().to_url());
    });
    Effect::new(move |_| {
        revision.get();
        fetch_into(equipment, "/api/equipment".to_string());
    });

    let type_filter = RwSignal::new(String::new());
    Effect::new(move |_| {
        let t = type_filter.get();
        filters.update(|f| f.master_type = t);
    });

    view! {
        <div class="h-full flex min-h-0">
            <aside class="w-[260px] shrink-0 border-r border-border-base bg-bg-elev-1 overflow-y-auto">
                <div class=SECTION>
                    <label class=LABEL>"Type"</label>
                    <TypePicker options=vec![("", "All"), ("bias", "Bias"), ("dark", "Dark")]
                                selected=type_filter />
                </div>
                <div class=SECTION>
                    <label class=LABEL>"Camera"</label>
                    <CameraSelect equipment=equipment
                                  selected=Signal::derive(move || filters.get().camera_id)
                                  on_pick=move |id| {
                                      nav.masters_camera.set(id);
                                      filters.update(|f| f.camera_id = id);
                                  } />
                </div>
                <div class=SECTION>
                    <label class="flex items-center gap-sp-2 cursor-pointer text-sm text-text-dim">
                        <input
                            type="checkbox"
                            prop:checked=move || filters.get().include_retired
                            on:change=move |ev| {
                                let on = event_target_checked(&ev);
                                filters.update(|f| f.include_retired = on);
                            }
                        />
                        "Show retired masters"
                    </label>
                </div>
                <FitFinder equipment=equipment fit=fit />
            </aside>

            <section class="flex-1 min-w-0 overflow-y-auto p-sp-4 space-y-sp-4">
                <div class="flex items-baseline gap-sp-3">
                    <h2 class="section-title">"Master library"</h2>
                    <span class="text-xs text-text-faint flex-1">
                        {move || masters.get().ready().map(|list| {
                            let bytes: f64 = list.iter().filter_map(|m| api::f(m, "file_size")).sum();
                            format!("{} master{} · {}", list.len(),
                                if list.len() == 1 { "" } else { "s" }, api::format_bytes(bytes))
                        })}
                    </span>
                    <button class="btn btn--primary shrink-0"
                            on:click=move |_| show_import.update(|v| *v = !*v)>
                        {move || if show_import.get() { "Close" } else { "Import masters" }}
                    </button>
                </div>

                <p class="text-xs text-text-faint">
                    "Master bias and darks, built in Siril, PixInsight or N.I.N.A., shared by every \
                     session and project shot with the same camera settings. Flats are not kept: \
                     a flat only fits the night it was shot, and it was applied before the lights \
                     were imported."
                </p>

                {move || show_import.get().then(|| view! { <ImportMasters /> })}

                {move || fit.get().map(|scope| view! {
                    <div class="space-y-sp-2">
                        <div class="flex items-center gap-sp-2">
                            <h2 class="section-title">"Which master fits"</h2>
                            <button class="btn ml-auto" on:click=move |_| fit.set(None)>"Close"</button>
                        </div>
                        <MasterSuggestions scope=scope />
                    </div>
                })}

                {move || match masters.get() {
                    Load::Ready(list) if list.is_empty() => view! {
                        <div class="panel p-sp-6 text-center">
                            <div class="text-sm text-text-dim">"No masters here yet."</div>
                            <div class="mt-sp-2 text-xs text-text-faint">
                                "Import the master bias and darks you calibrate with, and they will \
                                 be suggested for every session and project they fit."
                            </div>
                        </div>
                    }.into_any(),
                    Load::Ready(list) => view! {
                        <div class="grid gap-sp-3"
                             style="grid-template-columns: repeat(auto-fill, minmax(320px, 1fr))">
                            {list.into_iter().map(|m| view! { <MasterCard master=m /> }).collect_view()}
                        </div>
                    }.into_any(),
                    Load::Failed(e) => view! { <div class="text-sm text-state-err">{e}</div> }.into_any(),
                    _ => view! { <div class="text-sm text-text-faint">"Loading…"</div> }.into_any(),
                }}
            </section>
        </div>
    }
}

/// A camera dropdown fed by `/api/equipment`.
#[component]
fn CameraSelect<F>(
    equipment: RwSignal<Load<Value>>,
    #[prop(into)] selected: Signal<Option<i64>>,
    on_pick: F,
    #[prop(optional)] any_label: Option<&'static str>,
) -> impl IntoView
where
    F: Fn(Option<i64>) + Copy + 'static,
{
    view! {
        <select
            class="input"
            prop:value=move || selected.get().map(|id| id.to_string()).unwrap_or_default()
            on:change=move |ev| on_pick(event_target_value(&ev).parse::<i64>().ok())
        >
            <option value="">{any_label.unwrap_or("All cameras")}</option>
            {move || equipment.get().ready().and_then(|e| e.get("cameras").cloned())
                .and_then(|c| c.as_array().cloned())
                .map(|list| list.iter().map(|c| {
                    let id = api::i(c, "id").unwrap_or(0);
                    view! { <option value=id.to_string()>{api::s(c, "name")}</option> }
                }).collect_view())}
        </select>
    }
}

/// "Which master fits?", asked for a session, a project, or settings typed in.
#[component]
fn FitFinder(equipment: RwSignal<Load<Value>>, fit: RwSignal<Option<SuggestScope>>) -> impl IntoView {
    let sessions = RwSignal::new(Load::<Vec<Value>>::Idle);
    let projects = RwSignal::new(Load::<Vec<Value>>::Idle);
    Effect::new(move |_| {
        fetch_into(sessions, "/api/sessions".to_string());
        fetch_into(projects, "/api/projects".to_string());
    });

    let camera = RwSignal::new(None::<i64>);
    let gain = RwSignal::new(String::new());
    let offset = RwSignal::new(String::new());
    let exposure = RwSignal::new(String::new());
    let temp = RwSignal::new(String::new());
    let bin = RwSignal::new("1".to_string());

    let ask = move |_| {
        let Some(camera_id) = camera.get() else { return };
        let Ok(exp) = exposure.get().trim().parse::<f64>() else { return };
        let mut q = vec![format!("camera_id={camera_id}"), format!("exposure_s={exp}")];
        for (key, value) in [("gain", gain.get()), ("offset_adu", offset.get()), ("set_temp_c", temp.get())] {
            if !value.trim().is_empty() {
                q.push(format!("{key}={}", api::encode(value.trim())));
            }
        }
        if let Ok(b) = bin.get().trim().parse::<u32>() {
            q.push(format!("bin_x={b}&bin_y={b}"));
        }
        fit.set(Some(SuggestScope::Query(q.join("&"))));
    };

    view! {
        <>
        <div class=SECTION>
            <label class=LABEL>"Which master fits…"</label>
            <select class="input mb-sp-2"
                    on:change=move |ev| {
                        if let Ok(id) = event_target_value(&ev).parse::<i64>() {
                            fit.set(Some(SuggestScope::Session(id)));
                        }
                    }>
                <option value="">"…a session's lights"</option>
                {move || sessions.get().ready().map(|list| list.iter().map(|s| view! {
                    <option value=api::i(s, "id").unwrap_or(0).to_string()>{session_title(s)}</option>
                }).collect_view())}
            </select>
            <select class="input"
                    on:change=move |ev| {
                        if let Ok(id) = event_target_value(&ev).parse::<i64>() {
                            fit.set(Some(SuggestScope::Project(id)));
                        }
                    }>
                <option value="">"…a project's lights"</option>
                {move || projects.get().ready().map(|list| list.iter().map(|p| view! {
                    <option value=api::i(p, "id").unwrap_or(0).to_string()>{api::s(p, "display_name")}</option>
                }).collect_view())}
            </select>
        </div>
        <div class=SECTION>
            <label class=LABEL>"…or lights you describe"</label>
            <div class="space-y-sp-2">
                <CameraSelect equipment=equipment selected=Signal::derive(move || camera.get())
                              on_pick=move |id| camera.set(id) any_label="Camera…" />
                <div class="grid grid-cols-2 gap-sp-2">
                    <input class="input" placeholder="gain" prop:value=move || gain.get()
                           on:input=move |ev| gain.set(event_target_value(&ev)) />
                    <input class="input" placeholder="offset" prop:value=move || offset.get()
                           on:input=move |ev| offset.set(event_target_value(&ev)) />
                    <input class="input" placeholder="exposure s" prop:value=move || exposure.get()
                           on:input=move |ev| exposure.set(event_target_value(&ev)) />
                    <input class="input" placeholder="temp °C" prop:value=move || temp.get()
                           on:input=move |ev| temp.set(event_target_value(&ev)) />
                    <input class="input" placeholder="bin" prop:value=move || bin.get()
                           on:input=move |ev| bin.set(event_target_value(&ev)) />
                </div>
                <button class="btn w-full"
                        disabled={move || camera.get().is_none()
                            || exposure.get().trim().parse::<f64>().is_err()}
                        on:click=ask>"Find masters"</button>
            </div>
        </div>
        </>
    }
}

// ── Importing ────────────────────────────────────────────────────────────────

/// The form that brings a master into the library, by server path or upload.
#[component]
fn ImportMasters() -> impl IntoView {
    let form = MasterForm::new();
    let path = RwSignal::new(String::new());
    let busy = RwSignal::new(false);
    let error = RwSignal::new(None::<String>);
    let results = RwSignal::new(Vec::<Value>::new());

    let finish = move |outcome: Result<Value, String>| {
        busy.set(false);
        match outcome {
            Ok(v) => {
                results.set(v.get("results").and_then(|r| r.as_array()).cloned().unwrap_or_default());
                bump_revision();
            }
            Err(e) => error.set(Some(e)),
        }
    };

    let import_path = move |_| {
        let p = path.get().trim().to_string();
        if p.is_empty() {
            return;
        }
        busy.set(true);
        error.set(None);
        results.set(Vec::new());
        let mut body = form.snapshot().to_json();
        if let Some(map) = body.as_object_mut() {
            map.insert("path".into(), json!(p));
        }
        leptos::task::spawn_local(async move {
            let outcome = api::post_json::<Value>("/api/masters/import-path", &body).await;
            if outcome.is_ok() {
                path.set(String::new());
            }
            finish(outcome);
        });
    };

    let upload_files = move |files: web_sys::FileList| {
        busy.set(true);
        error.set(None);
        results.set(Vec::new());
        let url = format!("/api/masters/import{}", form.snapshot().to_query());
        leptos::task::spawn_local(async move {
            finish(api::upload(&url, &files).await);
        });
    };

    let scalable_allowed = move || form.snapshot().scalable_allowed();

    view! {
        <div class="panel p-sp-4 space-y-sp-4">
            <div>
                <label class=LABEL>"Which kind of master?"</label>
                <TypePicker options=MASTER_TYPES.to_vec() selected=form.master_type />
                <p class="mt-sp-1 text-xs text-text-faint">
                    <span class="font-mono">"Master Dark"</span>", "
                    <span class="font-mono">"MASTER BIAS"</span>" and the plain type names are \
                     all understood, so the default is usually right. Choose one when the header \
                     says nothing useful."
                </p>
            </div>

            <div class="grid gap-sp-4" style="grid-template-columns: 1fr 1fr 1fr">
                <div>
                    <label class=LABEL>"Frames stacked into it"</label>
                    <input class="input" type="number" min="1"
                           placeholder="from the header"
                           prop:value=move || form.frames.get()
                           on:input=move |ev| form.frames.set(event_target_value(&ev)) />
                </div>
                <div>
                    <label class=LABEL>"Sensor temperature (°C)"</label>
                    <input class="input" placeholder="from the header"
                           prop:value=move || form.set_temp.get()
                           on:input=move |ev| form.set_temp.set(event_target_value(&ev)) />
                </div>
                <div>
                    <label class=LABEL>"Built by"</label>
                    <input class="input" placeholder="siril, pixinsight, wbpp…"
                           prop:value=move || form.built_by.get()
                           on:input=move |ev| form.built_by.set(event_target_value(&ev)) />
                </div>
            </div>

            <label class="flex items-start gap-sp-2 cursor-pointer">
                <input type="checkbox" class="mt-[3px]"
                       prop:checked=move || form.bias_subtracted.get()
                       on:change=move |ev| form.bias_subtracted.set(event_target_checked(&ev)) />
                <span class="text-sm text-text-dim">
                    "Its bias has already been subtracted"
                    <span class="block text-xs text-text-faint">
                        "Nothing in a FITS header records this reliably, so only you know. Leave it \
                         off if you are not sure: the only thing it unlocks is exposure scaling."
                    </span>
                </span>
            </label>

            <label class=move || format!("flex items-start gap-sp-2 {}",
                if scalable_allowed() { "cursor-pointer" } else { "opacity-50" })>
                <input type="checkbox" class="mt-[3px]"
                       disabled=move || !scalable_allowed()
                       prop:checked=move || form.snapshot().is_scalable()
                       on:change=move |ev| form.scalable.set(event_target_checked(&ev)) />
                <span class="text-sm text-text-dim">
                    "It may be scaled to other exposures"
                    <span class="block text-xs text-text-faint">
                        "Darks only, and only once the bias is gone: scaling a master that still \
                         holds its bias pedestal scales the pedestal too."
                    </span>
                </span>
            </label>

            <div class="grid gap-sp-4" style="grid-template-columns: 1fr 1fr">
                <div>
                    <label class=LABEL>"Name"</label>
                    <input class="input" placeholder="optional — e.g. 300s dark library 2026"
                           prop:value=move || form.name.get()
                           on:input=move |ev| form.name.set(event_target_value(&ev)) />
                </div>
                <div>
                    <label class=LABEL>"Notes"</label>
                    <input class="input" placeholder="anything worth remembering"
                           prop:value=move || form.notes.get()
                           on:input=move |ev| form.notes.set(event_target_value(&ev)) />
                </div>
            </div>

            <div class="border-t border-border-base pt-sp-3">
                <label class=LABEL>"Path to the file on the server"</label>
                <div class="flex gap-sp-2">
                    <input class="input" placeholder="/home/you/Masters/master_dark_300s.fit"
                           prop:value=move || path.get()
                           on:input=move |ev| path.set(event_target_value(&ev)) />
                    <button class="btn btn--primary shrink-0"
                            disabled=move || busy.get() || path.get().trim().is_empty()
                            on:click=import_path>
                        {move || if busy.get() { "Importing…" } else { "Import" }}
                    </button>
                </div>
                <p class="mt-sp-1 text-xs text-text-faint">
                    "The file is copied into the library and your original is left where it is. \
                     Prefer this to uploading — a 32-bit master is easily a quarter of a gigabyte."
                </p>
            </div>

            <div>
                <label class=LABEL>"Or upload"</label>
                <label class="btn inline-flex cursor-pointer">
                    "Choose files"
                    <input type="file" multiple accept=".fits,.fit,.fts" class="hidden"
                           on:change=move |ev| {
                               let input: web_sys::HtmlInputElement = event_target(&ev);
                               if let Some(files) = input.files() {
                                   upload_files(files);
                               }
                           } />
                </label>
            </div>

            {move || error.get().map(|e| view! { <div class="text-sm text-state-err">{e}</div> })}
            {move || {
                let list = results.get();
                (!list.is_empty()).then(|| view! { <ImportResults results=list /> })
            }}
        </div>
    }
}

// ── One master ───────────────────────────────────────────────────────────────

#[component]
fn MasterCard(master: Value) -> impl IntoView {
    let id = api::i(&master, "id").unwrap_or(0);
    let kind = api::s(&master, "master_type");
    let retired = api::b(&master, "is_retired");
    let hash = api::s(&master, "content_hash");
    let fits = api::i(&master, "matching_light_count").unwrap_or(0);
    let frames = api::i(&master, "source_frame_count");
    let size = api::f(&master, "file_size").unwrap_or(0.0);
    let built_by = api::s(&master, "built_by");
    let created = api::date_of(&api::s(&master, "created_at"));
    let title = master_title(&master);
    let summary = master_summary(&master);
    let camera = api::s(&master, "camera_name");
    let bias_subtracted = api::b(&master, "is_bias_subtracted");
    let scalable = api::b(&master, "is_scalable");

    let error = RwSignal::new(None::<String>);
    let confirm_delete = RwSignal::new(false);
    let editing = RwSignal::new(false);
    let name = RwSignal::new(api::opt_s(&master, "name").unwrap_or_default());
    let notes = RwSignal::new(api::opt_s(&master, "notes").unwrap_or_default());

    let patch = move |body: Value| {
        error.set(None);
        leptos::task::spawn_local(async move {
            match api::patch_json::<Value>(&format!("/api/masters/{id}"), &body).await {
                Ok(_) => bump_revision(),
                Err(e) => error.set(Some(e)),
            }
        });
    };
    let delete = move |_| {
        if !confirm_delete.get() {
            confirm_delete.set(true);
            return;
        }
        error.set(None);
        leptos::task::spawn_local(async move {
            match api::delete(&format!("/api/masters/{id}")).await {
                Ok(()) => bump_revision(),
                Err(e) => error.set(Some(e)),
            }
        });
    };

    view! {
        <div class=format!("panel p-sp-3 {}", if retired { "opacity-60" } else { "" })>
            <div class="flex items-start gap-sp-3">
                <img class="w-[64px] h-[64px] object-cover rounded shrink-0 bg-bg-input"
                     src=format!("/api/thumb/{hash}") alt="" loading="lazy" />
                <div class="min-w-0 flex-1">
                    <div class="flex items-center justify-between gap-sp-2">
                        <span class="text-sm text-text truncate">{title}</span>
                        <span class="badge text-accent shrink-0">{kind}</span>
                    </div>
                    <div class="mt-sp-1 text-xs text-text-muted truncate">{summary}</div>
                    <div class="text-xs text-text-faint truncate">{camera}</div>
                </div>
            </div>

            <div class="mt-sp-2 flex flex-wrap gap-sp-1">
                {frames.map(|n| view! { <span class="badge">{n}" frames"</span> })}
                {bias_subtracted.then(|| view! { <span class="badge text-state-ok">"bias subtracted"</span> })}
                {scalable.then(|| view! { <span class="badge text-state-ok">"scalable"</span> })}
                {retired.then(|| view! { <span class="badge text-state-warn">"retired"</span> })}
                <span class=format!("badge {}", if fits > 0 { "text-text-dim" } else { "text-state-warn" })
                      title="live lights with exactly this camera, binning, gain, offset and size">
                    {if fits > 0 { format!("fits {fits} lights") } else { "fits no light yet".to_string() }}
                </span>
            </div>

            <div class="mt-sp-2 text-xs text-text-faint">
                {api::format_bytes(size)}" · "{built_by}" · imported "{created}
            </div>

            {move || editing.get().then(|| view! {
                <div class="mt-sp-2 space-y-sp-2">
                    <input class="input" placeholder="name" prop:value=move || name.get()
                           on:input=move |ev| name.set(event_target_value(&ev)) />
                    <input class="input" placeholder="notes" prop:value=move || notes.get()
                           on:input=move |ev| notes.set(event_target_value(&ev)) />
                    <button class="btn btn--primary"
                            on:click=move |_| {
                                patch(json!({ "name": name.get(), "notes": notes.get() }));
                                editing.set(false);
                            }>"Save"</button>
                </div>
            })}

            <div class="mt-sp-3 flex items-center gap-sp-2 flex-wrap">
                <a class="btn" href=format!("/api/masters/{id}/file") download=true>"Download"</a>
                <button class="btn" on:click=move |_| editing.update(|v| *v = !*v)>
                    {move || if editing.get() { "Cancel" } else { "Edit" }}
                </button>
                <button class="btn" on:click=move |_| patch(json!({ "is_retired": !retired }))>
                    {if retired { "Un-retire" } else { "Retire" }}
                </button>
                <button class="btn btn--danger ml-auto" on:click=delete>
                    {move || if confirm_delete.get() { "Really delete" } else { "Delete" }}
                </button>
            </div>
            {move || confirm_delete.get().then(|| view! {
                <p class="mt-sp-1 text-xs text-text-faint">
                    "Deleting removes the file from the library for good. Retiring keeps it, \
                     downloadable, and stops it being suggested."
                </p>
            })}
            {move || error.get().map(|e| view! { <div class="mt-sp-2 text-sm text-state-err">{e}</div> })}
        </div>
    }
}

// ── Suggestions ──────────────────────────────────────────────────────────────

/// Which master fits each kind of light in a session, a project or one frame.
///
/// One row per light class — one camera setting, exposure and temperature —
/// with the best bias and dark, why they won, and, when nothing fits, the
/// nearest misses and the rule that refused each one.
#[component]
pub fn MasterSuggestions(scope: SuggestScope) -> impl IntoView {
    let resp = RwSignal::new(Load::<SuggestResponse>::Idle);
    let revision = use_context::<RwSignal<u32>>().unwrap_or_else(|| RwSignal::new(0));
    let url = scope.url();
    Effect::new(move |_| {
        revision.get();
        fetch_into(resp, url.clone());
    });

    view! {
        {move || match resp.get() {
            Load::Ready(r) if r.classes.is_empty() => view! {
                <div class="text-sm text-text-faint">
                    "No lights to find masters for yet."
                </div>
            }.into_any(),
            Load::Ready(r) => view! {
                <div class="space-y-sp-3">
                    {r.classes.into_iter().map(|c| view! { <ClassRow suggestion=c /> }).collect_view()}
                </div>
            }.into_any(),
            Load::Failed(e) => view! { <div class="text-sm text-state-err">{e}</div> }.into_any(),
            _ => view! { <div class="text-sm text-text-faint">"Looking…"</div> }.into_any(),
        }}
    }
}

#[component]
fn ClassRow(suggestion: ClassSuggestion) -> impl IntoView {
    let c = &suggestion.class;
    let camera_id = c.camera_id;
    let counts = (c.light_count > 0).then(|| format!(
        "{} light{} · {}",
        c.light_count,
        if c.light_count == 1 { "" } else { "s" },
        api::format_duration(c.total_exposure_s)
    ));
    view! {
        <div class="panel p-sp-3">
            <div class="flex items-baseline gap-sp-2">
                <span class="text-sm text-text truncate">{class_summary(c)}</span>
                {counts.map(|t| view! { <span class="ml-auto text-xs text-text-faint shrink-0">{t}</span> })}
            </div>
            <div class="mt-sp-2 grid gap-sp-3" style="grid-template-columns: 1fr 1fr">
                <RoleColumn label="Bias" role=suggestion.bias.clone() camera_id=camera_id />
                <RoleColumn label="Dark" role=suggestion.dark.clone() camera_id=camera_id />
            </div>
        </div>
    }
}

#[component]
fn RoleColumn(label: &'static str, role: RoleSuggestion, camera_id: i64) -> impl IntoView {
    let nav = use_nav();
    let RoleSuggestion {
        best,
        alternatives,
        near_misses,
    } = role;
    view! {
        <div class="min-w-0">
            <div class="text-xs text-text-faint mb-sp-1">{label}</div>
            {match best {
                Some(s) => view! {
                    <div>
                        <BestMaster scored=s />
                        {(!alternatives.is_empty()).then(|| view! {
                            <div class="mt-sp-1 text-xs text-text-faint">
                                "also fits: "
                                {alternatives.iter().map(|a| master_ref_title(&a.master))
                                    .collect::<Vec<_>>().join(", ")}
                            </div>
                        })}
                    </div>
                }.into_any(),
                None => view! {
                    <div>
                        <div class="text-sm text-state-warn">"None fits"</div>
                        <NearMisses misses=near_misses />
                        <button class="btn mt-sp-2"
                                on:click=move |_| nav.open_masters(Some(camera_id))>
                            "Import one"
                        </button>
                    </div>
                }.into_any(),
            }}
        </div>
    }
}

#[component]
fn BestMaster(scored: Scored) -> impl IntoView {
    let Scored { master, score, rules } = scored;
    let id = master.id;
    view! {
        <div>
            <div class="flex items-center gap-sp-2">
                <span class="text-sm text-text truncate">{master_ref_title(&master)}</span>
                // Score 0 is a perfect fit; anything above it is a compromise
                // the reasons below explain.
                <span class=format!("badge ml-auto shrink-0 {}",
                    if score <= 0.0 { "text-state-ok" } else { "text-text-muted" })
                      title="sum of penalties — lower is better, 0 is a perfect fit">
                    {format!("{score:.1}")}
                </span>
                <a class="btn shrink-0" href=format!("/api/masters/{id}/file") download=true>"↓"</a>
            </div>
            <Reasons rules=rules />
        </div>
    }
}

/// The rules that priced a master, one line each.
#[component]
pub fn Reasons(rules: Vec<Rule>) -> impl IntoView {
    (!rules.is_empty()).then(|| view! {
        <div class="mt-sp-1 space-y-[1px]">
            {rules.into_iter().map(|r| {
                let text = r.detail.clone().unwrap_or_else(|| r.name.replace('_', " "));
                view! {
                    <div class="text-xs text-text-faint">
                        {text}" (+"{format!("{:.1}", r.penalty)}")"
                    </div>
                }
            }).collect_view()}
        </div>
    })
}

#[component]
fn NearMisses(misses: Vec<NearMiss>) -> impl IntoView {
    (!misses.is_empty()).then(|| view! {
        <div class="mt-sp-1 space-y-[2px]">
            {misses.into_iter().map(|m| view! {
                <div class="text-xs">
                    <span class="text-text-dim">{master_ref_title(&m.master)}</span>
                    <span class="text-text-faint">" — "{m.why}</span>
                </div>
            }).collect_view()}
        </div>
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_become_a_query_only_for_what_is_set() {
        assert_eq!(MasterFilters::default().to_url(), "/api/masters");
        let f = MasterFilters {
            master_type: "dark".into(),
            camera_id: Some(3),
            include_retired: true,
        };
        assert_eq!(
            f.to_url(),
            "/api/masters?master_type=dark&camera_id=3&include_retired=true"
        );
    }

    #[test]
    fn scaling_is_offered_only_for_a_bias_subtracted_dark() {
        let mut p = MasterImportParams {
            scalable: true,
            ..Default::default()
        };
        assert!(!p.is_scalable(), "not bias-subtracted");
        p.bias_subtracted = true;
        assert!(p.is_scalable());
        p.master_type = "bias".into();
        assert!(!p.is_scalable(), "a bias never scales");
    }

    #[test]
    fn import_params_encode_for_both_doors() {
        let p = MasterImportParams {
            master_type: "dark".into(),
            bias_subtracted: true,
            scalable: true,
            frames: Some(40),
            set_temp_c: Some(-10.0),
            name: "dark library & co".into(),
            ..Default::default()
        };
        assert_eq!(
            p.to_query(),
            "?is_bias_subtracted=true&is_scalable=true&master_type=dark\
             &name=dark%20library%20%26%20co&source_frame_count=40&set_temp_c=-10"
        );
        let j = p.to_json();
        assert_eq!(j["source_frame_count"], 40);
        assert_eq!(j["set_temp_c"], -10.0);
        assert!(j.get("notes").is_none(), "empty fields are left out");
    }

    #[test]
    fn a_master_summary_names_what_decides_a_fit() {
        let m = json!({
            "master_type": "dark", "exposure_s": 300.0, "ccd_temp_c": -10.0,
            "gain": 100, "offset_adu": 30, "bin_x": 1, "bin_y": 1
        });
        assert_eq!(master_summary(&m), "5m · sensor -10 °C · g100 o30 · bin 1×1");
        assert_eq!(master_title(&m), "Master dark");
    }

    #[test]
    fn suggestion_urls_follow_their_scope() {
        assert_eq!(SuggestScope::Session(4).url(), "/api/sessions/4/masters");
        assert_eq!(SuggestScope::Project(2).url(), "/api/projects/2/masters");
        assert_eq!(
            SuggestScope::Query("camera_id=1&exposure_s=300".into()).url(),
            "/api/masters/suggest?camera_id=1&exposure_s=300"
        );
    }

    /// The panel deserializes the server's own type; this is the shape it must
    /// accept, written as the server writes it.
    #[test]
    fn a_suggestion_response_deserializes() {
        let raw = r#"{"classes":[{
            "class":{"camera_id":1,"camera_name":"ASI2600MM","camera_is_cooled":true,
                     "gain":100,"offset_adu":30,"bin_x":1,"bin_y":1,"width_px":6248,
                     "height_px":4176,"readout_mode":null,"exposure_s":300.0,
                     "set_temp_c":-10.0,"ccd_temp_c":-9.8,"temp_is_setpoint":true,
                     "first_obs_utc":"2026-07-25T22:00:00.000Z","light_count":42,
                     "total_exposure_s":12600.0},
            "bias":{"best":null,"alternatives":[],"near_misses":[]},
            "dark":{"best":{"master":{"id":7,"master_type":"dark","name":null,
                                      "exposure_s":300.0,"set_temp_c":-10.0,"ccd_temp_c":null,
                                      "frame_count":30,"is_scalable":false,
                                      "obs_start_utc":null,"file_size":104857600},
                            "score":0.5,
                            "rules":[{"name":"age","delta":50.0,"penalty":0.5,"detail":null}]},
                    "alternatives":[],
                    "near_misses":[{"master":{"id":8,"master_type":"dark","name":"old",
                                              "exposure_s":180.0,"set_temp_c":null,
                                              "ccd_temp_c":null,"frame_count":null,
                                              "is_scalable":false,"obs_start_utc":null,
                                              "file_size":1},
                                    "rule":"exposure","why":"dark is 180s"}]}
        }]}"#;
        let r: SuggestResponse = serde_json::from_str(raw).unwrap();
        let c = &r.classes[0];
        assert_eq!(class_summary(&c.class), "ASI2600MM · g100 o30 · bin 1×1 · 5m · -10 °C");
        let best = c.dark.best.as_ref().unwrap();
        assert_eq!(best.master.id, 7);
        assert_eq!(master_ref_title(&best.master), "Master dark 5m -10 °C");
        assert_eq!(c.dark.near_misses[0].rule, "exposure");
    }
}
