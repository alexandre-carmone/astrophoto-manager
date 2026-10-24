//! Talking to the server.
//!
//! Responses are handled as `serde_json::Value` rather than typed structs: the
//! frame view is wide and mostly passed straight through to display, so mirroring
//! every column here would be a second schema to keep in sync for no safety gain.
//! The one exception is the part with real logic in it — which master fits which
//! lights, and why — which arrives as `astro_core::calibration::SuggestResponse`,
//! the very type the server serialized.

use serde_json::Value;

pub type ApiResult<T> = Result<T, String>;

async fn parse<T: serde::de::DeserializeOwned>(resp: gloo_net::http::Response) -> ApiResult<T> {
    if !resp.ok() {
        // The server sends { error, code }; show the sentence if it is there.
        let body = resp.text().await.unwrap_or_default();
        let message = serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(String::from))
            .unwrap_or_else(|| format!("HTTP {}", resp.status()));
        return Err(message);
    }
    resp.json::<T>().await.map_err(|e| e.to_string())
}

pub async fn get_json<T: serde::de::DeserializeOwned>(url: &str) -> ApiResult<T> {
    let resp = gloo_net::http::Request::get(url)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    parse(resp).await
}

pub async fn post_json<T: serde::de::DeserializeOwned>(url: &str, body: &Value) -> ApiResult<T> {
    let resp = gloo_net::http::Request::post(url)
        .header("Content-Type", "application/json")
        .body(body.to_string())
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(|e| e.to_string())?;
    parse(resp).await
}

pub async fn patch_json<T: serde::de::DeserializeOwned>(url: &str, body: &Value) -> ApiResult<T> {
    let resp = gloo_net::http::Request::patch(url)
        .header("Content-Type", "application/json")
        .body(body.to_string())
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(|e| e.to_string())?;
    parse(resp).await
}

/// Send files as one multipart POST, the way both uploaders do.
///
/// Options ride on `url`'s query string rather than as multipart fields: a
/// browser sends parts in DOM order, so a field after the files would arrive
/// after they had been processed. Goes through [`parse`], so a refusal comes
/// back as the server's own sentence rather than as silence.
pub async fn upload(url: &str, files: &web_sys::FileList) -> ApiResult<Value> {
    let form = web_sys::FormData::new().map_err(|_| "could not prepare the upload".to_string())?;
    for i in 0..files.length() {
        if let Some(file) = files.get(i) {
            let _ = form.append_with_blob_and_filename("files", &file, &file.name());
        }
    }
    let resp = gloo_net::http::Request::post(url)
        .body(form)
        .map_err(|e| e.to_string())?
        .send()
        .await
        .map_err(|e| e.to_string())?;
    parse(resp).await
}

/// Percent-encode a query-string value. Target and master names really do
/// contain spaces, `+` and `&`, so they cannot be passed through raw.
pub fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// DELETE, for the endpoints that answer `204 No Content`.
///
/// Separate from the others because there is nothing to deserialize on success,
/// but the `{ error, code }` body on failure still matters — a refused session
/// delete says *why*, and that sentence is the entire user-facing feedback.
pub async fn delete(url: &str) -> ApiResult<()> {
    let resp = gloo_net::http::Request::delete(url)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if resp.ok() {
        return Ok(());
    }
    let body = resp.text().await.unwrap_or_default();
    Err(serde_json::from_str::<Value>(&body)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(String::from))
        .unwrap_or_else(|| format!("HTTP {}", resp.status())))
}

// ── Value accessors ──────────────────────────────────────────────────────────
//
// SQLite is dynamically typed and the API passes values through as they come
// back, so a numeric column can arrive as a number or a string depending on how
// it was written. These helpers accept either rather than silently rendering an
// empty cell.

