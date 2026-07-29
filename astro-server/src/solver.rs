//! Plate solving with ASTAP.
//!
//! Only ever a fallback. A header that already carries a WCS is authoritative
//! and the solver is not run at all: the capture software solved the frame with
//! the mount's own pointing model and more context than we have.
//!
//! Two constraints shape everything here.
//!
//! **The FITS file is never modified.** ASTAP's `-update` would write the
//! solution back into the header, which is exactly what you want in a capture
//! pipeline and exactly what you must not do in a content-addressed library:
//! `frames.content_hash` is a blake3 of the bytes, the path derives from it
//! (`library::frame_path`) and so does the thumbnail cache
//! (`library::thumb_path`). Rewriting a header in place would silently break
//! deduplication and re-import detection. We ask for a sidecar and read that.
//!
//! **A missing solver is not an error.** The binary is a large optional
//! download. When it is absent every frame lands at `solve_state = 'skipped'`
//! and the rest of the application — header coordinates, catalogue
//! identification, suggestions — behaves exactly as it otherwise would.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};
use astro_core::{fits, headers};
use sqlx::Row;

use crate::AppState;
use crate::config::Config;

#[derive(Debug, Clone, PartialEq)]
pub struct Wcs {
    pub ra_j2000_deg: f64,
    pub dec_j2000_deg: f64,
    pub pixel_scale_asec: f64,
    pub rotation_deg: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SolveOutcome {
    Solved(Wcs),
    /// The solver ran and found nothing: too few stars, cloud, a bad seed.
    NotSolved,
    /// Never attempted, and correctly so.
    Skipped(&'static str),
    /// The solver could not be run, timed out, or produced something unreadable.
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct SolveRequest {
    pub fits_path: PathBuf,
    /// Rough pointing from the header, in degrees. `None` means a blind solve.
    pub seed_ra_deg: Option<f64>,
    pub seed_dec_deg: Option<f64>,
    /// Where the sidecar goes; ASTAP appends its own extensions.
    pub out_stem: PathBuf,
}

// ── Building the command ─────────────────────────────────────────────────────

/// Assemble ASTAP's arguments.
///
/// Split out from [`run`] so the two unit conversions that are easy to get wrong
/// can be asserted without the binary being installed: ASTAP takes right
/// ascension in **hours**, and declination as **south polar distance**
/// (`dec + 90`).
pub fn build_args(cfg: &Config, req: &SolveRequest) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-f".into(),
        req.fits_path.to_string_lossy().into_owned(),
        "-o".into(),
        req.out_stem.to_string_lossy().into_owned(),
        // Write a sidecar. Emphatically not `-update`.
        "-wcs".into(),
    ];

    if cfg.solve_downsample > 0 {
        args.push("-z".into());
        args.push(cfg.solve_downsample.to_string());
    }

    match (req.seed_ra_deg, req.seed_dec_deg) {
        (Some(ra), Some(dec)) => {
            args.push("-ra".into());
            args.push(format!("{:.6}", ra / 15.0));
            args.push("-spd".into());
            args.push(format!("{:.6}", dec + 90.0));
            args.push("-r".into());
            args.push(format!("{:.3}", cfg.solve_radius_deg));
        }
        _ => {
            // All-sky.
            args.push("-r".into());
            args.push("180".into());
        }
    }

    // 0 is ASTAP's "work the field size out yourself", and it is the only safe
    // answer. The obvious optimisation is to seed the field size from FOCALLEN
    // and XPIXSZ — but those are exactly the cards that are missing or wrong on
    // the frames that need solving in the first place, and a wrong seed does not
    // slow the solve down, it makes it fail outright. Measured on a 3-degree
    // field with a header claiming 0.57: seeded, no solution; auto, solved in
    // 0.8s and ASTAP reported the true scale.
    args.push("-fov".into());
    args.push("0".into());

    if let Some(dir) = &cfg.astap_index_dir {
        args.push("-d".into());
        args.push(dir.to_string_lossy().into_owned());
    }

    args
}

// ── Reading the result ───────────────────────────────────────────────────────

/// Parse an ASTAP `.wcs` or `.ini` sidecar.
///
/// The file is FITS-header-*shaped* but not a FITS header: it has no 2880-byte
/// blocking, so `fits::parse_header` rejects it. The cards are re-blocked here
/// and handed to the real parser, which means the CD-matrix handling, the
/// geometric-mean scale and the mirrored-solution case all come from
/// `headers::wcs_scale_and_rotation` and stay in exactly one place.
pub fn parse_wcs(text: &str) -> Option<Wcs> {
    let cards = split_cards(text);

    // A `.ini` reports failure explicitly rather than by omission.
    if let Some((_, v)) = cards.iter().find(|(k, _)| k == "PLTSOLVD") {
        if !v.trim().eq_ignore_ascii_case("T") {
            return None;
        }
    }

    // The mandatory cards are supplied here rather than taken from the sidecar:
    // a `.wcs` opens with `SIMPLE` but a `.ini` does not, and `parse_header`
    // rightly refuses anything that is not a conforming header. Only the WCS
    // keywords are read back, so overriding these three costs nothing.
    let mut pairs: Vec<(&str, &str)> = vec![("SIMPLE", "T"), ("BITPIX", "8"), ("NAXIS", "0")];
    pairs.extend(
        cards
            .iter()
            .filter(|(k, _)| !matches!(k.as_str(), "SIMPLE" | "BITPIX" | "NAXIS" | "END"))
            .map(|(k, v)| (k.as_str(), v.as_str())),
    );
    let header = fits::parse_header(&fits::build_header_blocks(&pairs)).ok()?;

    let ra = header.get_f64("CRVAL1")?;
    let dec = header.get_f64("CRVAL2")?;
    if !ra.is_finite() || !dec.is_finite() || !(-90.0..=90.0).contains(&dec) {
        return None;
    }

    let (scale, rotation) = headers::wcs_scale_and_rotation(&header);
    Some(Wcs {
        ra_j2000_deg: headers::normalize_ra(ra),
        dec_j2000_deg: dec,
        // A solution with no usable scale is not one we can act on: the plate
        // scale is what turns the solve into a field of view.
        pixel_scale_asec: scale?,
        rotation_deg: rotation,
    })
}

/// Split sidecar text into `(keyword, value)` pairs.
///
/// Both forms occur in the wild: newline-separated cards, and the FITS-native
/// 80-byte fixed records with no newlines at all.
fn split_cards(text: &str) -> Vec<(String, String)> {
    let has_newlines = text.contains('\n');
    let records: Vec<String> = if has_newlines {
        text.lines().map(str::to_string).collect()
    } else {
        text.as_bytes()
            .chunks(80)
            .map(|c| String::from_utf8_lossy(c).into_owned())
            .collect()
    };

    records
        .iter()
        .filter_map(|record| {
            let (key, rest) = record.split_once('=')?;
            let key = key.trim().to_uppercase();
            if key.is_empty() || key == "COMMENT" || key == "HISTORY" {
                return None;
            }
            // Strip a trailing FITS comment, but not a slash inside a string.
            let value = rest.trim();
            let value = if value.starts_with('\'') {
                value
            } else {
                value.split('/').next().unwrap_or(value)
            };
            Some((key, value.trim().to_string()))
        })
        .collect()
}

// ── Running it ───────────────────────────────────────────────────────────────

/// Invoke the solver and read back whatever it produced.
pub async fn run(cfg: &Config, req: &SolveRequest) -> SolveOutcome {
    let args = build_args(cfg, req);

    // `tokio::process`, not `spawn_blocking`: the timeout has to be able to kill
    // the child, and parking a blocking-pool thread for a minute per frame to
    // wait on a subprocess is pure waste.
    let child = tokio::process::Command::new(&cfg.astap_bin)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();

    let child = match child {
        Ok(c) => c,
        Err(e) => return SolveOutcome::Failed(format!("could not start {:?}: {e}", cfg.astap_bin)),
    };

    let output = match tokio::time::timeout(
        Duration::from_secs(cfg.solve_timeout_s),
        child.wait_with_output(),
    )
    .await
    {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => return SolveOutcome::Failed(format!("solver failed: {e}")),
        // kill_on_drop reaps the child when the future is dropped here.
        Err(_) => {
            return SolveOutcome::Failed(format!(
                "solver exceeded its {}s budget",
                cfg.solve_timeout_s
            ));
        }
    };

    // Read the sidecar before inspecting the exit code: ASTAP's status codes
    // vary between builds, but a `.wcs` on disk with a real CRVAL in it is
    // unambiguous.
    let outcome = match read_sidecar(&req.out_stem) {
        Some(wcs) => SolveOutcome::Solved(wcs),
        None if output.status.success() => {
            SolveOutcome::Failed("the solver reported success but wrote no solution".into())
        }
        None => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr.trim().lines().last().unwrap_or("").trim();
            if detail.is_empty() {
                SolveOutcome::NotSolved
            } else {
                tracing::debug!(detail, "solver did not find a solution");
                SolveOutcome::NotSolved
            }
        }
    };

