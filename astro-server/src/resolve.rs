//! Turning a frame's header text into database rows: which camera, which
//! optical train, which session, which target, which mosaic panel.
//!
//! Everything here is lookup-or-create. Auto-created rows are marked
//! unconfirmed, because the two identities that matter most for correctness —
//! whether a camera is cooled, and which optical train a frame belongs to — are
//! guessable but not reliably so, and a wrong guess corrupts calibration
//! matching silently rather than loudly.

use anyhow::{Context, Result};
use astro_core::headers::FrameMeta;
use astro_core::model::angle;
use chrono::{DateTime, Datelike, Duration, Utc};
use chrono_tz::Tz;
use sqlx::{Row, SqlitePool};

use crate::db::Db;

/// Normalize a free-text name into a stable match key: uppercase, all
/// non-alphanumerics removed.
pub fn normalize_key(raw: &str) -> String {
    deunicode::deunicode(raw)
        .to_ascii_uppercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

// ── Targets ──────────────────────────────────────────────────────────────────

/// Canonical form of a catalogue designation, plus the catalogue it came from.
#[derive(Debug, Clone, PartialEq)]
pub struct TargetName {
    pub display: String,
    pub norm: String,
    pub catalog: Option<String>,
    pub number: Option<String>,
    /// Mosaic panel number carried in the name, when there is one.
    ///
    /// Capture software records this and it is far more reliable than inferring
    /// panels from where the telescope was pointing — which cannot tell a mosaic
    /// apart from the same target reframed.
    pub panel: Option<i64>,
    /// The panel text as written, e.g. `"Panel 2"`, for display.
    pub panel_label: Option<String>,
}

/// Catalogue prefixes we canonicalize. Ordered longest-first so `SH2` is tried
/// before `S`, and the two-letter ones before the single letters.
const CATALOGS: &[&str] = &[
    "ABELL",
    "BARNARD",
    "CED",
    "GUM",
    "HICKSON",
    "LBN",
    "LDN",
    "MELOTTE",
    "NGC",
    "PGC",
    "SH2",
    "STOCK",
    "TRUMPLER",
    "UGC",
    "VDB",
    "COLLINDER",
    "IC",
    "M",
    "B",
    "CR",
];

/// Trailing tokens that are a *filter*, not part of the object's name.
const FILTER_SUFFIXES: &[&str] = &[
    "L", "R", "G", "B", "HA", "OIII", "O3", "SII", "S2", "HB", "LUM", "LRGB", "RGB", "SHO", "HOO",
];

/// Parse an `OBJECT` string into a canonical target name.
///
/// `OBJECT` is the least trustworthy field in a FITS header: it holds
/// `M31`, `M 31`, `Andromeda`, `NGC224`, `M31_L` with the filter baked in,
/// `M31 Panel 2`, or the name of a capture sequence. This strips the noise that
/// can be stripped reliably and leaves the rest to alias matching and the user.
pub fn parse_target_name(raw: &str) -> Option<TargetName> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Split off a mosaic panel marker: 'M31 Panel 2', 'M31-pane1', 'M31 tile 03',
    // or the Ekos mosaic tool's 'M 31-1'. The number is kept, not discarded — it
    // is the most reliable panel information available.
    let (mut body, panel, panel_label) = split_panel_marker(trimmed);
    // Then a trailing filter token: 'M31_L', 'NGC 7000 - Ha'.
    body = strip_filter_suffix(&body);

    let norm = normalize_key(&body);
    if norm.is_empty() {
        return None;
    }

    // Canonicalize a catalogue designation, so 'SH2 240', 'Sh2-240' and 'SH2240'
    // all resolve to the same target rather than three.
    for cat in CATALOGS {
        if let Some(rest) = norm.strip_prefix(cat) {
            if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                let number = rest.trim_start_matches('0');
                let number = if number.is_empty() { "0" } else { number };
                let canonical = format!("{cat}{number}");
                let display = match *cat {
                    "M" => format!("M {number}"),
                    "SH2" => format!("Sh2-{number}"),
                    other => format!("{other} {number}"),
                };
                return Some(TargetName {
                    display,
                    norm: canonical,
                    catalog: Some(cat.to_string()),
                    number: Some(number.to_string()),
                    panel,
                    panel_label,
                });
            }
        }
    }

    Some(TargetName {
        display: body.trim().to_string(),
        norm,
        catalog: None,
        number: None,
        panel,
        panel_label,
    })
}

/// Split a mosaic panel marker off a target name, returning the remaining name,
/// the panel number, and the marker as written.
///
/// Two forms are recognised:
///
/// 1. An explicit keyword — `M31 Panel 2`, `M31-pane1`, `M31 tile 03` — which is
///    what N.I.N.A.'s framing wizard and most planning tools produce.
/// 2. A trailing `-<n>` or `_<n>` **only when the head is already a complete
///    catalogue designation** — `M 31-1`, `NGC 7000-3` — which is what the KStars
///    mosaic tool produces.
///
/// That second condition is doing real work: `Sh2-240` is a catalogue
/// designation whose hyphen belongs to the name, not panel 240 of `SH2`. The
/// head `Sh2` has no number of its own, so it is not a complete designation and
/// the suffix is left alone. `M 31` does have one, so `-1` is a panel.
fn split_panel_marker(s: &str) -> (String, Option<i64>, Option<String>) {
    let lower = s.to_ascii_lowercase();

    for marker in ["panel", "pane", "tile", "mosaic"] {
        if let Some(pos) = lower.rfind(marker) {
            let tail = &lower[pos + marker.len()..];
            let digits: String = tail
                .chars()
                .filter(|c| !c.is_whitespace() && *c != '-' && *c != '_' && *c != '#')
                .collect();
            // Only split when what follows is purely a number — 'Pelican Nebula'
            // must not lose its tail to the 'pane' in 'Pelican'.
            if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                let head = s[..pos].trim_end_matches([' ', '-', '_', '#']);
                if !head.trim().is_empty() {
                    let n = digits.parse::<i64>().ok();
                    return (head.trim().to_string(), n, n.map(|n| format!("Panel {n}")));
                }
            }
        }
    }

    // The KStars mosaic-tool form: a complete designation followed by -<n>.
    if let Some(pos) = s.rfind(['-', '_']) {
        let (head, tail) = s.split_at(pos);
        let digits = &tail[1..];
        if !digits.is_empty()
            && digits.chars().all(|c| c.is_ascii_digit())
            && is_complete_designation(head)
        {
            if let Ok(n) = digits.parse::<i64>() {
                return (head.trim().to_string(), Some(n), Some(format!("Panel {n}")));
            }
        }
    }

    (s.to_string(), None, None)
}

