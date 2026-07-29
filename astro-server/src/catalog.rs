//! The bundled deep-sky catalogue, and deciding which of its objects a frame is
//! a picture of.
//!
//! The catalogue is a reference table, deliberately not part of `targets`:
//! `targets` is the list of objects you are imaging, this is the list of objects
//! that exist. See `migrations/0006` for why merging them would break things.
//!
//! The data lives in this crate rather than in `astro-core` because `astro-core`
//! compiles to wasm32, and 700 KiB of `include_str!` would land in the bundle the
//! browser downloads on every cold load. The frontend asks `/api/catalog/search`
//! instead.

use std::sync::OnceLock;

use anyhow::{Context, Result};
use astro_core::model::angle;
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool};

use crate::db::Db;
use crate::resolve::normalize_key;

/// Bumped whenever `data/dso.tsv` changes, so a server running new data reseeds
/// a database that was populated by an older one. Regenerate with
/// `just dso-catalog`.
pub const CATALOG_VERSION: i64 = 1;

const RAW: &str = include_str!("../data/dso.tsv");

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CatalogEntry {
    /// Row id once seeded; 0 for a freshly parsed entry.
    pub id: i64,
    pub designation: String,
    pub norm_key: String,
    pub catalog: String,
    pub catalog_number: String,
    pub common_name: Option<String>,
    pub object_type: String,
    pub ra_j2000_deg: f64,
    pub dec_j2000_deg: f64,
    pub size_major_arcmin: Option<f64>,
    pub size_minor_arcmin: Option<f64>,
    pub magnitude: Option<f64>,
    /// Prominence, 0..100. Geometry cannot tell you that a field holding both
    /// M 31 and a 15th-magnitude companion is a picture of M 31.
    pub rank: i64,
    pub aliases: Vec<String>,
}

// ── Parsing ─────────────────────────────────────────────────────────────────

/// Parse the bundled TSV. Returns the entries and the complaints.
///
/// A malformed line is skipped rather than fatal: one bad row in a regenerated
/// catalogue must not cost the user the other fourteen thousand. The tests
/// assert the bundled file produces no complaints at all, which is where a bad
/// regeneration actually gets caught.
pub fn parse_tsv(text: &str) -> (Vec<CatalogEntry>, Vec<String>) {
    let mut entries = Vec::new();
    let mut problems = Vec::new();

    for (i, line) in text.lines().enumerate() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let f: Vec<&str> = line.split('\t').collect();
        if f.len() < 9 {
            problems.push(format!(
                "line {}: expected 9+ columns, got {}",
                i + 1,
                f.len()
            ));
            continue;
        }

        let designation = f[0].trim();
        let (ra, dec) = match (f[3].trim().parse::<f64>(), f[4].trim().parse::<f64>()) {
            (Ok(ra), Ok(dec)) if ra.is_finite() && dec.is_finite() => (ra, dec),
            _ => {
                problems.push(format!("line {}: unparseable coordinates", i + 1));
                continue;
            }
        };
        if !(0.0..360.0).contains(&ra) || !(-90.0..=90.0).contains(&dec) {
            problems.push(format!("line {}: coordinates out of range", i + 1));
            continue;
        }

        let norm = normalize_key(designation);
        if norm.is_empty() {
            problems.push(format!("line {}: empty designation", i + 1));
            continue;
        }

        // Split the designation back into catalogue and number. Anything that
        // does not look like `PREFIX 123` keeps the whole string as its number,
        // which costs nothing — only the display grouping reads these.
        let (catalog, number) = split_designation(designation);

        let opt = |s: &str| {
            let t = s.trim();
            (!t.is_empty()).then(|| t.to_string())
        };
        let num = |s: &str| s.trim().parse::<f64>().ok().filter(|v| v.is_finite());

        entries.push(CatalogEntry {
            id: 0,
            designation: designation.to_string(),
            norm_key: norm,
            catalog,
            catalog_number: number,
            common_name: opt(f[1]),
            object_type: f[2].trim().to_string(),
            ra_j2000_deg: ra,
            dec_j2000_deg: dec,
            size_major_arcmin: num(f[5]),
            size_minor_arcmin: num(f[6]),
            magnitude: num(f[7]),
            rank: f[8].trim().parse().unwrap_or(50),
            aliases: f
                .get(9)
                .map(|a| {
                    a.split('|')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
        });
    }

    (entries, problems)
}

/// `"Sh2-155"` → `("SH2", "155")`, `"NGC 224"` → `("NGC", "224")`.
fn split_designation(s: &str) -> (String, String) {
    let norm = normalize_key(s);
    let split = norm
        .find(|c: char| c.is_ascii_digit())
        .unwrap_or(norm.len());
    if split == 0 || split == norm.len() {
        return (norm.clone(), norm);
    }
    (norm[..split].to_string(), norm[split..].to_string())
}

/// The compiled-in catalogue, parsed once.
pub fn bundled() -> &'static [CatalogEntry] {
    static PARSED: OnceLock<Vec<CatalogEntry>> = OnceLock::new();
    PARSED.get_or_init(|| {
        let (entries, problems) = parse_tsv(RAW);
        for p in problems.iter().take(10) {
            tracing::warn!(problem = %p, "bundled catalogue row skipped");
        }
        entries
    })
}