pub fn s(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

pub fn opt_s(v: &Value, key: &str) -> Option<String> {
    let out = s(v, key);
    (!out.is_empty()).then_some(out)
}

pub fn i(v: &Value, key: &str) -> Option<i64> {
    match v.get(key) {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.parse().ok(),
        _ => None,
    }
}

pub fn f(v: &Value, key: &str) -> Option<f64> {
    match v.get(key) {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.parse().ok(),
        _ => None,
    }
}

/// Truthiness of a field.
///
/// Handles real JSON booleans as well as SQLite's 0/1 integers: rows fetched
/// from the database arrive as integers, but values serialized from Rust structs
/// arrive as `true`/`false`, and treating the latter as "missing" silently
/// inverts them.
pub fn b(v: &Value, key: &str) -> bool {
    match v.get(key) {
        Some(Value::Bool(b)) => *b,
        _ => matches!(i(v, key), Some(n) if n != 0),
    }
}

// ── Formatting ───────────────────────────────────────────────────────────────

/// Integration time, in the units an imager actually thinks in.
pub fn format_duration(seconds: f64) -> String {
    if seconds <= 0.0 {
        return "—".into();
    }
    let total = seconds.round() as i64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let sec = total % 60;
    if h > 0 {
        format!("{h}h {m:02}m")
    } else if m > 0 {
        format!("{m}m {sec:02}s")
    } else {
        format!("{sec}s")
    }
}

/// A single exposure length. `300s` reads better than `5m` on a frame tile,
/// but a 20-minute sub does not.
pub fn format_exposure(seconds: f64) -> String {
    if seconds >= 60.0 && (seconds % 60.0).abs() < 0.01 {
        format!("{}m", (seconds / 60.0).round() as i64)
    } else if seconds >= 1.0 {
        format!("{}s", (seconds * 100.0).round() / 100.0)
    } else {
        format!("{}ms", (seconds * 1000.0).round() as i64)
    }
}

/// `00h42m44s +41°16'09"` — the form every planetarium and catalogue prints, and
/// therefore the only form worth showing next to a plate solve.
pub fn format_ra_dec(ra_deg: f64, dec_deg: f64) -> String {
    // Round to whole seconds *first*, then split. Rounding each field on its own
    // lets 59.7 seconds print as "60", which is the classic way sexagesimal
    // formatting goes wrong.
    let ra_secs = (ra_deg.rem_euclid(360.0) / 15.0 * 3600.0).round() as i64 % 86_400;
    let (h, m, s) = (ra_secs / 3600, (ra_secs % 3600) / 60, ra_secs % 60);

    let sign = if dec_deg < 0.0 { '-' } else { '+' };
    let dec_secs = (dec_deg.abs() * 3600.0).round() as i64;
    let (d, am, asec) = (dec_secs / 3600, (dec_secs % 3600) / 60, dec_secs % 60);

    format!("{h:02}h{m:02}m{s:02}s {sign}{d:02}°{am:02}'{asec:02}\"")
}

/// How much a frame's coordinates can be trusted, in words.
pub fn coord_source_label(coord_source: &str, solver: Option<&str>) -> &'static str {
    match (coord_source, solver) {
        ("wcs", Some("astap")) => "plate solve (ASTAP)",
        ("wcs", _) => "plate solve (header)",
        ("radec", _) => "mount RA/DEC",
        ("objct", _) => "OBJCTRA/OBJCTDEC",
        ("user", _) => "set by hand",
        _ => "unknown",
    }
}

/// `-10 °C`, or `-9.5 °C` when the half matters.
pub fn format_temp(celsius: f64) -> String {
    if (celsius - celsius.round()).abs() < 0.05 {
        format!("{} °C", celsius.round() as i64)
    } else {
        format!("{celsius:.1} °C")
    }
}

pub fn format_bytes(bytes: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    format!("{v:.1} {}", UNITS[unit])
}

/// `2026-07-25T22:14:03.250Z` → `2026-07-25 22:14`.
pub fn format_timestamp(iso: &str) -> String {
    let (date, rest) = match iso.split_once('T') {
        Some(v) => v,
        None => return iso.to_string(),
    };
    let time: String = rest.chars().take(5).collect();
    format!("{date} {time}")
}

pub fn date_of(iso: &str) -> String {
    iso.split('T').next().unwrap_or(iso).to_string()
}