/// Whether a string is a catalogue designation on its own — a known prefix
/// followed by digits, like `M 31` or `NGC 7000`.
fn is_complete_designation(s: &str) -> bool {
    let norm = normalize_key(s);
    CATALOGS.iter().any(|cat| {
        norm.strip_prefix(cat)
            .map(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()))
            .unwrap_or(false)
    })
}

fn strip_filter_suffix(s: &str) -> String {
    let trimmed = s.trim();
    // The separator must be explicit; otherwise 'NGC 7000 B' could be a real
    // designation rather than the blue channel.
    let split = trimmed.rfind(['_', '-']).or_else(|| {
        trimmed
            .rfind(' ')
            .filter(|_| trimmed.matches(' ').count() > 1)
    });
    if let Some(pos) = split {
        let (head, tail) = trimmed.split_at(pos);
        let tail_norm = normalize_key(tail);
        if FILTER_SUFFIXES.contains(&tail_norm.as_str()) && !head.trim().is_empty() {
            return head.trim_end_matches([' ', '-', '_']).to_string();
        }
    }
    trimmed.to_string()
}

/// Look up a target by canonical name, then by alias.
pub async fn find_target(pool: &SqlitePool, norm: &str) -> Result<Option<i64>> {
    if let Some(row) = sqlx::query("SELECT id FROM targets WHERE norm_name = ?")
        .bind(norm)
        .fetch_optional(pool)
        .await?
    {
        return Ok(Some(row.get(0)));
    }
    let row = sqlx::query("SELECT target_id FROM target_aliases WHERE alias = ?")
        .bind(norm)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(|r| r.get(0)))
}

/// Find a target whose recorded position is within `radius_deg` of `(ra, dec)`.
///
/// The fallback for when the `OBJECT` string is useless but the frame was plate
/// solved. Only one hit counts: two targets in the cone means the answer is
/// ambiguous and the user should decide.
pub async fn find_target_by_position(
    pool: &SqlitePool,
    ra: f64,
    dec: f64,
    radius_deg: f64,
) -> Result<Option<i64>> {
    // Pre-filter on declination, which is a plain range and uses the index;
    // exact angular separation is then computed only for the survivors. An RA
    // range would need wraparound handling for no benefit at this scale.
    let rows = sqlx::query(
        "SELECT id, ra_j2000_deg, dec_j2000_deg FROM targets
         WHERE ra_j2000_deg IS NOT NULL AND dec_j2000_deg IS NOT NULL
           AND dec_j2000_deg BETWEEN ? AND ?",
    )
    .bind(dec - radius_deg)
    .bind(dec + radius_deg)
    .fetch_all(pool)
    .await?;

    let mut hits = Vec::new();
    for r in rows {
        let id: i64 = r.get(0);
        let tra: f64 = r.get(1);
        let tdec: f64 = r.get(2);
        if angle::separation_deg(ra, dec, tra, tdec) <= radius_deg {
            hits.push(id);
        }
    }
    Ok((hits.len() == 1).then(|| hits[0]))
}

/// Create a target, or return the existing one with the same canonical name.
pub async fn get_or_create_target(
    db: &Db,
    name: &TargetName,
    ra: Option<f64>,
    dec: Option<f64>,
) -> Result<i64> {
    if let Some(id) = find_target(&db.read, &name.norm).await? {
        // Backfill coordinates for a target that was created from a name alone.
        if ra.is_some() {
            sqlx::query(
                "UPDATE targets SET ra_j2000_deg = COALESCE(ra_j2000_deg, ?),
                                    dec_j2000_deg = COALESCE(dec_j2000_deg, ?)
                 WHERE id = ?",
            )
            .bind(ra)
            .bind(dec)
            .bind(id)
            .execute(&db.write)
            .await?;
        }
        return Ok(id);
    }

    let row = sqlx::query(
        "INSERT INTO targets (name, norm_name, catalog, catalog_number, ra_j2000_deg, dec_j2000_deg)
         VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT(norm_name) DO UPDATE SET name = name
         RETURNING id",
    )
    .bind(&name.display)
    .bind(&name.norm)
    .bind(&name.catalog)
    .bind(&name.number)
    .bind(ra)
    .bind(dec)
    .fetch_one(&db.write)
    .await
    .context("creating target")?;
    let id: i64 = row.get(0);
    tracing::info!(target = %name.display, id, "new target");
    Ok(id)
}

// ── Sessions ─────────────────────────────────────────────────────────────────

/// The local civil date of the evening an observation belongs to.
///
/// Computed as the local date of `(observation - 12h)`, so everything from noon
/// on day D to noon on day D+1 is night D. This is what makes a session survive
/// midnight, and it puts dawn flats and end-of-night darks in the same session
/// as the lights they belong to.
pub fn night_of(observed: DateTime<Utc>, timezone: &str) -> String {
    let tz: Tz = timezone.parse().unwrap_or(chrono_tz::UTC);
    let local = observed.with_timezone(&tz) - Duration::hours(12);
    format!(
        "{:04}-{:02}-{:02}",
        local.year(),
        local.month(),
        local.day()
    )
}

/// Find the site whose coordinates are within ~1 km of the frame's, else the
/// default site.
pub async fn resolve_site(db: &Db, lat: Option<f64>, lon: Option<f64>) -> Result<i64> {
    if let (Some(lat), Some(lon)) = (lat, lon) {
        let rows = sqlx::query(
            "SELECT id, latitude_deg, longitude_deg FROM sites
             WHERE latitude_deg IS NOT NULL AND longitude_deg IS NOT NULL",
        )
        .fetch_all(&db.read)
        .await?;
        for r in rows {
            let slat: f64 = r.get(1);
            let slon: f64 = r.get(2);
            // ~0.01 degrees of latitude is about 1.1 km; close enough that two
            // matches would mean the user really did set up two sites in one
            // field, which they can disambiguate by hand.
            if (slat - lat).abs() < 0.01 && (slon - lon).abs() < 0.01 {
                return Ok(r.get(0));
            }
        }
    }
    let default_id: i64 = db.setting("default_site_id", 1i64).await;
    Ok(default_id)
}

/// Get or create the *automatic* session for a night at a site, and widen its
/// time bounds.
///
/// Only used when the import was not aimed at a session explicitly. The upsert
/// key is `auto_key`, not `(night_of, site_id)`: sessions you create by hand
/// leave `auto_key` NULL and are therefore invisible to this, so an unattended
/// scan can never swallow its frames into a run you were curating.
pub async fn get_or_create_session(
    db: &Db,
    night_of: &str,
    site_id: i64,
    observed_at: &str,
) -> Result<i64> {
    let row = sqlx::query(
        "INSERT INTO sessions (night_of, site_id, auto_key, started_at, ended_at)
         VALUES (?, ?, ? || '|' || ?, ?, ?)
         ON CONFLICT(auto_key) WHERE auto_key IS NOT NULL DO UPDATE SET
             started_at = MIN(COALESCE(sessions.started_at, excluded.started_at), excluded.started_at),
             ended_at   = MAX(COALESCE(sessions.ended_at,   excluded.ended_at),   excluded.ended_at)
         RETURNING id",
    )
    .bind(night_of)
    .bind(site_id)
    .bind(night_of)
    .bind(site_id)
    .bind(observed_at)
    .bind(observed_at)
    .fetch_one(&db.write)
    .await
    .context("creating session")?;
    Ok(row.get(0))
}