// ── Seeding ─────────────────────────────────────────────────────────────────

/// Write the bundled catalogue into the database. Returns rows written, or 0
/// when the database already holds this version.
///
/// Idempotent by `meta.dso_catalog_version` rather than by a seed migration:
/// sqlx checksums migration files, so correcting a single coordinate in a
/// `.sql` seed would mean writing a new migration every time.
pub async fn seed(db: &Db) -> Result<usize> {
    let have: i64 = db.setting("dso_catalog_version", 0i64).await;
    if have >= CATALOG_VERSION {
        return Ok(0);
    }

    let entries = bundled();
    if entries.is_empty() {
        anyhow::bail!("the bundled catalogue is empty — data/dso.tsv did not parse");
    }

    // One transaction: a half-seeded catalogue would produce confidently wrong
    // suggestions, which is worse than no suggestions at all.
    let mut tx = db
        .write
        .begin()
        .await
        .context("starting the catalogue seed")?;

    // A version bump can move an object between catalogues, so replace rather
    // than upsert. Suggestions referencing a dropped row cascade away with it,
    // and `identify::backfill` regenerates them.
    sqlx::query("DELETE FROM dso_catalog")
        .execute(&mut *tx)
        .await?;

    for e in entries {
        let row = sqlx::query(
            "INSERT INTO dso_catalog (
                designation, norm_key, catalog, catalog_number, common_name, object_type,
                ra_j2000_deg, dec_j2000_deg, size_major_arcmin, size_minor_arcmin,
                magnitude, rank
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) RETURNING id",
        )
        .bind(&e.designation)
        .bind(&e.norm_key)
        .bind(&e.catalog)
        .bind(&e.catalog_number)
        .bind(&e.common_name)
        .bind(&e.object_type)
        .bind(e.ra_j2000_deg)
        .bind(e.dec_j2000_deg)
        .bind(e.size_major_arcmin)
        .bind(e.size_minor_arcmin)
        .bind(e.magnitude)
        .bind(e.rank)
        .fetch_one(&mut *tx)
        .await
        .with_context(|| format!("seeding {}", e.designation))?;
        let id: i64 = row.get(0);

        for alias in &e.aliases {
            // An alias colliding with another object's designation is not an
            // error worth failing a seed over — the designation wins.
            sqlx::query("INSERT OR IGNORE INTO dso_alias (alias, catalog_id) VALUES (?, ?)")
                .bind(normalize_key(alias))
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
    }

    sqlx::query(
        "INSERT INTO meta (key, value, updated_at)
         VALUES ('dso_catalog_version', ?, strftime('%Y-%m-%dT%H:%M:%fZ','now'))
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
    )
    .bind(CATALOG_VERSION.to_string())
    .execute(&mut *tx)
    .await?;

    tx.commit().await.context("committing the catalogue seed")?;
    Ok(entries.len())
}

