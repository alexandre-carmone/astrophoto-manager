//! Guessing what a frame is a picture of, and letting the user say yes.
//!
//! The rule this module exists to enforce: **recognising a field by position is
//! good enough to offer and not good enough to assert.** A plate solve tells you
//! where the telescope pointed with certainty; it does not tell you which of the
//! objects in that field you cared about, and it cannot tell a reframing apart
//! from a different object entirely. So nothing here ever writes
//! `frames.target_id` on its own — it writes a suggestion, and `accept` turns a
//! suggestion into a classification only when a human says so.
//!
//! Suggestions are presented grouped by *field*, not by session. A session is
//! open: one night routinely holds three objects, and "accept" has to mean
//! "these forty-two frames are M 31", not "everything tonight is M 31".

use anyhow::{Context, Result};
use astro_core::model::angle;
use serde::{Deserialize, Serialize};
use sqlx::Row;

use crate::catalog::{self, Candidate, CatalogEntry, FieldGeometry};
use crate::db::Db;
use crate::{AppState, api, matcher, resolve};

/// How many runners-up to keep for the rename dropdown. Past a handful the list
/// stops being a shortlist and starts being the catalogue.
const MAX_ALTERNATIVES: usize = 6;

// ── Types ────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Guess {
    pub catalog_id: Option<i64>,
    pub target_id: Option<i64>,
    /// `"catalog"` — an object from the bundled catalogue.
    /// `"target"`  — something you are already imaging, which is a better answer
    ///               because accepting it needs no new row at all.
    pub source: &'static str,
    pub separation_deg: Option<f64>,
    pub score: f64,
    pub alternatives: Vec<Candidate>,
}