/// Widen a session's observed time bounds to include another frame.
///
/// The bounds are what a session reports as its date range, and they have to
/// hold whether the session was resolved automatically or handed to us by the
/// user, so this is factored out of [`get_or_create_session`] rather than
/// duplicated at the call site that already knows its session id.
pub async fn touch_session(db: &Db, session_id: i64, observed_at: &str) -> Result<()> {
    sqlx::query(
        "UPDATE sessions SET
             started_at = MIN(COALESCE(started_at, ?), ?),
             ended_at   = MAX(COALESCE(ended_at,   ?), ?)
         WHERE id = ?",
    )
    .bind(observed_at)
    .bind(observed_at)
    .bind(observed_at)
    .bind(observed_at)
    .bind(session_id)
    .execute(&db.write)
    .await
    .context("widening session bounds")?;
    Ok(())
}

/// Site timezone, for the `night_of` computation.
pub async fn site_timezone(pool: &SqlitePool, site_id: i64) -> String {
    sqlx::query("SELECT timezone FROM sites WHERE id = ?")
        .bind(site_id)
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .and_then(|r| r.try_get::<Option<String>, _>(0).ok().flatten())
        .unwrap_or_else(|| "UTC".to_string())
}

// ── Cameras ──────────────────────────────────────────────────────────────────

/// Model strings that indicate an actively cooled sensor.
///
/// Only used as an initial guess; the row is created unconfirmed either way,
/// because getting this wrong changes whether darks may be reused across nights.
fn guess_cooled(model: &str, has_set_temp: bool) -> bool {
    if has_set_temp {
        return true;
    }
    let m = model.to_ascii_uppercase();
    m.contains("PRO") || m.contains("COOL") || m.contains("MC-C") || m.contains("MM-C")
}

/// ZWO sensors known for amp glow, which ages differently from plain dark current.
fn guess_amp_glow(model: &str) -> bool {
    let m = model.to_ascii_uppercase();
    ["ASI1600", "ASI294", "ASI183", "ASI071"]
        .iter()
        .any(|s| m.contains(s))
}

/// Look up or create the camera named by `INSTRUME`.
pub async fn get_or_create_camera(db: &Db, meta: &FrameMeta) -> Result<i64> {
    let name = meta
        .instrument_text
        .clone()
        .unwrap_or_else(|| "Unknown camera".to_string());
    let alias = normalize_key(&name);

    if let Some(row) = sqlx::query("SELECT camera_id FROM camera_aliases WHERE alias = ?")
        .bind(&alias)
        .fetch_optional(&db.read)
        .await?
    {
        return Ok(row.get(0));
    }

    let is_cooled = guess_cooled(&name, meta.set_temp_c.is_some());
    let is_color = meta.bayer_pattern.is_some();

    let row = sqlx::query(
        "INSERT INTO cameras
            (name, model, pixel_size_um_x, pixel_size_um_y, sensor_width_px, sensor_height_px,
             is_color, bayer_pattern, is_cooled, has_amp_glow, is_confirmed)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 0)
         ON CONFLICT(name) DO UPDATE SET name = name
         RETURNING id",
    )
    .bind(&name)
    .bind(&name)
    .bind(meta.pixel_size_um)
    .bind(meta.pixel_size_um)
    .bind(meta.width_px.map(|v| v as i64))
    .bind(meta.height_px.map(|v| v as i64))
    .bind(is_color as i64)
    .bind(meta.bayer_pattern.map(|b| b.as_str()))
    .bind(is_cooled as i64)
    .bind(guess_amp_glow(&name) as i64)
    .fetch_one(&db.write)
    .await
    .context("creating camera")?;
    let id: i64 = row.get(0);

    sqlx::query("INSERT OR IGNORE INTO camera_aliases (alias, camera_id) VALUES (?, ?)")
        .bind(&alias)
        .bind(id)
        .execute(&db.write)
        .await?;
    tracing::info!(camera = %name, id, "new camera");
    Ok(id)
}

/// Camera facts the matcher and the path builder need.
#[derive(Debug, Clone)]
pub struct CameraInfo {
    pub id: i64,
    pub name: String,
    pub is_cooled: bool,
    pub has_amp_glow: bool,
    pub dark_max_age_days: Option<f64>,
    pub full_well_adu: Option<f64>,
    pub sensor_width_px: Option<i64>,
    pub sensor_height_px: Option<i64>,
    pub pixel_size_um: Option<f64>,
}

pub async fn camera_info(pool: &SqlitePool, id: i64) -> Result<CameraInfo> {
    let r = sqlx::query(
        "SELECT id, name, is_cooled, has_amp_glow, dark_max_age_days, full_well_adu,
                sensor_width_px, sensor_height_px, pixel_size_um_x
         FROM cameras WHERE id = ?",
    )
    .bind(id)
    .fetch_one(pool)
    .await?;
    Ok(CameraInfo {
        id: r.get(0),
        name: r.get(1),
        is_cooled: r.get::<i64, _>(2) == 1,
        has_amp_glow: r.get::<i64, _>(3) == 1,
        dark_max_age_days: r.get::<Option<i64>, _>(4).map(|v| v as f64),
        full_well_adu: r.get(5),
        sensor_width_px: r.get(6),
        sensor_height_px: r.get(7),
        pixel_size_um: r.get(8),
    })
}

// ── Filters ──────────────────────────────────────────────────────────────────