// ── Queries ─────────────────────────────────────────────────────────────────

fn row_to_entry(r: &sqlx::sqlite::SqliteRow) -> CatalogEntry {
    CatalogEntry {
        id: r.get("id"),
        designation: r.get("designation"),
        norm_key: r.get("norm_key"),
        catalog: r.get("catalog"),
        catalog_number: r.get("catalog_number"),
        common_name: r.get("common_name"),
        object_type: r.get("object_type"),
        ra_j2000_deg: r.get("ra_j2000_deg"),
        dec_j2000_deg: r.get("dec_j2000_deg"),
        size_major_arcmin: r.get("size_major_arcmin"),
        size_minor_arcmin: r.get("size_minor_arcmin"),
        magnitude: r.get("magnitude"),
        rank: r.get("rank"),
        aliases: Vec::new(),
    }
}

/// Catalogue objects within `radius_deg` of a point.
///
/// Declination range first, which the index serves; exact angular separation
/// only on the survivors. Same shape as `resolve::find_target_by_position`, and
/// for the same reason: an RA range would need wraparound handling for no
/// benefit at this scale.
pub async fn near(
    pool: &SqlitePool,
    ra: f64,
    dec: f64,
    radius_deg: f64,
) -> Result<Vec<CatalogEntry>> {
    let rows = sqlx::query("SELECT * FROM dso_catalog WHERE dec_j2000_deg BETWEEN ? AND ?")
        .bind(dec - radius_deg)
        .bind(dec + radius_deg)
        .fetch_all(pool)
        .await?;

    Ok(rows
        .iter()
        .map(row_to_entry)
        .filter(|e| angle::separation_deg(ra, dec, e.ra_j2000_deg, e.dec_j2000_deg) <= radius_deg)
        .collect())
}

pub async fn by_id(pool: &SqlitePool, id: i64) -> Result<Option<CatalogEntry>> {
    let row = sqlx::query("SELECT * FROM dso_catalog WHERE id = ?")
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row.as_ref().map(row_to_entry))
}

/// Free-text lookup for the rename picker.
///
/// Exact key and alias hits first — someone typing `M31` means M 31 and does not
/// want to scroll past `M 310` — then prefix, then a substring of the common
/// name. Prominence breaks the remaining ties.
pub async fn search(pool: &SqlitePool, q: &str, limit: i64) -> Result<Vec<CatalogEntry>> {
    let norm = normalize_key(q);
    if norm.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        "SELECT d.*, MIN(CASE
                    WHEN d.norm_key = ?1 THEN 0
                    WHEN a.alias    = ?1 THEN 1
                    WHEN d.norm_key LIKE ?1 || '%' THEN 2
                    ELSE 3
                 END) AS tier
         FROM dso_catalog d
         LEFT JOIN dso_alias a ON a.catalog_id = d.id
         WHERE d.norm_key = ?1 OR a.alias = ?1
            OR d.norm_key LIKE ?1 || '%'
            OR UPPER(COALESCE(d.common_name, '')) LIKE '%' || ?2 || '%'
         GROUP BY d.id
         ORDER BY tier, d.rank DESC, d.designation
         LIMIT ?3",
    )
    .bind(&norm)
    .bind(q.trim().to_uppercase())
    .bind(limit.clamp(1, 200))
    .fetch_all(pool)
    .await?;
    Ok(rows.iter().map(row_to_entry).collect())
}

/// Resolve a user-typed name to a catalogue object, by key then by alias.
pub async fn find_by_name(pool: &SqlitePool, name: &str) -> Result<Option<CatalogEntry>> {
    let norm = normalize_key(name);
    if norm.is_empty() {
        return Ok(None);
    }
    let row = sqlx::query(
        "SELECT d.* FROM dso_catalog d
         LEFT JOIN dso_alias a ON a.catalog_id = d.id
         WHERE d.norm_key = ?1 OR a.alias = ?1
         ORDER BY CASE WHEN d.norm_key = ?1 THEN 0 ELSE 1 END, d.rank DESC
         LIMIT 1",
    )
    .bind(&norm)
    .fetch_optional(pool)
    .await?;
    Ok(row.as_ref().map(row_to_entry))
}

