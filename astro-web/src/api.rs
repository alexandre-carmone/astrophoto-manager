//! Talking to the server.
//!
//! Responses are handled as `serde_json::Value` rather than typed structs: the
//! frame view is wide and mostly passed straight through to display, so mirroring
//! every column here would be a second schema to keep in sync for no safety gain.
//! The parts that carry real logic — calibration match explanations — come from
//! `astro_core`, so those stay typed.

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
    fn timestamps_shorten_to_minute_precision() {
        assert_eq!(
            format_timestamp("2026-07-25T22:14:03.250Z"),
            "2026-07-25 22:14"
        );
        assert_eq!(date_of("2026-07-25T22:14:03.250Z"), "2026-07-25");
    }
}