/// Map a header filter string onto a canonical filter kind.
///
/// Capture software writes `Ha`, `H-alpha`, `Ha 7nm`, `Halpha` and `H_Alpha`
/// for the same physical filter, and a mono workflow keyed on the raw string
/// would end up with four separate filters and no flat matching between them.
pub fn canonical_filter(raw: &str) -> (String, &'static str) {
    let n = normalize_key(raw);
    let kind = if n.starts_with("HALPHA") || n.starts_with("HA") || n == "H" {
        "Ha"
    } else if n.starts_with("OIII") || n.starts_with("O3") || n.starts_with("OXYGEN") {
        "OIII"
    } else if n.starts_with("SII") || n.starts_with("S2") || n.starts_with("SULF") {
        "SII"
    } else if n.starts_with("HBETA") || n.starts_with("HB") {
        "Hb"
    } else if n.starts_with("LUM") || n == "L" {
        "L"
    } else if n.starts_with("RED") || n == "R" {
        "R"
    } else if n.starts_with("GREEN") || n == "G" {
        "G"
    } else if n.starts_with("BLUE") || n == "B" {
        "B"
    } else if n.contains("UVIR") || n.contains("IRCUT") || n.contains("LPS") {
        "UVIR"
    } else if n.contains("DUAL") || n.contains("HOO") || n.contains("LEXTREME") {
        "Dual"
    } else if n.contains("TRI") {
        "Tri"
    } else if n.contains("CLEAR") {
        "Clear"
    } else {
        "Other"
    };

    // Kind-based filters collapse to one canonical row; anything unrecognised
    // keeps its own identity so a user's odd filter is not merged with another.
    let norm = if kind == "Other" {
        n
    } else {
        normalize_key(kind)
    };
    (norm, kind)
}

/// The sentinel filter row id, used for one-shot-colour and filterless rigs.
///
/// Never NULL: the flat matcher joins on filter equality and `NULL = NULL` is
/// NULL in SQL, so a nullable filter would silently drop every OSC flat match.
pub const FILTER_NONE_ID: i64 = 1;

pub async fn get_or_create_filter(db: &Db, raw: Option<&str>) -> Result<i64> {
    let Some(raw) = raw else {
        return Ok(FILTER_NONE_ID);
    };
    let (norm, kind) = canonical_filter(raw);
    if norm == "NONE" {
        return Ok(FILTER_NONE_ID);
    }

    if let Some(row) = sqlx::query("SELECT filter_id FROM filter_aliases WHERE alias = ?")
        .bind(normalize_key(raw))
        .fetch_optional(&db.read)
        .await?
    {
        return Ok(row.get(0));
    }

    let row = sqlx::query(
        "INSERT INTO filters (name, norm_name, kind) VALUES (?, ?, ?)
         ON CONFLICT(norm_name) DO UPDATE SET name = name
         RETURNING id",
    )
    .bind(raw)
    .bind(&norm)
    .bind(kind)
    .fetch_one(&db.write)
    .await
    .context("creating filter")?;
    let id: i64 = row.get(0);

    // Remember the exact header spelling so the next frame short-circuits here.
    sqlx::query("INSERT OR IGNORE INTO filter_aliases (alias, filter_id) VALUES (?, ?)")
        .bind(normalize_key(raw))
        .bind(id)
        .execute(&db.write)
        .await?;
    tracing::info!(filter = raw, kind, id, "new filter");
    Ok(id)
}

// ── Optical trains ───────────────────────────────────────────────────────────

pub async fn get_or_create_telescope(db: &Db, meta: &FrameMeta) -> Result<i64> {
    let name = meta
        .telescope_text
        .clone()
        .unwrap_or_else(|| "Unknown telescope".to_string());
    let row = sqlx::query(
        "INSERT INTO telescopes (name, focal_length_mm) VALUES (?, ?)
         ON CONFLICT(name) DO UPDATE SET
             focal_length_mm = COALESCE(telescopes.focal_length_mm, excluded.focal_length_mm)
         RETURNING id",
    )
    .bind(&name)
    .bind(meta.focal_length_mm)
    .fetch_one(&db.write)
    .await
    .context("creating telescope")?;
    Ok(row.get(0))
}

/// Get or create the optical train for a frame.
///
/// Created unconfirmed, always. The train is the key flats attach to, and a
/// spuriously duplicated train orphans every flat shot through the original —
/// which the user will only notice as "why does nothing match?" weeks later.
/// Hence the UI needs both a confirmation step and a merge action.
pub async fn get_or_create_train(
    db: &Db,
    telescope_id: i64,
    camera_id: i64,
    effective_focal_length_mm: Option<f64>,
) -> Result<i64> {
    let signature = format!("T{telescope_id}|C{camera_id}");

    if let Some(row) = sqlx::query("SELECT id FROM optical_trains WHERE signature = ?")
        .bind(&signature)
        .fetch_optional(&db.read)
        .await?
    {
        return Ok(row.get(0));
    }

    let scope_name: String = sqlx::query("SELECT name FROM telescopes WHERE id = ?")
        .bind(telescope_id)
        .fetch_one(&db.read)
        .await?
        .get(0);
    let cam_name: String = sqlx::query("SELECT name FROM cameras WHERE id = ?")
        .bind(camera_id)
        .fetch_one(&db.read)
        .await?
        .get(0);
    let name = format!("{scope_name} + {cam_name}");

    let row = sqlx::query(
        "INSERT INTO optical_trains
            (name, telescope_id, camera_id, effective_focal_length_mm, signature, is_confirmed)
         VALUES (?, ?, ?, ?, ?, 0)
         ON CONFLICT(signature) DO UPDATE SET name = name
         RETURNING id",
    )
    .bind(&name)
    .bind(telescope_id)
    .bind(camera_id)
    .bind(effective_focal_length_mm)
    .bind(&signature)
    .fetch_one(&db.write)
    .await
    .context("creating optical train")?;
    let id: i64 = row.get(0);
    // Unconfirmed, and the key every flat attaches to: worth saying out loud, so
    // a train duplicated by a header change is visible now and not in a month.
    tracing::info!(train = %name, id, "new optical train (unconfirmed)");
    Ok(id)
}

// ── Mosaic panels ────────────────────────────────────────────────────────────

/// A panel identified by number rather than by where the telescope was pointing.
#[derive(Debug, Clone, PartialEq)]
pub struct PanelRef {
    pub index: i64,
    pub label: Option<String>,
}