/// Every alias of an object, plus its designation and common name, normalized.
pub async fn aliases_of(pool: &SqlitePool, catalog_id: i64) -> Result<Vec<String>> {
    let rows = sqlx::query(
        "SELECT alias FROM dso_alias WHERE catalog_id = ?
         UNION SELECT norm_key FROM dso_catalog WHERE id = ?",
    )
    .bind(catalog_id)
    .bind(catalog_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.iter().map(|r| r.get::<String, _>(0)).collect())
}

// ── Scoring ─────────────────────────────────────────────────────────────────

/// The patch of sky a frame covers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FieldGeometry {
    pub ra_deg: f64,
    pub dec_deg: f64,
    pub fov_w_deg: f64,
    pub fov_h_deg: f64,
}

impl FieldGeometry {
    /// Half the diagonal — the cone that certainly contains the frame.
    pub fn corner_radius_deg(&self) -> f64 {
        0.5 * (self.fov_w_deg.powi(2) + self.fov_h_deg.powi(2)).sqrt()
    }

    /// Half the short side. An object further out than this is not meaningfully
    /// "in" the picture.
    pub fn short_side_deg(&self) -> f64 {
        self.fov_w_deg.min(self.fov_h_deg)
    }
}

/// Round-trips through the `alternatives` JSON column, so it deserializes too.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub catalog_id: i64,
    pub designation: String,
    pub common_name: Option<String>,
    pub object_type: String,
    pub ra_j2000_deg: f64,
    pub dec_j2000_deg: f64,
    pub separation_deg: f64,
    pub score: f64,
}

/// How far past the short edge an object may sit and still count. Framing is
/// rarely tight, and the object of interest is sometimes deliberately offset.
const EDGE_SLOP: f64 = 1.15;

/// The object people frame usually spans about half the short side.
const IDEAL_SIZE_RATIO: f64 = 0.5;

/// Width of the size-fit curve in log space. Wide, because framing taste varies
/// far more than the arithmetic suggests.
const SIZE_SIGMA: f64 = 0.9;

/// Score for an object whose angular size is unknown: neither rewarded for
/// fitting nor eliminated for not. Common for dark nebulae.
const UNKNOWN_SIZE_FIT: f64 = 0.35;