/// Tailwind text colour for a filter, so LRGB and narrowband channels are
/// distinguishable at a glance in a dense grid.
pub fn filter_color(kind: &str) -> &'static str {
    match kind {
        "L" => "text-f-lum",
        "R" => "text-f-red",
        "G" => "text-f-green",
        "B" => "text-f-blue",
        "Ha" => "text-f-ha",
        "OIII" => "text-f-oiii",
        "SII" => "text-f-sii",
        _ => "text-f-none",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_read_the_way_an_imager_thinks() {
        assert_eq!(format_duration(0.0), "—");
        assert_eq!(format_duration(45.0), "45s");
        assert_eq!(format_duration(300.0), "5m 00s");
        assert_eq!(format_duration(7200.0), "2h 00m");
        assert_eq!(format_duration(9000.0), "2h 30m");
    }

    #[test]
    fn exposures_keep_seconds_until_they_get_long() {
        assert_eq!(format_exposure(0.001), "1ms");
        assert_eq!(format_exposure(2.5), "2.5s");
        assert_eq!(format_exposure(300.0), "5m");
        assert_eq!(format_exposure(90.0), "90s");
    }

    #[test]
    fn coordinates_print_the_way_a_catalogue_prints_them() {
        // M 31.
        assert_eq!(format_ra_dec(10.6847, 41.2687), "00h42m44s +41°16'07\"");
        // A negative declination keeps its sign on the whole value, not just
        // the degrees field.
        assert_eq!(format_ra_dec(83.8221, -5.3911), "05h35m17s -05°23'28\"");
        // RA wraps rather than printing 24h.
        assert_eq!(format_ra_dec(360.0, 0.0), "00h00m00s +00°00'00\"");
        assert_eq!(format_ra_dec(-1.0, 0.0), "23h56m00s +00°00'00\"");
        // A value that rounds up through a whole minute carries instead of
        // printing a 60 in the seconds field.
        assert_eq!(format_ra_dec(359.9999, 89.99999), "00h00m00s +90°00'00\"");
    }

    #[test]
    fn the_coordinate_source_says_who_produced_it() {
        assert_eq!(
            coord_source_label("wcs", Some("astap")),
            "plate solve (ASTAP)"
        );
        assert_eq!(
            coord_source_label("wcs", Some("header")),
            "plate solve (header)"
        );
        assert_eq!(coord_source_label("radec", None), "mount RA/DEC");
        assert_eq!(coord_source_label("none", None), "unknown");
    }

    #[test]
    fn numeric_accessors_tolerate_string_encoded_numbers() {
        let v = serde_json::json!({ "a": 5, "b": "7", "c": 1.5, "d": "x" });
        assert_eq!(i(&v, "a"), Some(5));
        assert_eq!(i(&v, "b"), Some(7));
        assert_eq!(f(&v, "c"), Some(1.5));
        assert_eq!(i(&v, "d"), None);
        assert_eq!(i(&v, "missing"), None);
    }

    #[test]
    fn booleans_come_from_both_sqlite_integers_and_real_json_bools() {
        // Database rows give 0/1; values serialized from Rust structs give
        // true/false. Missing the latter would render every candidate as
        // rejected.
        let v = serde_json::json!({ "a": 1, "b": 0, "c": true, "d": false });
        assert!(b(&v, "a"));
        assert!(!b(&v, "b"));
        assert!(b(&v, "c"));
        assert!(!b(&v, "d"));
        assert!(!b(&v, "missing"));
    }

    #[test]
    fn query_values_are_percent_encoded() {
        assert_eq!(encode("Sh2-155"), "Sh2-155");
        assert_eq!(encode("heart nebula"), "heart%20nebula");
        assert_eq!(encode("a&b+c"), "a%26b%2Bc");
        // Multi-byte characters are encoded byte by byte, never passed raw.
        assert_eq!(encode("—"), "%E2%80%94");
    }

    #[test]
    fn temperatures_keep_a_decimal_only_when_it_matters() {
        assert_eq!(format_temp(-10.0), "-10 °C");
        assert_eq!(format_temp(-9.5), "-9.5 °C");
        assert_eq!(format_temp(12.04), "12 °C");
    }

    #[test]
    fn timestamps_shorten_to_minute_precision() {
        assert_eq!(
            format_timestamp("2026-07-25T22:14:03.250Z"),
            "2026-07-25 22:14"
        );
        assert_eq!(date_of("2026-07-25T22:14:03.250Z"), "2026-07-25");
    }
}