/// Assign a light to a mosaic panel, creating panel 0 if the target has none.
///
/// New panels are never created automatically *unless* `allow_new_panels` is set.
/// Users reframe targets between sessions all the time — a rotator change, better
/// framing, a different focal length — and that is not a mosaic; auto-splitting
/// would silently turn one target's integration total into two. So by default a
/// frame that falls outside every known panel attaches to the nearest one and is
/// flagged for review.
///
/// `allow_new_panels` is the user answering that question in advance, by ticking
/// "this is a mosaic" on the import form.
pub async fn assign_panel(
    db: &Db,
    target_id: i64,
    ra: Option<f64>,
    dec: Option<f64>,
    fov_deg: Option<f64>,
    allow_new_panels: bool,
    explicit_panel: Option<PanelRef>,
) -> Result<(i64, bool)> {
    let fraction: f64 = db.setting("mosaic_panel_fov_fraction", 0.30).await;
    // A dither is tens of pixels; a mosaic step is at least 0.8 x FOV since
    // panels overlap 10-20%. 0.30 x FOV sits comfortably between the two.
    let tolerance = fov_deg.map(|f| f * fraction).unwrap_or(0.25).max(0.02);

    // A panel number recorded by the capture software is authoritative: it says
    // what the imaging plan actually was, which no amount of coordinate
    // clustering can recover. It also needs no "this is a mosaic" confirmation —
    // an explicit panel number *is* that confirmation.
    if let Some(p) = explicit_panel {
        let id = create_panel(
            db,
            target_id,
            p.index,
            ra,
            dec,
            tolerance,
            p.label.as_deref(),
        )
        .await?;
        return Ok((id, false));
    }

    let panels = sqlx::query(
        "SELECT id, panel_index, ra_j2000_deg, dec_j2000_deg, radius_deg
         FROM mosaic_panels WHERE target_id = ? ORDER BY panel_index",
    )
    .bind(target_id)
    .fetch_all(&db.read)
    .await?;

    if panels.is_empty() {
        let id = create_panel(db, target_id, 0, ra, dec, tolerance, None).await?;
        return Ok((id, false));
    }

    let (Some(ra), Some(dec)) = (ra, dec) else {
        // No usable pointing: fall back to panel 0 and flag it, rather than
        // inventing a panel we cannot place.
        let id: i64 = panels[0].get(0);
        return Ok((id, panels.len() > 1));
    };

    let mut best: Option<(i64, f64)> = None;
    for p in &panels {
        let (pra, pdec) = match (p.get::<Option<f64>, _>(2), p.get::<Option<f64>, _>(3)) {
            (Some(a), Some(b)) => (a, b),
            _ => continue,
        };
        let sep = angle::separation_deg(ra, dec, pra, pdec);
        if best.map(|(_, d)| sep < d).unwrap_or(true) {
            best = Some((p.get(0), sep));
        }
    }

    match best {
        Some((id, sep)) => {
            let radius: f64 = panels
                .iter()
                .find(|p| p.get::<i64, _>(0) == id)
                .and_then(|p| p.get::<Option<f64>, _>(4))
                .unwrap_or(tolerance);
            if sep <= radius.max(tolerance) {
                return Ok((id, false));
            }
            // Outside every known panel.
            if allow_new_panels {
                let next_index = panels
                    .iter()
                    .map(|p| p.get::<i64, _>(1))
                    .max()
                    .unwrap_or(-1)
                    + 1;
                let id = create_panel(
                    db,
                    target_id,
                    next_index,
                    Some(ra),
                    Some(dec),
                    tolerance,
                    None,
                )
                .await?;
                return Ok((id, false));
            }
            // Otherwise attach to the nearest and flag, rather than silently
            // creating a panel the user did not ask for.
            Ok((id, true))
        }
        None => Ok((panels[0].get(0), false)),
    }
}