/// Rank the catalogue objects that fall in a field, best first.
///
/// Pure: no database, no clock. The three factors answer three different
/// questions, and multiplying them means any one of them can veto:
///
///   * **size fit** — is this object the right size to be what the picture is
///     *of*? Log-normal about half the short side, so a 4° nebula and a 2′
///     galaxy in a 1° field are penalised alike: the first does not fit in the
///     frame, the second is not why the frame was taken.
///   * **centrality** — how close to the middle? Floored well above zero,
///     because people frame asymmetrically all the time.
///   * **prominence** — is this an object anyone photographs on purpose?
pub fn score_candidates(field: &FieldGeometry, entries: &[CatalogEntry]) -> Vec<Candidate> {
    let short = field.short_side_deg();
    if !(short > 0.0) {
        return Vec::new();
    }
    let limit = 0.5 * short * EDGE_SLOP;

    let mut out: Vec<Candidate> = entries
        .iter()
        .filter_map(|e| {
            let sep =
                angle::separation_deg(field.ra_deg, field.dec_deg, e.ra_j2000_deg, e.dec_j2000_deg);
            if sep > limit {
                return None;
            }

            let size_fit = match e.size_major_arcmin {
                Some(maj) if maj > 0.0 => {
                    let ratio = (maj / 60.0) / short;
                    let z = (ratio.ln() - IDEAL_SIZE_RATIO.ln()) / SIZE_SIGMA;
                    (-0.5 * z * z).exp()
                }
                _ => UNKNOWN_SIZE_FIT,
            };
            let centrality = 0.3 + 0.7 * (1.0 - sep / (0.5 * short)).clamp(0.0, 1.0);
            let prominence = (e.rank as f64 / 100.0).clamp(0.0, 1.0);

            Some(Candidate {
                catalog_id: e.id,
                designation: e.designation.clone(),
                common_name: e.common_name.clone(),
                object_type: e.object_type.clone(),
                ra_j2000_deg: e.ra_j2000_deg,
                dec_j2000_deg: e.dec_j2000_deg,
                separation_deg: sep,
                score: size_fit * centrality * prominence,
            })
        })
        .collect();

    out.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.designation.cmp(&b.designation))
    });

    // Belt and braces against cross identifications the Messier fold missed:
    // two entries a hair apart are one object, and the lower-scoring one is
    // noise in the alternatives list.
    const DUPLICATE_ARCMIN: f64 = 1.0 / 60.0;
    let mut kept: Vec<Candidate> = Vec::with_capacity(out.len());
    for c in out {
        let dup = kept.iter().any(|k| {
            angle::separation_deg(
                k.ra_j2000_deg,
                k.dec_j2000_deg,
                c.ra_j2000_deg,
                c.dec_j2000_deg,
            ) < DUPLICATE_ARCMIN
        });
        if !dup {
            kept.push(c);
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    fn entry(designation: &str, ra: f64, dec: f64, maj: Option<f64>, rank: i64) -> CatalogEntry {
        CatalogEntry {
            id: designation.len() as i64,
            designation: designation.to_string(),
            norm_key: normalize_key(designation),
            catalog: "X".into(),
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

    const FIXTURE: &str = "\
# a comment, and a blank line follow

M 31\tAndromeda Galaxy\tG\t10.68479\t41.26906\t177.83\t69.66\t3.44\t100\tNGC224|ANDROMEDAGALAXY
NGC 7000\tNorth America Nebula\tHII\t314.82142\t44.52878\t120.00\t30.00\t4.00\t90\tLBN373
LDN 1\t\tDN\t247.21440\t-16.10940\t\t\t\t40\t
Sh2-155\tCave Nebula\tHII\t344.18243\t62.61772\t60\t60\t\t90\t
NOT ENOUGH\tCOLUMNS
Bad Coords\t\tG\tnorth\t41.0\t\t\t\t60\t
";

    #[test]
    fn parse_tsv_reads_fields_and_skips_what_it_cannot_use() {
        let (entries, problems) = parse_tsv(FIXTURE);

        assert_eq!(entries.len(), 4, "four good rows");
        assert_eq!(problems.len(), 2, "the short row and the bad coordinates");

        let m31 = &entries[0];
        assert_eq!(m31.designation, "M 31");
        assert_eq!(m31.norm_key, "M31");
        assert_eq!(m31.catalog, "M");
        assert_eq!(m31.catalog_number, "31");
        assert_eq!(m31.common_name.as_deref(), Some("Andromeda Galaxy"));
        assert_eq!(m31.size_major_arcmin, Some(177.83));
        assert_eq!(m31.magnitude, Some(3.44));
        assert_eq!(m31.rank, 100);
        assert_eq!(m31.aliases, vec!["NGC224", "ANDROMEDAGALAXY"]);

        // Empty columns become None rather than zero: a dark nebula with no
        // recorded size must not score as an infinitesimally small object.
        let ldn = &entries[2];
        assert_eq!(ldn.common_name, None);
        assert_eq!(ldn.size_major_arcmin, None);
        assert_eq!(ldn.magnitude, None);
        assert!(ldn.aliases.is_empty());

        // Sh2-155 has no space to split on; the digits still find the boundary.
        let sh2 = &entries[3];
        assert_eq!(sh2.catalog, "SH");
        assert_eq!(sh2.norm_key, "SH2155");
    }

    #[test]
    fn the_bundled_catalogue_parses_cleanly() {
        let (entries, problems) = parse_tsv(RAW);
        assert!(
            problems.is_empty(),
            "bundled catalogue has bad rows: {problems:?}"
        );
        assert!(
            entries.len() > 10_000,
            "expected a full catalogue, got {}",
            entries.len()
        );

        // norm_key is UNIQUE in the schema, so a duplicate would abort the seed
        // at runtime rather than here. Catch it here.
        let keys: HashSet<&str> = entries.iter().map(|e| e.norm_key.as_str()).collect();
        assert_eq!(
            keys.len(),
            entries.len(),
            "duplicate normalized keys in the bundled catalogue"
        );

        for e in &entries {
            assert!(e.ra_j2000_deg.is_finite() && e.dec_j2000_deg.is_finite());
            assert!(!e.object_type.is_empty(), "{} has no type", e.designation);
        }

        // The objects most likely to be photographed must be present and must
        // outrank everything else, since that is what the scoring leans on.
        let m31 = entries.iter().find(|e| e.norm_key == "M31").expect("M 31");
        assert_eq!(m31.rank, 100);
        assert!(
            m31.aliases.iter().any(|a| a == "NGC224"),
            "Messier fold kept the NGC name"
        );
        assert!(entries.iter().any(|e| e.norm_key == "SH2155"));
        assert!(entries.iter().any(|e| e.norm_key == "NGC7000"));

        // The fold must not leave the NGC row behind as a rival candidate.
        assert!(
            !entries.iter().any(|e| e.norm_key == "NGC224"),
            "NGC 224 survived as a separate object and would compete with M 31"
        );
    }

    #[test]
    fn a_big_bright_object_wins_a_wide_field() {
        // M 31 (~3.3 deg) centred, with a 2' anonymous galaxy 0.3 deg away.
        let field = FieldGeometry {
            ra_deg: 10.68,
            dec_deg: 41.27,
            fov_w_deg: 3.0,
            fov_h_deg: 2.0,
        };
        let entries = vec![
            entry("M 31", 10.68, 41.27, Some(178.0), 100),
            entry("NGC 9999", 10.68, 41.57, Some(2.0), 60),
        ];
        let ranked = score_candidates(&field, &entries);
        assert_eq!(ranked[0].designation, "M 31");
        assert!(ranked[0].score > ranked[1].score * 2.0);
    }

    #[test]
    fn the_same_small_galaxy_wins_a_small_field() {
        // Size fit dominates: at 0.4 deg across, M 31 no longer fits the frame
        // even though its centre is still inside it.
        let field = FieldGeometry {
            ra_deg: 10.68,
            dec_deg: 41.27,
            fov_w_deg: 0.4,
            fov_h_deg: 0.3,
        };
        let entries = vec![
            entry("M 31", 10.68, 41.27, Some(178.0), 100),
            entry("NGC 9999", 10.68, 41.27, Some(9.0), 60),
        ];
        let ranked = score_candidates(&field, &entries);
        assert_eq!(ranked[0].designation, "NGC 9999");
    }

    #[test]
    fn an_object_past_the_short_edge_is_dropped() {
        let field = FieldGeometry {
            ra_deg: 0.0,
            dec_deg: 0.0,
            fov_w_deg: 2.0,
            fov_h_deg: 1.0,
        };
        let entries = vec![
            entry("Inside", 0.0, 0.2, Some(20.0), 60),
            entry("Outside", 0.0, 0.9, Some(20.0), 60),
        ];
        let ranked = score_candidates(&field, &entries);
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].designation, "Inside");
    }

    #[test]
    fn prominence_breaks_a_geometric_tie() {
        let field = FieldGeometry {
            ra_deg: 0.0,
            dec_deg: 0.0,
            fov_w_deg: 1.0,
            fov_h_deg: 1.0,
        };
        // Same size, same offset from centre, different prominence.
        let entries = vec![
            entry("LDN 1", 0.0, 0.1, Some(30.0), 40),
            entry("M 99", 0.0, -0.1, Some(30.0), 100),
        ];
        let ranked = score_candidates(&field, &entries);
        assert_eq!(ranked[0].designation, "M 99");
    }

    #[test]
    fn an_unknown_size_scores_between_a_good_fit_and_a_bad_one() {
        let field = FieldGeometry {
            ra_deg: 0.0,
            dec_deg: 0.0,
            fov_w_deg: 1.0,
            fov_h_deg: 1.0,
        };
        let fitted = score_candidates(&field, &[entry("A", 0.0, 0.0, Some(30.0), 100)])[0].score;
        let unknown = score_candidates(&field, &[entry("B", 0.0, 0.0, None, 100)])[0].score;
        let tiny = score_candidates(&field, &[entry("C", 0.0, 0.0, Some(0.3), 100)])[0].score;
        assert!(
            tiny < unknown && unknown < fitted,
            "{tiny} < {unknown} < {fitted}"
        );
    }

    #[test]
    fn cross_identifications_at_the_same_position_collapse() {
        let field = FieldGeometry {
            ra_deg: 0.0,
            dec_deg: 0.0,
            fov_w_deg: 1.0,
            fov_h_deg: 1.0,
        };
        let entries = vec![
            entry("M 42", 0.0, 0.0, Some(30.0), 100),
            entry("NGC 1976", 0.0, 0.0001, Some(30.0), 60),
        ];
        let ranked = score_candidates(&field, &entries);
        assert_eq!(ranked.len(), 1);
        assert_eq!(ranked[0].designation, "M 42");
    }

    #[test]
    fn an_empty_or_degenerate_field_yields_nothing() {
        let field = FieldGeometry {
            ra_deg: 0.0,
            dec_deg: 0.0,
            fov_w_deg: 1.0,
            fov_h_deg: 1.0,
        };
        assert!(score_candidates(&field, &[]).is_empty());

        let degenerate = FieldGeometry {
            fov_w_deg: 0.0,
            ..field
        };
        assert!(score_candidates(&degenerate, &[entry("A", 0.0, 0.0, Some(1.0), 100)]).is_empty());
    }

    #[tokio::test]
    async fn seeding_is_idempotent_and_searchable() {
        let db = Db::open_in_memory().await.unwrap();

        let written = seed(&db).await.unwrap();
        assert!(written > 10_000);
        // A second call is free: the version in meta already matches.
        assert_eq!(seed(&db).await.unwrap(), 0);

        let (count,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM dso_catalog")
            .fetch_one(&db.read)
            .await
            .unwrap();
        assert_eq!(count as usize, written);

        // Typing the NGC name of a Messier object finds the Messier object.
        let hit = find_by_name(&db.read, "NGC 224").await.unwrap().unwrap();
        assert_eq!(hit.designation, "M 31");

        // An exact key beats a longer prefix match.
        let results = search(&db.read, "M31", 10).await.unwrap();
        assert_eq!(results[0].designation, "M 31");

        // Common names are searchable, which is what the rename box needs.
        let results = search(&db.read, "andromeda", 10).await.unwrap();
        assert!(results.iter().any(|e| e.designation == "M 31"));

        assert!(search(&db.read, "  ", 10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn near_returns_the_objects_in_a_cone() {
        let db = Db::open_in_memory().await.unwrap();
        seed(&db).await.unwrap();

        // A 1-degree cone on M 31 contains it and its two Messier companions.
        let hits = near(&db.read, 10.6848, 41.2691, 1.0).await.unwrap();
        let names: Vec<&str> = hits.iter().map(|e| e.designation.as_str()).collect();
        assert!(names.contains(&"M 31"), "got {names:?}");
        assert!(names.contains(&"M 32"));
        assert!(names.contains(&"M 110"));

        // And nothing on the far side of the sky leaked in.
        for e in &hits {
            assert!(
                angle::separation_deg(10.6848, 41.2691, e.ra_j2000_deg, e.dec_j2000_deg) <= 1.0
            );
        }
    }
}