    cleanup(&req.out_stem);
    outcome
}

fn read_sidecar(stem: &std::path::Path) -> Option<Wcs> {
    for ext in ["wcs", "ini"] {
        let path = stem.with_extension(ext);
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Some(wcs) = parse_wcs(&text) {
                return Some(wcs);
            }
        }
    }
    None
}

fn cleanup(stem: &std::path::Path) {
    for ext in ["wcs", "ini", "log"] {
        let _ = std::fs::remove_file(stem.with_extension(ext));
    }
}

// ── The one entry point ingest calls ─────────────────────────────────────────

/// Solve one frame if it needs it, and record the result.
///
/// Always leaves `solve_state` at something other than `pending`, so a frame is
/// never re-queued forever.
pub async fn maybe_solve(state: &AppState, frame_id: i64) -> Result<SolveOutcome> {
    let db = &state.db;

    let Some(row) = sqlx::query(
        "SELECT path, frame_type, coord_source, ra_j2000_deg, dec_j2000_deg,
                width_px, height_px, user_locked
         FROM frames WHERE id = ? AND deleted_at IS NULL",
    )
    .bind(frame_id)
    .fetch_optional(&db.read)
    .await?
    else {
        return Ok(SolveOutcome::Skipped("no such frame"));
    };

    let frame_type: String = row.get("frame_type");
    let coord_source: String = row.get("coord_source");

    let outcome = if frame_type != "light" {
        // There is nothing to solve on a dark.
        SolveOutcome::Skipped("not a light frame")
    } else if coord_source == "wcs" {
        // The header already carries a solve. It wins: whoever wrote it had the
        // mount's pointing model and the capture context, and re-solving could
        // only replace a good answer with a different one.
        SolveOutcome::Skipped("the header already carries a plate solve")
    } else if row.get::<i64, _>("user_locked") == 1 {
        SolveOutcome::Skipped("the frame's classification is user-locked")
    } else if !state.config.solve_enabled {
        SolveOutcome::Skipped("plate solving is disabled")
    } else if !state.config.solver_available() {
        SolveOutcome::Skipped("no solver binary is installed")
    } else {
        let seed_ra: Option<f64> = row.get("ra_j2000_deg");
        let seed_dec: Option<f64> = row.get("dec_j2000_deg");
        if seed_ra.is_none() && !state.config.solve_blind {
            SolveOutcome::Skipped("no pointing to seed from, and blind solving is off")
        } else {
            let dir = state.config.solve_dir();
            std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;

            let req = SolveRequest {
                fits_path: state.config.library_root.join(row.get::<String, _>("path")),
                seed_ra_deg: seed_ra,
                seed_dec_deg: seed_dec,
                out_stem: dir.join(frame_id.to_string()),
            };
            run(&state.config, &req).await
        }
    };

    match &outcome {
        SolveOutcome::Solved(wcs) => {
            let width: i64 = row.get("width_px");
            let height: i64 = row.get("height_px");
            let fov_w = wcs.pixel_scale_asec * width as f64 / 3600.0;
            let fov_h = wcs.pixel_scale_asec * height as f64 / 3600.0;

            // `coord_source` becomes 'wcs' because that is how much the
            // coordinates can now be trusted; `solver` records who produced them.
            sqlx::query(
                "UPDATE frames SET
                    ra_j2000_deg = ?, dec_j2000_deg = ?, coord_source = 'wcs',
                    pixel_scale_asec = ?, rotation_deg = COALESCE(?, rotation_deg),
                    fov_w_deg = ?, fov_h_deg = ?,
                    solver = 'astap', solve_state = 'ok',
                    solved_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
                 WHERE id = ? AND user_locked = 0",
            )
            .bind(wcs.ra_j2000_deg)
            .bind(wcs.dec_j2000_deg)
            .bind(wcs.pixel_scale_asec)
            .bind(wcs.rotation_deg)
            .bind(fov_w)
            .bind(fov_h)
            .bind(frame_id)
            .execute(&db.write)
            .await?;
            tracing::debug!(
                frame = frame_id,
                ra = wcs.ra_j2000_deg,
                dec = wcs.dec_j2000_deg,
                "plate solved"
            );
        }
        SolveOutcome::Skipped(why) => {
            // The header case is a success, not an absence: the frame has a
            // trustworthy WCS, it just did not need us to produce it.
            let (st, solver) = if coord_source == "wcs" {
                ("ok", Some("header"))
            } else {
                ("skipped", None)
            };
            sqlx::query(
                "UPDATE frames SET solve_state = ?, solver = COALESCE(solver, ?) WHERE id = ?",
            )
            .bind(st)
            .bind(solver)
            .bind(frame_id)
            .execute(&db.write)
            .await?;
            tracing::trace!(frame = frame_id, reason = why, "not solving");
        }
        SolveOutcome::NotSolved => {
            sqlx::query("UPDATE frames SET solve_state = 'failed' WHERE id = ?")
                .bind(frame_id)
                .execute(&db.write)
                .await?;
        }
        SolveOutcome::Failed(e) => {
            tracing::warn!(frame = frame_id, error = %e, "plate solving failed");
            sqlx::query("UPDATE frames SET solve_state = 'failed' WHERE id = ?")
                .bind(frame_id)
                .execute(&db.write)
                .await?;
        }
    }

    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn config(extra: &[&str]) -> Config {
        let mut argv = vec!["astro-server", "--library-root", "/tmp/lib"];
        argv.extend_from_slice(extra);
        Config::parse_from(argv)
    }

    fn request() -> SolveRequest {
        SolveRequest {
            fits_path: "/lib/data/lights/a.fits".into(),
            seed_ra_deg: Some(10.6847),
            seed_dec_deg: Some(41.2687),
            out_stem: "/lib/.staging/solve/7".into(),
        }
    }

    /// Verbatim `.wcs` output from ASTAP CLI 2026.07.16, solving a synthetic
    /// 3-degree field on M 31 built from Tycho-2 positions. Captured from a real
    /// run rather than written by hand, so a change in ASTAP's output shape
    /// fails here instead of in someone's library.
    const WCS_FIXTURE: &str = r#"SIMPLE  = T                                                                     BITPIX  =                    8                                                  NAXIS   =                    0                                                  BZERO   = 32768                                                                 BSCALE  = 1                                                                     IMAGETYP= 'LIGHT'                                                               EXPTIME = 300                                                                   DATE-OBS= '2026-01-15T22:00:00.000'                                             INSTRUME= 'SynthCam'                                                            CTYPE1  = 'RA---TAN'           / first parameter RA,    projection TANgential   CTYPE2  = 'DEC--TAN'           / second parameter DEC,  projection TANgential   CUNIT1  = 'deg     '           / Unit of coordinates                            EQUINOX =               2000.0 / Equinox of coordinates                         CRPIX1  =  5.005000000000E+002 / X of reference pixel                           CRPIX2  =  5.005000000000E+002 / Y of reference pixel                           CRVAL1  =  1.068714762981E+001 / RA of reference pixel (deg)                    CRVAL2  =  4.126793235667E+001 / DEC of reference pixel (deg)                   CDELT1  = -2.999914978353E-003 / X pixel size (deg)                             CDELT2  =  3.000025980771E-003 / Y pixel size (deg)                             CROTA1  =  2.000427611493E+001 / Image twist of X axis        (deg)             CROTA2  =  1.999571220860E+001 / Image twist of Y axis        (deg)             CD1_1   = -2.818921385229E-003 / CD matrix to convert (x,y) to (Ra, Dec)        CD1_2   = -1.026241736262E-003 / CD matrix to convert (x,y) to (Ra, Dec)        CD2_1   = -1.025858342494E-003 / CD matrix to convert (x,y) to (Ra, Dec)        CD2_2   =  2.819179055405E-003 / CD matrix to convert (x,y) to (Ra, Dec)        PLTSOLVD=                    T / Astrometric solved by ASTAP_CLI v2026.07.16.   COMMENT 7 Solved in 0.3 sec. Offset was 7.2".                                   COMMENT cmdline:./astap_cli -f field.fits -o solve -wcs -z 2 -ra 0.712313 -spd 1COMMENT 31.268700 -r 5.000 -fov 3.0 -d .                                        END                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                                             "#;

    /// The `.ini` ASTAP writes alongside it. Same solution, different shape:
    /// no `SIMPLE`, no comments, no padding.
    const INI_FIXTURE: &str = r#"PLTSOLVD=T
CRPIX1= 5.0050000000000000E+002
CRPIX2= 5.0050000000000000E+002
CRVAL1= 1.0687147629810784E+001
CRVAL2= 4.1267932356671345E+001
CDELT1=-2.9999149783531448E-003
CDELT2= 3.0000259807708499E-003
CROTA1= 2.0004276114930455E+001
CROTA2= 1.9995712208599397E+001
CD1_1=-2.8189213852288417E-003
CD1_2=-1.0262417362624939E-003
CD2_1=-1.0258583424943011E-003
CD2_2= 2.8191790554051273E-003
CMDLINE=./astap_cli -f field.fits -o solve -wcs -z 2 -ra 0.712313 -spd 131.268700 -r 5.000 -fov 3.0 -d ."#;

    #[test]
    fn a_solved_sidecar_yields_coordinates_scale_and_rotation() {
        let wcs = parse_wcs(WCS_FIXTURE).expect("a solved sidecar parses");

        // The field was built on M 31; ASTAP landed 7.2" away, which is the
        // solve's own residual and not our parsing.
        assert!(
            (wcs.ra_j2000_deg - 10.6847).abs() < 0.01,
            "ra {}",
            wcs.ra_j2000_deg
        );
        assert!(
            (wcs.dec_j2000_deg - 41.2687).abs() < 0.01,
            "dec {}",
            wcs.dec_j2000_deg
        );

        // 3e-3 deg/px is 10.8"/px, and the CD matrix carries the 20-degree twist.
        assert!(
            (wcs.pixel_scale_asec - 10.8).abs() < 0.05,
            "scale {}",
            wcs.pixel_scale_asec
        );
        assert!(wcs.rotation_deg.is_some());
    }

    #[test]
    fn the_ini_form_gives_the_same_solution_as_the_wcs_form() {
        // ASTAP writes both for every solve. They differ in shape — the .ini is
        // newline-separated with no SIMPLE card and no comments — and
        // `read_sidecar` will take whichever it finds first, so they had better
        // agree.
        let from_wcs = parse_wcs(WCS_FIXTURE).expect("wcs");
        let from_ini = parse_wcs(INI_FIXTURE).expect("ini");
        assert!((from_wcs.ra_j2000_deg - from_ini.ra_j2000_deg).abs() < 1e-9);
        assert!((from_wcs.dec_j2000_deg - from_ini.dec_j2000_deg).abs() < 1e-9);
        assert!((from_wcs.pixel_scale_asec - from_ini.pixel_scale_asec).abs() < 1e-9);
        // Not bit-identical: the .ini carries more significant digits than the
        // .wcs, so the two agree to about a milli-arcsecond of twist.
        let (a, b) = (
            from_wcs.rotation_deg.unwrap(),
            from_ini.rotation_deg.unwrap(),
        );
        assert!((a - b).abs() < 1e-6, "{a} vs {b}");
    }

    #[test]
    fn a_failed_solve_is_not_a_solution() {
        // What ASTAP writes when it gives up: the coordinates are still there
        // from the seed, and only PLTSOLVD says they mean nothing.
        assert_eq!(
            parse_wcs(&INI_FIXTURE.replace("PLTSOLVD=T", "PLTSOLVD=F")),
            None
        );
    }

    #[test]
    fn the_older_cdelt_and_crota_form_still_solves() {
        // No CD matrix at all. Reusing headers::wcs_scale_and_rotation is what
        // buys this for free.
        let text = "\
CRVAL1  =    10.68470000000000
CRVAL2  =    41.26870000000000
CDELT1  =  -3.6111111111E-004
CDELT2  =   3.6111111111E-004
CROTA2  =              12.5000
PLTSOLVD=                    T
END
";
        let wcs = parse_wcs(text).expect("CDELT form parses");
        assert!((wcs.pixel_scale_asec - 1.3).abs() < 0.01);
        assert_eq!(wcs.rotation_deg, Some(12.5));
    }

    #[test]
    fn a_sidecar_without_a_position_is_not_a_solution() {
        assert_eq!(parse_wcs(""), None);
        assert_eq!(parse_wcs("PLTSOLVD=  T\nEND\n"), None);
        // A position with no scale cannot become a field of view.
        assert_eq!(parse_wcs("CRVAL1 = 10.0\nCRVAL2 = 41.0\nEND\n"), None);
    }

    #[test]
    fn a_seeded_solve_converts_ra_to_hours_and_dec_to_polar_distance() {
        let args = build_args(&config(&[]), &request());
        let at = |flag: &str| {
            args.iter()
                .position(|a| a == flag)
                .map(|i| args[i + 1].clone())
        };

        assert_eq!(at("-ra"), Some("0.712313".into()), "10.6847 deg / 15");
        assert_eq!(at("-spd"), Some("131.268700".into()), "41.2687 + 90");
        assert_eq!(at("-r"), Some("5.000".into()));
        assert_eq!(at("-z"), Some("2".into()));
        assert!(args.contains(&"-wcs".to_string()));
    }

    #[test]
    fn the_solver_is_never_asked_to_rewrite_the_file() {
        // `-update` would edit the FITS header in place, changing the bytes the
        // library's content hash, its path and its thumbnail cache all key on.
        for cfg in [config(&[]), config(&["--solve-blind", "true"])] {
            let args = build_args(&cfg, &request());
            assert!(!args.iter().any(|a| a == "-update"), "got {args:?}");
        }
    }

    #[test]
    fn a_blind_solve_searches_the_whole_sky_from_no_seed() {
        let req = SolveRequest {
            seed_ra_deg: None,
            seed_dec_deg: None,
            ..request()
        };
        let args = build_args(&config(&[]), &req);
        assert!(!args.iter().any(|a| a == "-ra"));
        assert!(!args.iter().any(|a| a == "-spd"));
        let r = args.iter().position(|a| a == "-r").map(|i| &args[i + 1]);
        assert_eq!(r.map(String::as_str), Some("180"));
        let fov = args.iter().position(|a| a == "-fov").map(|i| &args[i + 1]);
        assert_eq!(fov.map(String::as_str), Some("0"));
    }

    #[test]
    fn the_index_directory_is_passed_only_when_configured() {
        let args = build_args(&config(&[]), &request());
        assert!(!args.iter().any(|a| a == "-d"));

        let args = build_args(&config(&["--astap-index-dir", "/opt/astap"]), &request());
        let d = args.iter().position(|a| a == "-d").map(|i| &args[i + 1]);
        assert_eq!(d.map(String::as_str), Some("/opt/astap"));
    }

    #[test]
    fn a_missing_binary_is_reported_rather_than_panicking() {
        let cfg = config(&["--astap-bin", "/nonexistent/astap_cli"]);
        assert!(!cfg.solver_available());
    }

    /// Run against a real ASTAP install:
    /// `ASTRO_ASTAP_BIN=… cargo test -p astro-server -- --ignored solves_a_real_frame`
    #[tokio::test]
    #[ignore = "needs an ASTAP install and a solvable frame"]
    async fn solves_a_real_frame() {
        let bin = std::env::var("ASTRO_ASTAP_BIN").expect("set ASTRO_ASTAP_BIN");
        let frame = std::env::var("ASTRO_TEST_FRAME").expect("set ASTRO_TEST_FRAME");
        let cfg = config(&["--astap-bin", &bin]);
        let dir = tempfile::tempdir().unwrap();

        let outcome = run(
            &cfg,
            &SolveRequest {
                fits_path: frame.into(),
                seed_ra_deg: None,
                seed_dec_deg: None,
                out_stem: dir.path().join("solve"),
            },
        )
        .await;
        assert!(matches!(outcome, SolveOutcome::Solved(_)), "{outcome:?}");
    }
}