/// Insert a panel and keep `targets.is_mosaic` in step with the panel count.
async fn create_panel(
    db: &Db,
    target_id: i64,
    panel_index: i64,
    ra: Option<f64>,
    dec: Option<f64>,
    radius_deg: f64,
    label: Option<&str>,
) -> Result<i64> {
    let row = sqlx::query(
        "INSERT INTO mosaic_panels
            (target_id, panel_index, ra_j2000_deg, dec_j2000_deg, radius_deg, is_auto, label)
         VALUES (?, ?, ?, ?, ?, 1, ?)
         ON CONFLICT(target_id, panel_index) DO UPDATE SET
             -- Backfill from whichever frame first carries the information; a
             -- panel created from a name alone has no coordinates yet.
             ra_j2000_deg  = COALESCE(mosaic_panels.ra_j2000_deg,  excluded.ra_j2000_deg),
             dec_j2000_deg = COALESCE(mosaic_panels.dec_j2000_deg, excluded.dec_j2000_deg),
             label         = COALESCE(mosaic_panels.label,         excluded.label)
         RETURNING id",
    )
    .bind(target_id)
    .bind(panel_index)
    .bind(ra)
    .bind(dec)
    .bind(radius_deg)
    .bind(label)
    .fetch_one(&db.write)
    .await
    .context("creating mosaic panel")?;

    // is_mosaic is denormalized from COUNT(panels) > 1 so the library grid can
    // filter on it without a correlated subquery; keep it truthful here.
    sqlx::query(
        "UPDATE targets SET is_mosaic =
            (SELECT COUNT(*) > 1 FROM mosaic_panels WHERE target_id = ?)
         WHERE id = ?",
    )
    .bind(target_id)
    .bind(target_id)
    .execute(&db.write)
    .await?;

    Ok(row.get(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Target names ─────────────────────────────────────────────────────────

    #[test]
    fn messier_spellings_all_canonicalize_together() {
        for raw in ["M31", "M 31", "m31", "M  31", "M-31"] {
            let t = parse_target_name(raw).unwrap();
            assert_eq!(t.norm, "M31", "failed on {raw:?}");
            assert_eq!(t.display, "M 31");
        }
    }

    #[test]
    fn sharpless_spellings_all_canonicalize_together() {
        for raw in ["SH2 240", "Sh2-240", "SH2240", "sh2_240"] {
            let t = parse_target_name(raw).unwrap();
            assert_eq!(t.norm, "SH2240", "failed on {raw:?}");
            assert_eq!(t.display, "Sh2-240");
        }
    }

    #[test]
    fn leading_zeros_in_a_catalogue_number_are_normalized() {
        assert_eq!(parse_target_name("NGC 0224").unwrap().norm, "NGC224");
        assert_eq!(parse_target_name("NGC224").unwrap().norm, "NGC224");
    }

    #[test]
    fn a_filter_baked_into_the_object_name_is_stripped() {
        // 'M31_L' is M31 shot through luminance, not a target called M31_L.
        assert_eq!(parse_target_name("M31_L").unwrap().norm, "M31");
        assert_eq!(parse_target_name("M31-Ha").unwrap().norm, "M31");
        assert_eq!(
            parse_target_name("NGC 7000 - OIII").unwrap().norm,
            "NGC7000"
        );
    }

    #[test]
    fn a_panel_marker_is_split_off_and_its_number_kept() {
        // The number is the whole point: it is what the capture software knew
        // about the imaging plan, and no amount of coordinate clustering can
        // recover it.
        for (raw, panel) in [
            ("M31 Panel 2", 2),
            ("M31-pane1", 1),
            ("M31 tile 03", 3),
            ("M31 mosaic 4", 4),
            ("M31 Panel #5", 5),
        ] {
            let t = parse_target_name(raw).unwrap();
            assert_eq!(t.norm, "M31", "failed on {raw:?}");
            assert_eq!(t.panel, Some(panel), "failed on {raw:?}");
        }
        assert_eq!(
            parse_target_name("M31 Panel 2")
                .unwrap()
                .panel_label
                .as_deref(),
            Some("Panel 2")
        );
    }

    #[test]
    fn the_kstars_mosaic_naming_is_understood() {
        // The KStars mosaic tool names its scheduler jobs '<target>-<n>', which
        // becomes OBJECT. Read naively this produced a target called 'M 311'.
        for (raw, norm, panel) in [
            ("M 31-1", "M31", 1),
            ("M 31-2", "M31", 2),
            ("M31-3", "M31", 3),
            ("NGC 7000-3", "NGC7000", 3),
            ("IC 434-12", "IC434", 12),
        ] {
            let t = parse_target_name(raw).unwrap();
            assert_eq!(t.norm, norm, "failed on {raw:?}");
            assert_eq!(t.panel, Some(panel), "failed on {raw:?}");
        }
    }

    #[test]
    fn a_hyphen_that_belongs_to_the_catalogue_name_is_not_a_panel() {
        // The counterpart to the test above, and the reason panel splitting is
        // gated on the head already being a complete designation: Sh2-240 is a
        // catalogue number, not panel 240 of SH2.
        let t = parse_target_name("Sh2-240").unwrap();
        assert_eq!(t.norm, "SH2240");
        assert_eq!(t.panel, None);

        let t = parse_target_name("LDN-1622").unwrap();
        assert_eq!(t.norm, "LDN1622");
        assert_eq!(t.panel, None);

        // A non-catalogue name keeps its suffix too, rather than guessing.
        let t = parse_target_name("Heart Nebula-2").unwrap();
        assert_eq!(t.panel, None);
    }

    #[test]
    fn a_plain_target_has_no_panel() {
        assert_eq!(parse_target_name("M 31").unwrap().panel, None);
        assert_eq!(parse_target_name("Andromeda Galaxy").unwrap().panel, None);
        assert_eq!(parse_target_name("M31_L").unwrap().panel, None);
    }

    #[test]
    fn a_name_that_merely_contains_pane_is_left_alone() {
        // The classic false positive: 'Pelican' contains no digits after 'pane',
        // so nothing may be stripped.
        let t = parse_target_name("Pelican Nebula").unwrap();
        assert_eq!(t.display, "Pelican Nebula");
        assert_eq!(t.norm, "PELICANNEBULA");
    }

    #[test]
    fn a_single_word_ending_in_a_filter_letter_is_not_truncated() {
        // 'Bubble' must not become 'Bubb'; there is no separator before a
        // filter-looking token.
        assert_eq!(parse_target_name("Bubble").unwrap().norm, "BUBBLE");
        assert_eq!(parse_target_name("Cave Nebula").unwrap().norm, "CAVENEBULA");
    }

    #[test]
    fn non_catalogue_names_keep_their_display_form() {
        let t = parse_target_name("Andromeda Galaxy").unwrap();
        assert_eq!(t.display, "Andromeda Galaxy");
        assert_eq!(t.norm, "ANDROMEDAGALAXY");
        assert_eq!(t.catalog, None);
    }

    #[test]
    fn empty_and_whitespace_object_strings_produce_nothing() {
        assert!(parse_target_name("").is_none());
        assert!(parse_target_name("   ").is_none());
        assert!(parse_target_name("___").is_none());
    }

    // ── Filters ──────────────────────────────────────────────────────────────

    #[test]
    fn hydrogen_alpha_spellings_collapse_to_one_filter() {
        for raw in ["Ha", "H-alpha", "Ha 7nm", "Halpha", "H_Alpha", "HA3NM"] {
            let (norm, kind) = canonical_filter(raw);
            assert_eq!((norm.as_str(), kind), ("HA", "Ha"), "failed on {raw:?}");
        }
    }

    #[test]
    fn broadband_spellings_collapse_too() {
        assert_eq!(canonical_filter("Luminance").1, "L");
        assert_eq!(canonical_filter("L").1, "L");
        assert_eq!(canonical_filter("Red").1, "R");
        assert_eq!(canonical_filter("B").1, "B");
        assert_eq!(canonical_filter("SII").1, "SII");
        assert_eq!(canonical_filter("S2").1, "SII");
        assert_eq!(canonical_filter("O3").1, "OIII");
    }

    #[test]
    fn an_unrecognised_filter_keeps_its_own_identity() {
        // Merging an unknown filter into a bucket would let its flats be used
        // for a different filter entirely.
        let (norm, kind) = canonical_filter("Astronomik ProPlanet 742");
        assert_eq!(kind, "Other");
        assert_eq!(norm, "ASTRONOMIKPROPLANET742");
    }

    // ── night_of ─────────────────────────────────────────────────────────────

    #[test]
    fn a_night_that_crosses_midnight_stays_one_session() {
        let evening: DateTime<Utc> = "2026-07-25T21:00:00Z".parse().unwrap();
        let after_midnight: DateTime<Utc> = "2026-07-26T02:00:00Z".parse().unwrap();
        assert_eq!(night_of(evening, "UTC"), "2026-07-25");
        assert_eq!(night_of(after_midnight, "UTC"), "2026-07-25");
    }

    #[test]
    fn dawn_flats_land_in_the_same_session_as_the_night_before() {
        let dawn: DateTime<Utc> = "2026-07-26T05:30:00Z".parse().unwrap();
        assert_eq!(night_of(dawn, "UTC"), "2026-07-25");
    }

    #[test]
    fn the_noon_boundary_starts_a_new_night() {
        let before_noon: DateTime<Utc> = "2026-07-26T11:59:00Z".parse().unwrap();
        let after_noon: DateTime<Utc> = "2026-07-26T12:01:00Z".parse().unwrap();
        assert_eq!(night_of(before_noon, "UTC"), "2026-07-25");
        assert_eq!(night_of(after_noon, "UTC"), "2026-07-26");
    }

    #[test]
    fn night_of_respects_the_site_timezone() {
        // 2026-07-26T00:30Z is 02:30 local in Paris (CEST), still night of the 25th.
        let t: DateTime<Utc> = "2026-07-26T00:30:00Z".parse().unwrap();
        assert_eq!(night_of(t, "Europe/Paris"), "2026-07-25");
        // 22:30Z is 00:30 local on the 27th, which is still night of the 26th.
        let t: DateTime<Utc> = "2026-07-26T22:30:00Z".parse().unwrap();
        assert_eq!(night_of(t, "Europe/Paris"), "2026-07-26");
    }

    #[test]
    fn an_unknown_timezone_falls_back_to_utc_rather_than_panicking() {
        let t: DateTime<Utc> = "2026-07-25T21:00:00Z".parse().unwrap();
        assert_eq!(night_of(t, "Not/AZone"), "2026-07-25");
    }

    // ── Cooling and amp-glow guesses ─────────────────────────────────────────

    #[test]
    fn cooling_is_inferred_from_a_setpoint_before_the_model_name() {
        assert!(guess_cooled("ASI533MC", true));
        assert!(guess_cooled("ZWO ASI2600MM Pro", false));
        assert!(!guess_cooled("ASI178MM", false));
    }

    #[test]
    fn amp_glow_prone_sensors_are_flagged() {
        assert!(guess_amp_glow("ZWO ASI1600MM Pro"));
        assert!(guess_amp_glow("ASI294MC Pro"));
        assert!(!guess_amp_glow("ZWO ASI2600MM Pro"));
    }

    #[test]
    fn normalize_key_strips_punctuation_and_accents() {
        assert_eq!(normalize_key("Sh2-240"), "SH2240");
        assert_eq!(normalize_key("Andromède"), "ANDROMEDE");
        assert_eq!(normalize_key("  M 31 "), "M31");
    }

    // ── Database-backed resolution ───────────────────────────────────────────

    #[tokio::test]
    async fn a_target_is_created_once_and_found_again_by_alias_spelling() {
        let db = Db::open_in_memory().await.unwrap();
        let name = parse_target_name("M 31").unwrap();
        let a = get_or_create_target(&db, &name, Some(10.68), Some(41.27))
            .await
            .unwrap();

        let same = parse_target_name("m31").unwrap();
        let b = get_or_create_target(&db, &same, None, None).await.unwrap();
        assert_eq!(a, b, "different spellings must not create two targets");
    }

    #[tokio::test]
    async fn a_target_created_without_coordinates_gets_them_backfilled() {
        let db = Db::open_in_memory().await.unwrap();
        let name = parse_target_name("NGC 7000").unwrap();
        let id = get_or_create_target(&db, &name, None, None).await.unwrap();
        get_or_create_target(&db, &name, Some(314.7), Some(44.3))
            .await
            .unwrap();

        let ra: Option<f64> = sqlx::query("SELECT ra_j2000_deg FROM targets WHERE id = ?")
            .bind(id)
            .fetch_one(&db.read)
            .await
            .unwrap()
            .get(0);
        assert_eq!(ra, Some(314.7));
    }

    #[tokio::test]
    async fn cone_matching_finds_a_unique_nearby_target() {
        let db = Db::open_in_memory().await.unwrap();
        let name = parse_target_name("M 31").unwrap();
        let id = get_or_create_target(&db, &name, Some(10.6847), Some(41.269))
            .await
            .unwrap();

        let found = find_target_by_position(&db.read, 10.70, 41.28, 0.5)
            .await
            .unwrap();
        assert_eq!(found, Some(id));

        // Too far away.
        let miss = find_target_by_position(&db.read, 200.0, -20.0, 0.5)
            .await
            .unwrap();
        assert_eq!(miss, None);
    }

    #[tokio::test]
    async fn cone_matching_refuses_to_choose_between_two_candidates() {
        let db = Db::open_in_memory().await.unwrap();
        get_or_create_target(
            &db,
            &parse_target_name("NGC 1").unwrap(),
            Some(10.0),
            Some(41.0),
        )
        .await
        .unwrap();
        get_or_create_target(
            &db,
            &parse_target_name("NGC 2").unwrap(),
            Some(10.05),
            Some(41.0),
        )
        .await
        .unwrap();

        let found = find_target_by_position(&db.read, 10.02, 41.0, 0.5)
            .await
            .unwrap();
        assert_eq!(found, None, "an ambiguous cone must not pick one at random");
    }

    #[tokio::test]
    async fn a_session_is_shared_by_every_frame_of_the_same_night_and_tracks_its_bounds() {
        let db = Db::open_in_memory().await.unwrap();
        let a = get_or_create_session(&db, "2026-07-25", 1, "2026-07-25T22:00:00.000Z")
            .await
            .unwrap();
        let b = get_or_create_session(&db, "2026-07-25", 1, "2026-07-26T03:00:00.000Z")
            .await
            .unwrap();
        assert_eq!(a, b);

        let row = sqlx::query("SELECT started_at, ended_at FROM sessions WHERE id = ?")
            .bind(a)
            .fetch_one(&db.read)
            .await
            .unwrap();
        assert_eq!(row.get::<String, _>(0), "2026-07-25T22:00:00.000Z");
        assert_eq!(row.get::<String, _>(1), "2026-07-26T03:00:00.000Z");
    }

    #[tokio::test]
    async fn a_filterless_frame_gets_the_sentinel_filter_not_null() {
        // The flat matcher joins on filter equality, and NULL never equals NULL.
        let db = Db::open_in_memory().await.unwrap();
        assert_eq!(
            get_or_create_filter(&db, None).await.unwrap(),
            FILTER_NONE_ID
        );
        assert_eq!(
            get_or_create_filter(&db, Some("None")).await.unwrap(),
            FILTER_NONE_ID
        );
    }

    #[tokio::test]
    async fn filter_spellings_resolve_to_one_row() {
        let db = Db::open_in_memory().await.unwrap();
        let a = get_or_create_filter(&db, Some("Ha")).await.unwrap();
        let b = get_or_create_filter(&db, Some("H-alpha")).await.unwrap();
        let c = get_or_create_filter(&db, Some("Ha 3nm")).await.unwrap();
        assert_eq!(a, b);
        assert_eq!(a, c);

        let oiii = get_or_create_filter(&db, Some("OIII")).await.unwrap();
        assert_ne!(a, oiii);
    }

    #[tokio::test]
    async fn a_new_camera_is_created_unconfirmed_so_cooling_gets_reviewed() {
        let db = Db::open_in_memory().await.unwrap();
        let mut meta = FrameMeta {
            instrument_text: Some("ZWO ASI2600MM Pro".into()),
            set_temp_c: Some(-10.0),
            ..Default::default()
        };
        let id = get_or_create_camera(&db, &meta).await.unwrap();

        let row = sqlx::query("SELECT is_cooled, is_confirmed FROM cameras WHERE id = ?")
            .bind(id)
            .fetch_one(&db.read)
            .await
            .unwrap();
        assert_eq!(row.get::<i64, _>(0), 1);
        assert_eq!(
            row.get::<i64, _>(1),
            0,
            "is_cooled changes dark reuse, so it must never be silently trusted"
        );

        // Same camera again: no duplicate row.
        meta.set_temp_c = None;
        assert_eq!(get_or_create_camera(&db, &meta).await.unwrap(), id);
    }

    #[tokio::test]
    async fn a_train_is_created_unconfirmed_and_reused() {
        let db = Db::open_in_memory().await.unwrap();
        let meta = FrameMeta {
            instrument_text: Some("ASI2600MM".into()),
            telescope_text: Some("Esprit 100".into()),
            focal_length_mm: Some(550.0),
            ..Default::default()
        };
        let cam = get_or_create_camera(&db, &meta).await.unwrap();
        let scope = get_or_create_telescope(&db, &meta).await.unwrap();
        let a = get_or_create_train(&db, scope, cam, Some(550.0))
            .await
            .unwrap();
        let b = get_or_create_train(&db, scope, cam, Some(550.0))
            .await
            .unwrap();
        assert_eq!(a, b);

        let row = sqlx::query("SELECT name, is_confirmed FROM optical_trains WHERE id = ?")
            .bind(a)
            .fetch_one(&db.read)
            .await
            .unwrap();
        assert_eq!(row.get::<String, _>(0), "Esprit 100 + ASI2600MM");
        assert_eq!(row.get::<i64, _>(1), 0);
    }

    #[tokio::test]
    async fn a_simple_target_gets_exactly_one_panel() {
        let db = Db::open_in_memory().await.unwrap();
        let t = get_or_create_target(
            &db,
            &parse_target_name("M 31").unwrap(),
            Some(10.68),
            Some(41.27),
        )
        .await
        .unwrap();

        let (p1, flag1) = assign_panel(&db, t, Some(10.68), Some(41.27), Some(1.0), false, None)
            .await
            .unwrap();
        // A dither of a few arcseconds must land on the same panel.
        let (p2, flag2) =
            assign_panel(&db, t, Some(10.6805), Some(41.2703), Some(1.0), false, None)
                .await
                .unwrap();
        assert_eq!(p1, p2);
        assert!(!flag1 && !flag2);

        let (count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM mosaic_panels WHERE target_id = ?")
                .bind(t)
                .fetch_one(&db.read)
                .await
                .unwrap();
        assert_eq!(count, 1);
    }

    #[tokio::test]
    async fn a_far_off_pointing_is_flagged_rather_than_silently_making_a_new_panel() {
        // Reframing between sessions is common and is not a mosaic. The frame
        // attaches to the nearest panel and asks the user.
        let db = Db::open_in_memory().await.unwrap();
        let t = get_or_create_target(
            &db,
            &parse_target_name("M 31").unwrap(),
            Some(10.68),
            Some(41.27),
        )
        .await
        .unwrap();
        assign_panel(&db, t, Some(10.68), Some(41.27), Some(1.0), false, None)
            .await
            .unwrap();

        let (_, needs_review) =
            assign_panel(&db, t, Some(11.68), Some(41.27), Some(1.0), false, None)
                .await
                .unwrap();
        assert!(needs_review);

        let (count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM mosaic_panels WHERE target_id = ?")
                .bind(t)
                .fetch_one(&db.read)
                .await
                .unwrap();
        assert_eq!(count, 1, "no panel may be invented automatically");
    }

    #[tokio::test]
    async fn an_explicit_panel_number_is_authoritative_over_coordinates() {
        // Two frames at the *same* pointing but with different panel numbers.
        // Clustering would merge them; the recorded number must not be ignored.
        let db = Db::open_in_memory().await.unwrap();
        let t = get_or_create_target(
            &db,
            &parse_target_name("M 31").unwrap(),
            Some(10.68),
            Some(41.27),
        )
        .await
        .unwrap();

        let p1 = assign_panel(
            &db,
            t,
            Some(10.68),
            Some(41.27),
            Some(1.0),
            false,
            Some(PanelRef {
                index: 1,
                label: Some("Panel 1".into()),
            }),
        )
        .await
        .unwrap();
        let p2 = assign_panel(
            &db,
            t,
            Some(10.68),
            Some(41.27),
            Some(1.0),
            false,
            Some(PanelRef {
                index: 2,
                label: Some("Panel 2".into()),
            }),
        )
        .await
        .unwrap();

        assert_ne!(p1.0, p2.0);
        assert!(!p1.1 && !p2.1, "an explicit number needs no review");

        // And it does not require the mosaic flag: a panel number *is* the
        // declaration that this is a mosaic.
        let (count,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM mosaic_panels WHERE target_id = ?")
                .bind(t)
                .fetch_one(&db.read)
                .await
                .unwrap();
        assert_eq!(count, 2);

        let (is_mosaic,): (i64,) = sqlx::query_as("SELECT is_mosaic FROM targets WHERE id = ?")
            .bind(t)
            .fetch_one(&db.read)
            .await
            .unwrap();
        assert_eq!(is_mosaic, 1);
    }

    #[tokio::test]
    async fn repeating_a_panel_number_reuses_the_same_panel() {
        let db = Db::open_in_memory().await.unwrap();
        let t = get_or_create_target(&db, &parse_target_name("M 31").unwrap(), None, None)
            .await
            .unwrap();
        let r = || {
            Some(PanelRef {
                index: 3,
                label: Some("Panel 3".into()),
            })
        };
        let a = assign_panel(&db, t, None, None, None, false, r())
            .await
            .unwrap();
        // A later frame carries coordinates the first one lacked; they should be
        // backfilled onto the existing panel rather than lost.
        let b = assign_panel(&db, t, Some(10.68), Some(41.27), None, false, r())
            .await
            .unwrap();
        assert_eq!(a.0, b.0);

        let (ra,): (Option<f64>,) =
            sqlx::query_as("SELECT ra_j2000_deg FROM mosaic_panels WHERE id = ?")
                .bind(a.0)
                .fetch_one(&db.read)
                .await
                .unwrap();
        assert_eq!(ra, Some(10.68));
    }

    #[tokio::test]
    async fn a_frame_without_pointing_falls_back_to_the_first_panel() {
        let db = Db::open_in_memory().await.unwrap();
        let t = get_or_create_target(&db, &parse_target_name("M 31").unwrap(), None, None)
            .await
            .unwrap();
        let (p1, _) = assign_panel(&db, t, None, None, None, false, None)
            .await
            .unwrap();
        let (p2, _) = assign_panel(&db, t, None, None, None, false, None)
            .await
            .unwrap();
        assert_eq!(p1, p2);
    }

    #[tokio::test]
    async fn site_resolution_matches_nearby_coordinates_and_falls_back_otherwise() {
        let db = Db::open_in_memory().await.unwrap();
        sqlx::query(
            "INSERT INTO sites (name, latitude_deg, longitude_deg, timezone)
             VALUES ('Backyard', 45.75, 4.85, 'Europe/Paris')",
        )
        .execute(&db.write)
        .await
        .unwrap();

        let id = resolve_site(&db, Some(45.7503), Some(4.8501))
            .await
            .unwrap();
        assert_eq!(site_timezone(&db.read, id).await, "Europe/Paris");

        // Somewhere else entirely falls back to the sentinel site.
        let other = resolve_site(&db, Some(-33.0), Some(151.0)).await.unwrap();
        assert_eq!(other, 1);
        // No coordinates at all also falls back.
        assert_eq!(resolve_site(&db, None, None).await.unwrap(), 1);
    }
}