/// One object's worth of frames, ready to accept or rename in a single action.
#[derive(Debug, Clone, Serialize)]
pub struct FieldGroup {
    /// Stable within a response; the UI uses it as a list key.
    pub key: String,
    /// `"catalog"` | `"target"` | `"unidentified"`
    pub kind: &'static str,
    pub catalog_id: Option<i64>,
    pub target_id: Option<i64>,
    pub designation: Option<String>,
    pub common_name: Option<String>,
    pub object_type: Option<String>,
    pub ra_j2000_deg: Option<f64>,
    pub dec_j2000_deg: Option<f64>,
    pub frame_count: i64,
    pub total_exposure_s: f64,
    pub score: f64,
    pub mean_separation_deg: Option<f64>,
    pub alternatives: Vec<Candidate>,
    pub frame_ids: Vec<i64>,
    /// Content hash of one member, so the card can show a thumbnail.
    pub sample_hash: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AcceptRequest {
    pub frame_ids: Vec<i64>,
    pub catalog_id: Option<i64>,
    pub target_id: Option<i64>,
    /// Overrides the display name. Always honoured — the catalogue proposes a
    /// designation, it does not get to insist on one.
    pub name: Option<String>,
    /// "These frames are a mosaic", passed through to panel assignment.
    #[serde(default)]
    pub mosaic: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct AcceptOutcome {
    pub accepted: u64,
    pub target_id: i64,
    pub target_name: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Scope {
    All,
    Session(i64),
    Frames,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct BackfillReport {
    pub examined: i64,
    pub suggested: i64,
}

// ── The pure core ────────────────────────────────────────────────────────────

/// Pick the single best answer for a field, or none if nothing is convincing.
///
/// Targets outrank the catalogue. An object you are already imaging, sitting
/// where this frame points, is very likely the same run continued; and even when
/// it is not, accepting it costs nothing and renaming it is one click. A
/// catalogue hit, by contrast, always creates a row.
pub fn best_guess(
    field: &FieldGeometry,
    known_targets: &[(i64, f64, f64)],
    entries: &[CatalogEntry],
    min_score: f64,
) -> Option<Guess> {
    let short = field.short_side_deg();
    if !(short > 0.0) {
        return None;
    }

    let candidates = catalog::score_candidates(field, entries);
    let alternatives: Vec<Candidate> = candidates.iter().take(MAX_ALTERNATIVES).cloned().collect();

    // A known target is scored on centrality alone: the user has already told us
    // this object is worth imaging, so prominence is a given and its angular
    // size is not something we know or need.
    let best_target = known_targets
        .iter()
        .map(|&(id, ra, dec)| {
            let sep = angle::separation_deg(field.ra_deg, field.dec_deg, ra, dec);
            (id, sep)
        })
        .filter(|&(_, sep)| sep <= 0.5 * short)
        .min_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));

    if let Some((id, sep)) = best_target {
        let score = 0.3 + 0.7 * (1.0 - sep / (0.5 * short)).clamp(0.0, 1.0);
        if score >= min_score {
            return Some(Guess {
                catalog_id: None,
                target_id: Some(id),
                source: "target",
                separation_deg: Some(sep),
                score,
                alternatives,
            });
        }
    }

    let best = candidates.first()?;
    if best.score < min_score {
        return None;
    }
    Some(Guess {
        catalog_id: Some(best.catalog_id),
        target_id: None,
        source: "catalog",
        separation_deg: Some(best.separation_deg),
        score: best.score,
        alternatives,
    })
}

/// Group frames by where they were pointed, greedily.
///
/// Used for the frames the catalogue could not name: they are still one *field*
/// each, and naming a field by hand once beats naming forty frames. Greedy
/// rather than proper clustering because the input is already well separated —
/// frames of one object sit within a dither of each other, and two objects in a
/// night are degrees apart. Nothing here has to resolve an ambiguous middle.
pub fn cluster_by_pointing(frames: &[(i64, f64, f64)], tolerance_deg: f64) -> Vec<Vec<i64>> {
    let mut clusters: Vec<(f64, f64, Vec<i64>)> = Vec::new();

    for &(id, ra, dec) in frames {
        match clusters
            .iter_mut()
            .find(|(cra, cdec, _)| angle::separation_deg(ra, dec, *cra, *cdec) <= tolerance_deg)
        {
            Some((_, _, ids)) => ids.push(id),
            // The first frame of a cluster defines its centre, and it is not
            // re-centred as members join: a drifting centroid could walk a
            // cluster across the sky one dither at a time.
            None => clusters.push((ra, dec, vec![id])),
        }
    }

    clusters.into_iter().map(|(_, _, ids)| ids).collect()
}

// ── Suggesting ───────────────────────────────────────────────────────────────

struct Thresholds {
    min_score: f64,
    default_fov_deg: f64,
}

async fn thresholds(db: &Db) -> Thresholds {
    Thresholds {
        min_score: db.setting("identify_min_score", 0.25).await,
        default_fov_deg: db.setting("identify_default_fov_deg", 1.0).await,
    }
}

/// The sky a frame covers, falling back to a nominal field when the frame's own
/// is unknown. A guess made against an assumed field is still worth offering —
/// it is only ever a suggestion.
fn geometry_of(
    ra: f64,
    dec: f64,
    fov_w: Option<f64>,
    fov_h: Option<f64>,
    default_fov: f64,
) -> FieldGeometry {
    let w = fov_w.filter(|v| *v > 0.0).unwrap_or(default_fov);
    let h = fov_h.filter(|v| *v > 0.0).unwrap_or(w);
    FieldGeometry {
        ra_deg: ra,
        dec_deg: dec,
        fov_w_deg: w,
        fov_h_deg: h,
    }
}

/// Compute and store the best guess for one frame.
///
/// Idempotent, and a no-op when the frame already has a target, is not a light,
/// has no coordinates, or carries a suggestion the user already turned down.
pub async fn refresh(state: &AppState, frame_id: i64) -> Result<Option<Guess>> {
    let db = &state.db;

    let Some(row) = sqlx::query(
        "SELECT f.ra_j2000_deg, f.dec_j2000_deg, f.fov_w_deg, f.fov_h_deg, f.coord_source,
                (SELECT state FROM frame_target_suggestions WHERE frame_id = f.id) AS sug_state
         FROM frames f
         WHERE f.id = ? AND f.frame_type = 'light' AND f.deleted_at IS NULL
           AND f.target_id IS NULL",
    )
    .bind(frame_id)
    .fetch_optional(&db.read)
    .await?
    else {
        return Ok(None);
    };

    // A refusal is sticky. Re-running identification — after a solve, after a
    // catalogue update — must not keep proposing what the user already rejected.
    if row.get::<Option<String>, _>("sug_state").as_deref() == Some("rejected") {
        return Ok(None);
    }

    let (Some(ra), Some(dec)) = (
        row.get::<Option<f64>, _>("ra_j2000_deg"),
        row.get::<Option<f64>, _>("dec_j2000_deg"),
    ) else {
        return Ok(None);
    };

    let t = thresholds(db).await;
    let field = geometry_of(
        ra,
        dec,
        row.get("fov_w_deg"),
        row.get("fov_h_deg"),
        t.default_fov_deg,
    );

    // Search the corner radius, not the short side: an object near a corner is
    // still in the picture, and `score_candidates` applies the tighter cut.
    let radius = field.corner_radius_deg().max(0.05);
    let entries = catalog::near(&db.read, ra, dec, radius).await?;

    let target_rows = sqlx::query(
        "SELECT id, ra_j2000_deg, dec_j2000_deg FROM targets
         WHERE ra_j2000_deg IS NOT NULL AND dec_j2000_deg IS NOT NULL
           AND dec_j2000_deg BETWEEN ? AND ?",
    )
    .bind(dec - radius)
    .bind(dec + radius)
    .fetch_all(&db.read)
    .await?;
    let known: Vec<(i64, f64, f64)> = target_rows
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect();

    let Some(guess) = best_guess(&field, &known, &entries, t.min_score) else {
        // Nothing convincing. Clear any stale open suggestion rather than
        // leaving a guess made from coordinates that have since changed.
        sqlx::query("DELETE FROM frame_target_suggestions WHERE frame_id = ? AND state = 'open'")
            .bind(frame_id)
            .execute(&db.write)
            .await?;
        return Ok(None);
    };

    let alternatives = serde_json::to_string(&guess.alternatives)?;
    sqlx::query(
        "INSERT INTO frame_target_suggestions
            (frame_id, catalog_id, target_id, source, separation_deg, score,
             alternatives, state, catalog_version)
         VALUES (?, ?, ?, ?, ?, ?, ?, 'open', ?)
         ON CONFLICT(frame_id) DO UPDATE SET
             catalog_id = excluded.catalog_id,
             target_id = excluded.target_id,
             source = excluded.source,
             separation_deg = excluded.separation_deg,
             score = excluded.score,
             alternatives = excluded.alternatives,
             catalog_version = excluded.catalog_version
         -- Never reopen a decided suggestion.
         WHERE frame_target_suggestions.state = 'open'",
    )
    .bind(frame_id)
    .bind(guess.catalog_id)
    .bind(guess.target_id)
    .bind(guess.source)
    .bind(guess.separation_deg)
    .bind(guess.score)
    .bind(&alternatives)
    .bind(catalog::CATALOG_VERSION)
    .execute(&db.write)
    .await
    .context("recording a field suggestion")?;

    Ok(Some(guess))
}

/// Re-run identification over frames that already have coordinates.
///
/// Pure database work — no file is opened and no solver runs — so this is cheap
/// enough to offer as a button and to run over the whole library at startup
/// after a catalogue update.
pub async fn backfill(state: &AppState, scope: Scope, frame_ids: &[i64]) -> Result<BackfillReport> {
    let ids: Vec<i64> = match scope {
        Scope::Frames => frame_ids.to_vec(),
        _ => {
            let mut sql = String::from(
                "SELECT f.id FROM frames f
                 LEFT JOIN frame_target_suggestions s ON s.frame_id = f.id
                 WHERE f.frame_type = 'light' AND f.deleted_at IS NULL
                   AND f.target_id IS NULL AND f.ra_j2000_deg IS NOT NULL
                   AND COALESCE(s.state, 'open') = 'open'",
            );
            if matches!(scope, Scope::Session(_)) {
                sql.push_str(" AND f.session_id = ?");
            }
            let q = sqlx::query(&sql);
            let q = match scope {
                Scope::Session(id) => q.bind(id),
                _ => q,
            };
            q.fetch_all(&state.db.read)
                .await?
                .iter()
                .map(|r| r.get(0))
                .collect()
        }
    };

    let mut report = BackfillReport {
        examined: ids.len() as i64,
        suggested: 0,
    };
    for id in ids {
        match refresh(state, id).await {
            Ok(Some(_)) => report.suggested += 1,
            Ok(None) => {}
            // One unidentifiable frame must not abandon the rest of the library.
            Err(e) => tracing::warn!(frame = id, error = %e, "identification failed"),
        }
    }
    Ok(report)
}

/// Fill in what the catalogue knows about targets the user already has.
///
/// A target created from an `OBJECT` card alone has a name and nothing else.
/// Giving it coordinates is not cosmetic: panel assignment and position matching
/// both need them, so this quietly improves classification for every future
/// import as well as making existing targets suggestible.
pub async fn enrich_targets(db: &Db) -> Result<usize> {
    let rows = sqlx::query(
        "SELECT id, norm_name FROM targets
         WHERE ra_j2000_deg IS NULL OR dec_j2000_deg IS NULL OR object_type IS NULL",
    )
    .fetch_all(&db.read)
    .await?;

    let mut enriched = 0;
    for r in rows {
        let id: i64 = r.get(0);
        let norm: String = r.get(1);
        let Some(entry) = catalog::find_by_name(&db.read, &norm).await? else {
            continue;
        };
        // COALESCE, not assignment: a coordinate the user set by hand outranks
        // the catalogue's.
        sqlx::query(
            "UPDATE targets SET
                ra_j2000_deg  = COALESCE(ra_j2000_deg,  ?),
                dec_j2000_deg = COALESCE(dec_j2000_deg, ?),
                object_type   = COALESCE(object_type,   ?)
             WHERE id = ?",
        )
        .bind(entry.ra_j2000_deg)
        .bind(entry.dec_j2000_deg)
        .bind(&entry.object_type)
        .bind(id)
        .execute(&db.write)
        .await?;
        enriched += 1;
    }
    Ok(enriched)
}

// ── Grouping ─────────────────────────────────────────────────────────────────

/// The unidentified frames of one session, gathered into fields.
///
/// `session_id = None` reports across the whole library.
pub async fn groups(state: &AppState, session_id: Option<i64>) -> Result<Vec<FieldGroup>> {
    let db = &state.db;
    let t = thresholds(db).await;

    let mut sql = String::from(
        "SELECT f.id, f.exposure_s, f.content_hash, f.ra_j2000_deg, f.dec_j2000_deg,
                s.catalog_id, s.target_id, s.source, s.score, s.separation_deg, s.alternatives,
                d.designation, d.common_name, d.object_type,
                d.ra_j2000_deg AS d_ra, d.dec_j2000_deg AS d_dec,
                t.name AS t_name, t.object_type AS t_type,
                t.ra_j2000_deg AS t_ra, t.dec_j2000_deg AS t_dec
         FROM frames f
         LEFT JOIN frame_target_suggestions s ON s.frame_id = f.id AND s.state = 'open'
         LEFT JOIN dso_catalog d ON d.id = s.catalog_id
         LEFT JOIN targets    t ON t.id = s.target_id
         WHERE f.frame_type = 'light' AND f.deleted_at IS NULL AND f.target_id IS NULL
           -- A dismissal removes the field from the page, not just the guess
           -- from the field. Otherwise turning down a wrong name would leave
           -- the same rows behind as an 'unidentified' entry, and 'Not this'
           -- would look like it had done nothing.
           AND NOT EXISTS (SELECT 1 FROM frame_target_suggestions r
                           WHERE r.frame_id = f.id AND r.state = 'rejected')",
    );
    if session_id.is_some() {
        sql.push_str(" AND f.session_id = ?");
    }
    sql.push_str(" ORDER BY f.date_obs_utc");

    let q = sqlx::query(&sql);
    let q = match session_id {
        Some(id) => q.bind(id),
        None => q,
    };
    let rows = q.fetch_all(&db.read).await?;

    let mut named: Vec<FieldGroup> = Vec::new();
    // Frames with a position but no name: still one field each, and worth
    // showing so the user can name it once instead of forty times.
    let mut loose: Vec<(i64, f64, f64)> = Vec::new();
    let mut loose_rows: std::collections::HashMap<i64, &sqlx::sqlite::SqliteRow> =
        Default::default();
    // Frames with neither. Nothing to cluster on, but they must still be
    // visible, or the counts on the page would not add up to the session.
    let mut blind: Vec<&sqlx::sqlite::SqliteRow> = Vec::new();

    for row in &rows {
        let catalog_id: Option<i64> = row.get("catalog_id");
        let target_id: Option<i64> = row.get("target_id");

        if catalog_id.is_none() && target_id.is_none() {
            match (
                row.get::<Option<f64>, _>("ra_j2000_deg"),
                row.get::<Option<f64>, _>("dec_j2000_deg"),
            ) {
                (Some(ra), Some(dec)) => {
                    let id: i64 = row.get("id");
                    loose.push((id, ra, dec));
                    loose_rows.insert(id, row);
                }
                _ => blind.push(row),
            }
            continue;
        }

        let key = match (catalog_id, target_id) {
            (Some(c), _) => format!("catalog:{c}"),
            (_, Some(t)) => format!("target:{t}"),
            _ => unreachable!(),
        };

        let group = match named.iter_mut().find(|g| g.key == key) {
            Some(g) => g,
            None => {
                let is_target = target_id.is_some();
                named.push(FieldGroup {
                    key,
                    kind: if is_target { "target" } else { "catalog" },
                    catalog_id,
                    target_id,
                    designation: if is_target {
                        row.get("t_name")
                    } else {
                        row.get("designation")
                    },
                    common_name: if is_target {
                        None
                    } else {
                        row.get("common_name")
                    },
                    object_type: if is_target {
                        row.get("t_type")
                    } else {
                        row.get("object_type")
                    },
                    ra_j2000_deg: if is_target {
                        row.get("t_ra")
                    } else {
                        row.get("d_ra")
                    },
                    dec_j2000_deg: if is_target {
                        row.get("t_dec")
                    } else {
                        row.get("d_dec")
                    },
                    frame_count: 0,
                    total_exposure_s: 0.0,
                    score: 0.0,
                    mean_separation_deg: None,
                    alternatives: row
                        .get::<Option<String>, _>("alternatives")
                        .and_then(|a| serde_json::from_str(&a).ok())
                        .unwrap_or_default(),
                    frame_ids: Vec::new(),
                    sample_hash: row.get("content_hash"),
                });
                named.last_mut().expect("just pushed")
            }
        };
        accumulate(group, row);
    }

    // Cluster tolerance is half a nominal field: closer than that is the same
    // pointing plus dither, further is a different object.
    let tolerance = (t.default_fov_deg * 0.5).max(0.05);
    for (i, ids) in cluster_by_pointing(&loose, tolerance)
        .into_iter()
        .enumerate()
    {
        let first = loose_rows[&ids[0]];
        let mut group = FieldGroup {
            key: format!("field:{i}"),
            kind: "unidentified",
            catalog_id: None,
            target_id: None,
            designation: None,
            common_name: None,
            object_type: None,
            ra_j2000_deg: first.get("ra_j2000_deg"),
            dec_j2000_deg: first.get("dec_j2000_deg"),
            frame_count: 0,
            total_exposure_s: 0.0,
            score: 0.0,
            mean_separation_deg: None,
            alternatives: Vec::new(),
            frame_ids: Vec::new(),
            sample_hash: first.get("content_hash"),
        };
        for id in ids {
            accumulate(&mut group, loose_rows[&id]);
        }
        named.push(group);
    }

    if !blind.is_empty() {
        let mut group = FieldGroup {
            key: "field:no-pointing".into(),
            kind: "unidentified",
            catalog_id: None,
            target_id: None,
            designation: None,
            common_name: None,
            object_type: None,
            ra_j2000_deg: None,
            dec_j2000_deg: None,
            frame_count: 0,
            total_exposure_s: 0.0,
            score: 0.0,
            mean_separation_deg: None,
            alternatives: Vec::new(),
            frame_ids: Vec::new(),
            sample_hash: blind[0].get("content_hash"),
        };
        for row in blind {
            accumulate(&mut group, row);
        }
        named.push(group);
    }

    // Biggest first: the object you spent the night on is the one you want to
    // confirm, and an unidentified remainder belongs at the bottom.
    named.sort_by(|a, b| {
        (a.kind == "unidentified")
            .cmp(&(b.kind == "unidentified"))
            .then(b.frame_count.cmp(&a.frame_count))
    });
    Ok(named)
}

/// Fold one frame row into the group it belongs to.
fn accumulate(group: &mut FieldGroup, row: &sqlx::sqlite::SqliteRow) {
    let id: i64 = row.get("id");
    group.frame_ids.push(id);
    group.frame_count += 1;
    group.total_exposure_s += row.get::<f64, _>("exposure_s");

    // The group's score and offset are the weakest of its members, not the mean:
    // a group is only as trustworthy as its least convincing frame, and averaging
    // would let forty confident frames hide two that do not belong.
    let score: Option<f64> = row.get("score");
    if let Some(s) = score {
        group.score = if group.frame_count == 1 {
            s
        } else {
            group.score.min(s)
        };
    }
    if let Some(sep) = row.get::<Option<f64>, _>("separation_deg") {
        group.mean_separation_deg = Some(match group.mean_separation_deg {
            Some(prev) => prev.max(sep),
            None => sep,
        });
    }
}

// ── Deciding ─────────────────────────────────────────────────────────────────

/// Turn a suggestion into a classification, for one field's worth of frames.
///
/// Takes an explicit frame list rather than a session: a session holds many
/// objects, and accepting one of them must leave the others exactly as they were.
pub async fn accept(state: &AppState, req: &AcceptRequest) -> Result<AcceptOutcome> {
    let db = &state.db;
    if req.frame_ids.is_empty() {
        anyhow::bail!("no frames to accept");
    }

    let entry = match req.catalog_id {
        Some(id) => Some(
            catalog::by_id(&db.read, id)
                .await?
                .context("no such catalogue object")?,
        ),
        None => None,
    };

    // Precedence: what the user typed, then the catalogue designation, then the
    // name of the target they picked.
    let raw_name = match (&req.name, &entry) {
        (Some(n), _) if !n.trim().is_empty() => n.trim().to_string(),
        (_, Some(e)) => e.designation.clone(),
        (_, None) => match req.target_id {
            Some(id) => sqlx::query("SELECT name FROM targets WHERE id = ?")
                .bind(id)
                .fetch_optional(&db.read)
                .await?
                .context("no such target")?
                .get(0),
            None => anyhow::bail!("a suggestion needs a catalogue object, a target, or a name"),
        },
    };

    let parsed = resolve::parse_target_name(&raw_name)
        .with_context(|| format!("{raw_name:?} is not a usable target name"))?;

    let target_id = match req.target_id {
        Some(id) => id,
        None => {
            resolve::get_or_create_target(
                db,
                &parsed,
                entry.as_ref().map(|e| e.ra_j2000_deg),
                entry.as_ref().map(|e| e.dec_j2000_deg),
            )
            .await?
        }
    };

    if let Some(e) = &entry {
        sqlx::query(
            "UPDATE targets SET
                object_type   = COALESCE(object_type,   ?),
                ra_j2000_deg  = COALESCE(ra_j2000_deg,  ?),
                dec_j2000_deg = COALESCE(dec_j2000_deg, ?)
             WHERE id = ?",
        )
        .bind(&e.object_type)
        .bind(e.ra_j2000_deg)
        .bind(e.dec_j2000_deg)
        .bind(target_id)
        .execute(&db.write)
        .await?;

        // Record every name the catalogue knows this object by. This is what
        // lets someone rename M 31 to "Andromeda, autumn 2026" and still have
        // the next import's OBJECT='M31' land on the same target instead of
        // creating a second one.
        let mut aliases = catalog::aliases_of(&db.read, e.id).await?;
        if let Some(common) = &e.common_name {
            aliases.push(resolve::normalize_key(common));
        }
        for alias in aliases {
            if alias.is_empty() {
                continue;
            }
            sqlx::query(
                "INSERT OR IGNORE INTO target_aliases (alias, target_id, source)
                 VALUES (?, ?, 'catalog')",
            )
            .bind(alias)
            .bind(target_id)
            .execute(&db.write)
            .await?;
        }
    }

    let mut accepted = 0u64;
    for &frame_id in &req.frame_ids {
        let Some(frame) = sqlx::query(
            "SELECT ra_j2000_deg, dec_j2000_deg, fov_w_deg, fov_h_deg
             FROM frames WHERE id = ? AND deleted_at IS NULL",
        )
        .bind(frame_id)
        .fetch_optional(&db.read)
        .await?
        else {
            continue;
        };

        let fov = frame
            .get::<Option<f64>, _>("fov_w_deg")
            .zip(frame.get::<Option<f64>, _>("fov_h_deg"))
            .map(|(w, h)| w.min(h));
        let (panel_id, _) = resolve::assign_panel(
            db,
            target_id,
            frame.get("ra_j2000_deg"),
            frame.get("dec_j2000_deg"),
            fov,
            req.mosaic,
            None,
        )
        .await?;

        let mut tx = db.write.begin().await?;
        // user_locked mirrors what patch_frame does: accepting is a deliberate
        // decision, and no later re-detection may quietly undo it.
        sqlx::query(
            "UPDATE frames SET target_id = ?, panel_id = ?, needs_review = 0, user_locked = 1
             WHERE id = ?",
        )
        .bind(target_id)
        .bind(panel_id)
        .bind(frame_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE frame_target_suggestions
             SET state = 'accepted', decided_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
             WHERE frame_id = ?",
        )
        .bind(frame_id)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        // The tree layout is derived from the classification, so the file
        // follows it. Failure is logged, not fatal — see `api::relocate_frame`.
        if let Err(e) = api::relocate_frame(state, frame_id).await {
            tracing::warn!(frame = frame_id, error = %e, "could not re-file an accepted frame");
        }
        accepted += 1;
    }

    // Once, after the loop: what a frame may be calibrated with depends on its
    // classification, and re-running per frame would be the same work N times.
    matcher::run(db, Some(target_id)).await?;

    let target_name: String = sqlx::query("SELECT name FROM targets WHERE id = ?")
        .bind(target_id)
        .fetch_one(&db.read)
        .await?
        .get(0);

    Ok(AcceptOutcome {
        accepted,
        target_id,
        target_name,
    })
}

/// Turn a suggestion down. Sticky: no rescan will offer it again.
///
/// Works for a frame that never carried a suggestion, too. "I have looked at
/// this field and do not want to be asked" is the same decision either way, and
/// recording it is what keeps a later rescan from re-raising the question.
pub async fn reject(state: &AppState, frame_ids: &[i64]) -> Result<u64> {
    let mut rejected = 0;
    for &id in frame_ids {
        let r = sqlx::query(
            "INSERT INTO frame_target_suggestions
                (frame_id, source, score, state, decided_at)
             SELECT f.id, 'catalog', 0, 'rejected', strftime('%Y-%m-%dT%H:%M:%fZ','now')
             FROM frames f WHERE f.id = ?
             ON CONFLICT(frame_id) DO UPDATE SET
                 state = 'rejected',
                 decided_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')",
        )
        .bind(id)
        .execute(&state.db.write)
        .await?;
        rejected += r.rows_affected();
    }
    Ok(rejected)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(designation: &str, ra: f64, dec: f64, maj: Option<f64>, rank: i64) -> CatalogEntry {
        CatalogEntry {
            id: 1,
            designation: designation.to_string(),
            norm_key: resolve::normalize_key(designation),
            catalog: "M".into(),
            catalog_number: "1".into(),
            common_name: None,
            object_type: "G".into(),
            ra_j2000_deg: ra,
            dec_j2000_deg: dec,
            size_major_arcmin: maj,
            size_minor_arcmin: maj,
            magnitude: None,
            rank,
            aliases: Vec::new(),
        }
    }

    const FIELD: FieldGeometry = FieldGeometry {
        ra_deg: 10.0,
        dec_deg: 41.0,
        fov_w_deg: 2.0,
        fov_h_deg: 1.5,
    };

    #[test]
    fn a_known_target_outranks_an_equally_placed_catalogue_object() {
        let entries = vec![entry("M 31", 10.0, 41.0, Some(45.0), 100)];
        let guess = best_guess(&FIELD, &[(7, 10.0, 41.0)], &entries, 0.25).unwrap();
        assert_eq!(guess.source, "target");
        assert_eq!(guess.target_id, Some(7));
        assert_eq!(guess.catalog_id, None);
        // The catalogue object is still offered as an alternative.
        assert_eq!(guess.alternatives[0].designation, "M 31");
    }

    #[test]
    fn a_distant_target_does_not_displace_the_catalogue() {
        let entries = vec![entry("M 31", 10.0, 41.0, Some(45.0), 100)];
        // The target is well outside the frame.
        let guess = best_guess(&FIELD, &[(7, 10.0, 44.0)], &entries, 0.25).unwrap();
        assert_eq!(guess.source, "catalog");
    }

    #[test]
    fn nothing_convincing_is_no_guess_at_all() {
        // A tiny, obscure object in a wide field: present, but not what the
        // picture is of.
        let entries = vec![entry("LDN 9", 10.0, 41.0, Some(0.5), 40)];
        assert!(best_guess(&FIELD, &[], &entries, 0.25).is_none());
        assert!(best_guess(&FIELD, &[], &[], 0.25).is_none());
    }

    #[test]
    fn dithered_frames_are_one_field_and_a_slew_is_another() {
        let frames = vec![
            (1, 10.000, 41.000),
            (2, 10.005, 41.004), // a dither
            (3, 10.002, 40.998),
            (4, 310.000, 44.000), // a different object entirely
        ];
        let mut clusters = cluster_by_pointing(&frames, 0.5);
        clusters.sort_by_key(|c| c.len());
        assert_eq!(clusters.len(), 2);
        assert_eq!(clusters[0], vec![4]);
        assert_eq!(clusters[1], vec![1, 2, 3]);
    }

    #[test]
    fn clustering_handles_the_trivial_inputs() {
        assert!(cluster_by_pointing(&[], 0.5).is_empty());
        assert_eq!(cluster_by_pointing(&[(1, 0.0, 0.0)], 0.5), vec![vec![1]]);
    }

    // ── End to end, over a real import ───────────────────────────────────────

    use crate::ingest::tests::Harness;

    /// A solved light with no `OBJECT` card, pointed at a real object.
    ///
    /// The plate scale is absurd — 0.2 deg/pixel — because the synthetic frame is
    /// 16x16. What matters is the *field*: 3.2 deg across, which is the sort of
    /// frame someone photographing M 31 (2.96 deg) or NGC 7000 (2 deg) actually
    /// takes, and therefore the sort of frame the scoring is tuned for.
    fn solved_light(ra: f64, dec: f64, when: &str) -> Vec<(String, String)> {
        vec![
            ("IMAGETYP".into(), "'LIGHT'".into()),
            ("EXPTIME".into(), "300".into()),
            ("DATE-OBS".into(), format!("'{when}'")),
            ("INSTRUME".into(), "'ASI2600MM'".into()),
            ("TELESCOP".into(), "'RC8'".into()),
            ("CTYPE1".into(), "'RA---TAN'".into()),
            ("CTYPE2".into(), "'DEC--TAN'".into()),
            ("CRVAL1".into(), format!("{ra}")),
            ("CRVAL2".into(), format!("{dec}")),
            ("CD1_1".into(), "-0.2".into()),
            ("CD1_2".into(), "0.0".into()),
            ("CD2_1".into(), "0.0".into()),
            ("CD2_2".into(), "0.2".into()),
        ]
    }

    fn cards(v: &[(String, String)]) -> Vec<(&str, &str)> {
        v.iter().map(|(k, x)| (k.as_str(), x.as_str())).collect()
    }

    /// Import frames and run the deferred stage, which is what produces the
    /// suggestions.
    async fn import(h: &Harness) {
        h.scan().await.unwrap();
        h.drain_deferred().await;
    }

    #[tokio::test]
    async fn a_solved_light_with_no_object_card_is_suggested_not_assigned() {
        let h = Harness::new().await;
        catalog::seed(&h.state.db).await.unwrap();

        // Pointed at M 31, with nothing in the header saying so.
        let m31 = solved_light(10.6847, 41.2687, "2026-01-15T22:00:00.000");
        h.write_frame("a.fits", &cards(&m31));
        import(&h).await;

        // The frame is unclassified: position is a guess, not a decision.
        let (target_id, needs_review): (Option<i64>, i64) =
            sqlx::query_as("SELECT target_id, needs_review FROM frames WHERE frame_type='light'")
                .fetch_one(&h.state.db.read)
                .await
                .unwrap();
        assert_eq!(target_id, None, "position must not auto-assign a target");
        assert_eq!(needs_review, 1);
        assert_eq!(h.count("SELECT COUNT(*) FROM targets").await, 0);

        // But there is exactly one open suggestion, and it says M 31.
        let (designation, state, score): (String, String, f64) = sqlx::query_as(
            "SELECT d.designation, s.state, s.score
             FROM frame_target_suggestions s JOIN dso_catalog d ON d.id = s.catalog_id",
        )
        .fetch_one(&h.state.db.read)
        .await
        .unwrap();
        assert_eq!(designation, "M 31");
        assert_eq!(state, "open");
        assert!(score > 0.25, "score {score}");
    }

    #[tokio::test]
    async fn two_objects_in_one_session_are_two_groups() {
        let h = Harness::new().await;
        catalog::seed(&h.state.db).await.unwrap();

        // One night, two objects — which is the ordinary case, and the reason
        // acceptance is per field rather than per session.
        for (i, t) in ["22:00:00", "22:05:00", "22:10:00"].iter().enumerate() {
            let f = solved_light(10.6847, 41.2687, &format!("2026-01-15T{t}.000"));
            h.write_frame(&format!("m31_{i}.fits"), &cards(&f));
        }
        for (i, t) in ["01:00:00", "01:05:00"].iter().enumerate() {
            let f = solved_light(314.75, 44.53, &format!("2026-01-16T{t}.000"));
            h.write_frame(&format!("ngc7000_{i}.fits"), &cards(&f));
        }
        import(&h).await;

        // All five frames landed in one session: they are one night.
        assert_eq!(h.count("SELECT COUNT(*) FROM sessions").await, 1);
        let session_id: i64 = sqlx::query_scalar("SELECT id FROM sessions")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();

        let fields = groups(&h.state, Some(session_id)).await.unwrap();
        assert_eq!(
            fields.len(),
            2,
            "{:?}",
            fields.iter().map(|g| &g.designation).collect::<Vec<_>>()
        );
        assert_eq!(fields[0].designation.as_deref(), Some("M 31"));
        assert_eq!(fields[0].frame_count, 3);
        assert_eq!(fields[0].total_exposure_s, 900.0);
        assert_eq!(fields[1].designation.as_deref(), Some("NGC 7000"));
        assert_eq!(fields[1].frame_count, 2);

        // Accepting one leaves the other exactly as it was. This is the whole
        // point of grouping by field rather than by session.
        let outcome = accept(
            &h.state,
            &AcceptRequest {
                frame_ids: fields[0].frame_ids.clone(),
                catalog_id: fields[0].catalog_id,
                target_id: None,
                name: None,
                mosaic: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(outcome.accepted, 3);
        assert_eq!(outcome.target_name, "M 31");

        let remaining = groups(&h.state, Some(session_id)).await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].designation.as_deref(), Some("NGC 7000"));
        assert_eq!(remaining[0].frame_count, 2);
    }

    #[tokio::test]
    async fn accepting_classifies_the_frames_and_files_them() {
        let h = Harness::new().await;
        catalog::seed(&h.state.db).await.unwrap();
        let f = solved_light(10.6847, 41.2687, "2026-01-15T22:00:00.000");
        h.write_frame("a.fits", &cards(&f));
        import(&h).await;

        let fields = groups(&h.state, None).await.unwrap();
        let outcome = accept(
            &h.state,
            &AcceptRequest {
                frame_ids: fields[0].frame_ids.clone(),
                catalog_id: fields[0].catalog_id,
                target_id: None,
                name: None,
                mosaic: false,
            },
        )
        .await
        .unwrap();

        let row =
            sqlx::query("SELECT target_id, panel_id, needs_review, user_locked, path FROM frames")
                .fetch_one(&h.state.db.read)
                .await
                .unwrap();
        assert_eq!(row.get::<Option<i64>, _>(0), Some(outcome.target_id));
        assert!(
            row.get::<Option<i64>, _>(1).is_some(),
            "a panel was assigned"
        );
        assert_eq!(row.get::<i64, _>(2), 0, "no longer needs review");
        assert_eq!(
            row.get::<i64, _>(3),
            1,
            "accepting locks the classification"
        );

        // The tree layout follows the classification, so the file moved under
        // the target's own directory rather than staying wherever it landed.
        let path: String = row.get(4);
        assert!(path.contains("/lights/m-31/"), "path was {path}");
        assert!(h.state.config.library_root.join(&path).exists());

        // The target carries what the catalogue knows about it.
        let (name, otype, ra): (String, Option<String>, Option<f64>) =
            sqlx::query_as("SELECT name, object_type, ra_j2000_deg FROM targets")
                .fetch_one(&h.state.db.read)
                .await
                .unwrap();
        assert_eq!(name, "M 31");
        assert_eq!(otype.as_deref(), Some("G"));
        assert!((ra.unwrap() - 10.6848).abs() < 0.01);

        let state: String = sqlx::query_scalar("SELECT state FROM frame_target_suggestions")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert_eq!(state, "accepted");
    }

    #[tokio::test]
    async fn a_renamed_target_still_answers_to_its_catalogue_designation() {
        let h = Harness::new().await;
        catalog::seed(&h.state.db).await.unwrap();
        let f = solved_light(10.6847, 41.2687, "2026-01-15T22:00:00.000");
        h.write_frame("a.fits", &cards(&f));
        import(&h).await;

        let fields = groups(&h.state, None).await.unwrap();
        let outcome = accept(
            &h.state,
            &AcceptRequest {
                frame_ids: fields[0].frame_ids.clone(),
                catalog_id: fields[0].catalog_id,
                target_id: None,
                name: Some("Andromeda, autumn 2026".into()),
                mosaic: false,
            },
        )
        .await
        .unwrap();
        assert_eq!(outcome.target_name, "Andromeda, autumn 2026");

        // The user's name is what shows. The catalogue's names still resolve to
        // it, so the next import's OBJECT='M31' lands here instead of creating
        // a second target.
        for alias in ["M31", "NGC224", "ANDROMEDAGALAXY"] {
            let found = resolve::find_target(&h.state.db.read, alias).await.unwrap();
            assert_eq!(
                found,
                Some(outcome.target_id),
                "alias {alias} did not resolve"
            );
        }
    }

    #[tokio::test]
    async fn a_rejected_suggestion_is_not_resurrected_by_a_rescan() {
        let h = Harness::new().await;
        catalog::seed(&h.state.db).await.unwrap();
        let f = solved_light(10.6847, 41.2687, "2026-01-15T22:00:00.000");
        h.write_frame("a.fits", &cards(&f));
        import(&h).await;

        let fields = groups(&h.state, None).await.unwrap();
        let frame_ids = fields[0].frame_ids.clone();
        assert_eq!(reject(&h.state, &frame_ids).await.unwrap(), 1);
        // The field leaves the page entirely, rather than reappearing as an
        // unnamed one — otherwise "Not this" would look like it did nothing.
        assert!(groups(&h.state, None).await.unwrap().is_empty());

        // A rescan re-examines everything, and must still not offer it.
        backfill(&h.state, Scope::All, &[]).await.unwrap();
        refresh(&h.state, frame_ids[0]).await.unwrap();

        let state: String = sqlx::query_scalar("SELECT state FROM frame_target_suggestions")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert_eq!(state, "rejected");
    }

    #[tokio::test]
    async fn a_field_that_was_never_suggested_can_still_be_dismissed() {
        let h = Harness::new().await;
        catalog::seed(&h.state.db).await.unwrap();
        // Empty sky: nothing in the catalogue to offer.
        h.write_frame(
            "a.fits",
            &cards(&solved_light(52.0, -70.0, "2026-01-15T22:00:00.000")),
        );
        import(&h).await;

        let fields = groups(&h.state, None).await.unwrap();
        assert_eq!(fields[0].kind, "unidentified");

        assert_eq!(reject(&h.state, &fields[0].frame_ids).await.unwrap(), 1);
        backfill(&h.state, Scope::All, &[]).await.unwrap();
        assert!(groups(&h.state, None).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn frames_the_catalogue_cannot_name_still_form_a_field() {
        let h = Harness::new().await;
        catalog::seed(&h.state.db).await.unwrap();

        // A patch of empty sky, imaged twice with a dither between.
        h.write_frame(
            "a.fits",
            &cards(&solved_light(52.0, -70.0, "2026-01-15T22:00:00.000")),
        );
        h.write_frame(
            "b.fits",
            &cards(&solved_light(52.01, -70.01, "2026-01-15T22:05:00.000")),
        );
        import(&h).await;

        let fields = groups(&h.state, None).await.unwrap();
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].kind, "unidentified");
        assert_eq!(fields[0].frame_count, 2, "one field, not two");
        assert!(fields[0].designation.is_none());
        // It is still nameable by hand, which is the point of showing it.
        assert!(fields[0].ra_j2000_deg.is_some());
    }

    #[tokio::test]
    async fn a_header_object_card_still_wins_and_produces_no_suggestion() {
        let h = Harness::new().await;
        catalog::seed(&h.state.db).await.unwrap();

        let mut f = solved_light(10.6847, 41.2687, "2026-01-15T22:00:00.000");
        f.push(("OBJECT".into(), "'M31'".into()));
        h.write_frame("a.fits", &cards(&f));
        import(&h).await;

        // The capture software said what it was; nothing here second-guesses it.
        let (name,): (String,) =
            sqlx::query_as("SELECT t.name FROM frames f JOIN targets t ON t.id = f.target_id")
                .fetch_one(&h.state.db.read)
                .await
                .unwrap();
        assert_eq!(name, "M 31");
        assert_eq!(
            h.count("SELECT COUNT(*) FROM frame_target_suggestions")
                .await,
            0
        );
        assert!(groups(&h.state, None).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn calibration_frames_are_never_solved_or_suggested() {
        let h = Harness::new().await;
        catalog::seed(&h.state.db).await.unwrap();
        h.write_frame(
            "dark.fits",
            &[
                ("IMAGETYP", "'DARK'"),
                ("EXPTIME", "300"),
                ("DATE-OBS", "'2026-01-15T23:00:00.000'"),
                ("INSTRUME", "'ASI2600MM'"),
                ("SET-TEMP", "-10"),
            ],
        );
        import(&h).await;

        let solve_state: String =
            sqlx::query_scalar("SELECT solve_state FROM frames WHERE frame_type='dark'")
                .fetch_one(&h.state.db.read)
                .await
                .unwrap();
        assert_eq!(solve_state, "skipped");
        assert_eq!(
            h.count("SELECT COUNT(*) FROM frame_target_suggestions")
                .await,
            0
        );
    }

    #[tokio::test]
    async fn a_header_solve_is_recorded_as_such_and_the_solver_is_not_run() {
        let h = Harness::new().await;
        let f = solved_light(10.6847, 41.2687, "2026-01-15T22:00:00.000");
        h.write_frame("a.fits", &cards(&f));
        import(&h).await;

        let (state, solver, source): (String, Option<String>, String) = sqlx::query_as(
            "SELECT solve_state, solver, coord_source FROM frames WHERE frame_type='light'",
        )
        .fetch_one(&h.state.db.read)
        .await
        .unwrap();
        assert_eq!(state, "ok");
        assert_eq!(solver.as_deref(), Some("header"));
        assert_eq!(source, "wcs");
    }

    #[tokio::test]
    async fn enriching_gives_a_name_only_target_its_coordinates() {
        let h = Harness::new().await;
        catalog::seed(&h.state.db).await.unwrap();

        // A frame with a name but no pointing at all: exactly what an older
        // library is full of.
        h.write_frame(
            "a.fits",
            &[
                ("IMAGETYP", "'LIGHT'"),
                ("EXPTIME", "300"),
                ("DATE-OBS", "'2026-01-15T22:00:00.000'"),
                ("INSTRUME", "'ASI2600MM'"),
                ("OBJECT", "'M 31'"),
            ],
        );
        import(&h).await;

        let ra: Option<f64> = sqlx::query_scalar("SELECT ra_j2000_deg FROM targets")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();
        assert_eq!(ra, None, "nothing in the header could supply coordinates");

        assert_eq!(enrich_targets(&h.state.db).await.unwrap(), 1);
        let (ra, otype): (Option<f64>, Option<String>) =
            sqlx::query_as("SELECT ra_j2000_deg, object_type FROM targets")
                .fetch_one(&h.state.db.read)
                .await
                .unwrap();
        assert!((ra.unwrap() - 10.6848).abs() < 0.01);
        assert_eq!(otype.as_deref(), Some("G"));
    }
}
