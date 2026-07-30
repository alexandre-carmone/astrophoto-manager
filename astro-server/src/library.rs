//! The managed directory tree: where a frame's file goes, and how it gets there
//! safely.
//!
//! # Layout
//!
//! ```text
//! <library_root>/
//! ├── library.db
//! ├── .staging/                       same-filesystem landing zone
//! ├── quarantine/<job>/…              materialized but later failed
//! ├── thumbs/<ab>/<hash>.jpg          fanned out by the first two hex chars
//! └── data/
//!     └── sessions/<id>/
//!         ├── lights/<target>/p<NN>/<train>/<filter>/…
//!         ├── flats/<train>/<filter>/…
//!         ├── darkflats/<train>/<filter>/…
//!         ├── darks/<camera>/<sig>/<exp>s[_<temp>C]/…
//!         ├── bias/<camera>/<sig>/…
//!         ├── masters/{dark,bias,flat,darkflat}/<camera-or-train>/…
//!         └── calibrated/lights/<target>/p<NN>/<train>/<filter>/…
//! ```
//!
//! Every acquired frame lives under the session it was shot in — one night, one
//! directory, calibration included. That makes a session a self-contained unit
//! on disk: it can be copied to a stacking machine, archived or handed to
//! somebody else whole, and what a night actually produced is legible from the
//! tree without opening the database. The session already fixes the night, so
//! no date repeats further down the path.
//!
//! The directory is the session id and nothing else. A night and a site are
//! things you retype — a date entered a day off, a site renamed — and anything
//! editable in the directory name would turn a metadata correction into a bulk
//! move of every file the session owns. The id never changes, so the only thing
//! that relocates a frame is being reassigned to a different session, which is
//! genuinely a different place for it to live.
//!
//! Masters are no longer the exception they were. They used to live in a shared
//! `data/masters/` tree because one master dark was built from, and used by, many
//! sessions — but calibration is session-owned since migration `0011`, so a
//! master belongs to exactly the session it was built in and is filed inside it.
//! Another session that wants it gets a *copy*, which is its own file under its
//! own session. That is what makes a session directory the complete unit this
//! layout claims it is.
//!
//! `calibrated/` is a subtree of the session, holding a copy of the session's own
//! light tree. **A calibrated light never replaces the light it came from**: the
//! original FITS is never modified — `content_hash` → [`frame_path`] →
//! [`thumb_path`] all key on its bytes — so calibration adds a second file and
//! leaves the first exactly as imported. Keeping the two in separate subtrees
//! that mirror each other folder for folder means a `diff -qr lights calibrated`
//! answers "what have I calibrated so far", and nothing derived is ever mixed in
//! with what came off the camera.
//!
//! It lives inside the session, like everything else, so deleting, archiving or
//! handing over a night takes its calibrated output with it. (It used to be a
//! parallel `data/calibrated/sessions/<id>/` tree, back when `data/masters/` was
//! shared and a session directory was not the whole story.)

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

/// Extensions we consider during a scan. `.fz` is included so the ingest can
/// give a clear "decompress this first" error rather than skipping it silently.
pub const FITS_EXTENSIONS: &[&str] = &["fits", "fit", "fts", "fz"];

/// Descriptive fields a canonical path is built from.
#[derive(Debug, Clone)]
pub struct PathParts {
    pub frame_type: astro_core::model::FrameType,
    pub target: Option<String>,
    pub panel_index: Option<i64>,
    /// The session this frame belongs to. Every path starts from it, so a frame
    /// reassigned to another session is a frame that has to move — and it is
    /// the only edit that moves one.
    pub session_id: Option<i64>,
    pub train: Option<String>,
    pub filter: Option<String>,
    pub camera: String,
    pub bin_x: i64,
    pub bin_y: i64,
    pub gain: Option<i64>,
    pub offset_adu: Option<i64>,
    pub readout_mode: Option<String>,
    pub exposure_s: f64,
    pub set_temp_c: Option<f64>,
    /// UTC observation timestamp, used for the filename prefix.
    pub date_obs_utc: String,
    pub content_hash: String,
}

/// Build the library-relative path for a frame.
///
/// Deterministic: the same frame always resolves to the same path, which is what
/// makes re-import a no-op and makes a torn import recoverable.
pub fn frame_path(p: &PathParts) -> PathBuf {
    use astro_core::model::FrameType;

    let stamp = timestamp_slug(&p.date_obs_utc);
    let hash8 = &p.content_hash[..8.min(p.content_hash.len())];

    let mut path = PathBuf::from("data").join("sessions").join(session_dir(p));
    match p.frame_type {
        FrameType::Light => {
            path.push("lights");
            path.push(slug(p.target.as_deref().unwrap_or("unsorted")));
            path.push(format!("p{:02}", p.panel_index.unwrap_or(0)));
            path.push(slug(p.train.as_deref().unwrap_or("unknown-train")));
            path.push(slug(p.filter.as_deref().unwrap_or("none")));
            path.push(format!(
                "{stamp}_{}_{}_{hash8}.fits",
                exposure_slug(p.exposure_s),
                gain_slug(p.gain)
            ));
        }
        FrameType::Flat | FrameType::DarkFlat => {
            path.push(if p.frame_type == FrameType::Flat {
                "flats"
            } else {
                "darkflats"
            });
            path.push(slug(p.train.as_deref().unwrap_or("unknown-train")));
            path.push(slug(p.filter.as_deref().unwrap_or("none")));
            path.push(format!(
                "{stamp}_{}_b{}x{}_{hash8}.fits",
                exposure_slug(p.exposure_s),
                p.bin_x,
                p.bin_y
            ));
        }
        FrameType::Dark => {
            path.push("darks");
            path.push(slug(&p.camera));
            path.push(signature_slug(p));
            // The set point still names the directory when there is one: two
            // exposure-matched darks at different temperatures are different
            // calibration material, and the tree should say so.
            path.push(match p.set_temp_c {
                Some(t) => format!("{}_{}C", exposure_slug(p.exposure_s), temp_slug(t)),
                None => exposure_slug(p.exposure_s),
            });
            path.push(format!("{stamp}_{hash8}.fits"));
        }
        FrameType::Bias => {
            path.push("bias");
            path.push(slug(&p.camera));
            path.push(signature_slug(p));
            path.push(format!("{stamp}_{hash8}.fits"));
        }
    }
    path
}

/// The directory name for a session: its id, and nothing that can be retyped.
///
/// See the module docs — the id is the whole point. What the session *is* (its
/// night, its site, its name) lives in the database, where correcting it costs
/// an `UPDATE` rather than a walk over every file the session owns.
pub fn session_dir(p: &PathParts) -> String {
    match p.session_id {
        Some(id) => id.to_string(),
        // Nothing in the pipeline files a frame without a session, but a path
        // helper that can panic or collide on one is worse than a bucket.
        None => "unassigned".to_string(),
    }
}

/// Where a master calibration file is filed: inside the session that owns it.
///
/// Masters used to be the one exception to "everything lives under its session",
/// because one master dark was built from and used by many nights and so belonged
/// to none of them. Since `0011` that is no longer true — a master serves the
/// session it was built in, and another session gets its own *copy* — so the
/// exception is gone and a session directory is now genuinely everything that
/// session owns, masters included. Exporting, archiving or handing over a night
/// needs no special case for them.
///
/// `session_id` is `None` only for a pre-migration master whose session could not
/// be recovered. Those go to an `unassigned/` bucket rather than panicking or
/// colliding, the same choice [`session_dir`] makes for frames.
pub fn master_path(
    session_id: Option<i64>,
    master_type: astro_core::model::CalibRole,
    camera_or_train: &str,
    detail: &str,
    content_hash: &str,
) -> PathBuf {
    let hash8 = &content_hash[..8.min(content_hash.len())];
    PathBuf::from("data")
        .join("sessions")
        .join(match session_id {
            Some(id) => id.to_string(),
            None => "unassigned".to_string(),
        })
        .join("masters")
        .join(master_type.as_str())
        .join(slug(camera_or_train))
        .join(format!(
            "master_{}_{}_{hash8}.fits",
            master_type,
            slug(detail)
        ))
}

/// Where a calibrated light is filed: under its session, beside the lights it was
/// derived from, never on top of them.
///
/// Mirrors [`frame_path`]'s light branch exactly, one level down under the
/// session's `calibrated/`, so the two trees line up folder for folder. The `_cal`
/// marker in the filename means a file that escapes into a stacking tool's
/// import folder is still identifiable as ours and as derived.
///
/// `content_hash` here is the *calibrated* file's hash, not the source frame's:
/// two different calibrations of the same light are two different files, which
/// is what lets a recalibration supersede rather than overwrite.
pub fn calibrated_path(p: &PathParts, content_hash: &str) -> PathBuf {
    let stamp = timestamp_slug(&p.date_obs_utc);
    let hash8 = &content_hash[..8.min(content_hash.len())];

    PathBuf::from("data")
        .join("sessions")
        .join(session_dir(p))
        .join("calibrated")
        .join("lights")
        .join(slug(p.target.as_deref().unwrap_or("unsorted")))
        .join(format!("p{:02}", p.panel_index.unwrap_or(0)))
        .join(slug(p.train.as_deref().unwrap_or("unknown-train")))
        .join(slug(p.filter.as_deref().unwrap_or("none")))
        .join(format!(
            "{stamp}_{}_{}_cal_{hash8}.fits",
            exposure_slug(p.exposure_s),
            gain_slug(p.gain)
        ))
}

/// Thumbnail path, fanned out by the first two hex characters of the hash so no
/// single directory accumulates tens of thousands of entries.
pub fn thumb_path(content_hash: &str) -> PathBuf {
    let prefix = &content_hash[..2.min(content_hash.len())];
    PathBuf::from("thumbs")
        .join(prefix)
        .join(format!("{content_hash}.jpg"))
}

/// Move an already-filed frame to the path its current classification implies.
///
/// Correcting a frame's target, panel, filter, train or session changes where
/// [`frame_path`] says it belongs, and leaving the file where it was would make
/// the tree disagree with the database — the one thing the deterministic layout
/// exists to prevent. Both are on the same filesystem by construction, so the
/// rename is atomic and there is no window where the file is in neither place.
///
/// Returns `false` when nothing needed doing.
pub fn relocate(root: &Path, old_relative: &str, new_relative: &Path) -> Result<bool> {
    if Path::new(old_relative) == new_relative {
        return Ok(false);
    }
    let from = root.join(old_relative);
    let to = root.join(new_relative);
    if !from.exists() {
        bail!("{} is not where the library says it is", old_relative);
    }
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    fs::rename(&from, &to)
        .with_context(|| format!("moving {} to {}", from.display(), to.display()))?;
    prune_empty_parents(root, old_relative);
    tracing::debug!(from = old_relative, to = %new_relative.display(), "moved a file inside the library");
    Ok(true)
}

/// Remove the directories a departed file leaves behind, up to but never
/// including `data/`.
///
/// The tree's shape is its documentation — `lights/<target>/p02/<night>/…` says
/// what is in it at a glance — and empty branches that outlive their frames make
/// it lie: a target directory holding nothing reads as a target you shot and
/// lost. Stops at the first non-empty parent, and treats every failure as
/// "somebody else is using it", which is the safe reading.
pub fn prune_empty_parents(root: &Path, relative: &str) {
    let data = root.join("data");
    let mut dir = root.join(relative);
    while dir.pop() {
        if !dir.starts_with(&data) || dir == data {
            return;
        }
        if fs::remove_dir(&dir).is_err() {
            return;
        }
    }
}

// ── Slugs ────────────────────────────────────────────────────────────────────

/// Lowercase ASCII, non-alphanumerics collapsed to a single `-`, capped at 48
/// characters so no path component approaches a filesystem limit.
pub fn slug(input: &str) -> String {
    let ascii = deunicode::deunicode(input).to_ascii_lowercase();
    let mut out = String::with_capacity(ascii.len());
    let mut last_dash = true; // suppresses a leading dash
    for ch in ascii.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out.truncate(48);
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        out.push_str("unnamed");
    }
    out
}

/// The acquisition-settings component of a calibration path.
fn signature_slug(p: &PathParts) -> String {
    let mut s = format!(
        "b{}x{}_g{}_o{}",
        p.bin_x,
        p.bin_y,
        p.gain.map(|g| g.to_string()).unwrap_or_else(|| "x".into()),
        p.offset_adu
            .map(|o| o.to_string())
            .unwrap_or_else(|| "x".into())
    );
    if let Some(mode) = &p.readout_mode {
        s.push('_');
        s.push_str(&slug(mode));
    }
    s
}

/// `300s`, `1s5` for fractional, `0s001` for sub-second bias exposures. A `.` in
/// a path component is legal but reads like an extension, so it becomes `s`.
fn exposure_slug(seconds: f64) -> String {
    if seconds >= 1.0 && (seconds - seconds.round()).abs() < 1e-6 {
        format!("{}s", seconds.round() as i64)
    } else {
        let whole = seconds.trunc() as i64;
        let frac = ((seconds - seconds.trunc()) * 1000.0).round() as i64;
        format!("{whole}s{frac:03}")
    }
}

/// `-10C` becomes `m10`, `+5C` becomes `p5`: a leading `-` in a path component
/// is legal but trips up enough command-line tools to be worth avoiding.
fn temp_slug(celsius: f64) -> String {
    let rounded = celsius.round() as i64;
    if rounded < 0 {
        format!("m{}", -rounded)
    } else {
        format!("p{rounded}")
    }
}

fn gain_slug(gain: Option<i64>) -> String {
    match gain {
        Some(g) => format!("g{g}"),
        None => "gx".to_string(),
    }
}

/// `2026-07-25T22:14:03.250Z` becomes `20260725-221403`.
fn timestamp_slug(iso: &str) -> String {
    let digits: String = iso.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() >= 14 {
        format!("{}-{}", &digits[..8], &digits[8..14])
    } else {
        format!("{:0<8}-000000", &digits)
    }
}

// ── Materializing files ──────────────────────────────────────────────────────

/// Outcome of moving a file into the library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Materialized {
    /// The file was copied (or renamed) into place.
    Placed,
    /// A file with the same content was already at the destination, so nothing
    /// was written. Makes retrying an interrupted import a no-op.
    AlreadyPresent,
}

/// Copy `source` into the library at `relative_dest`, verifying the content hash
/// before the file is visible at its final path.
///
/// The sequence is: write into `.staging`, fsync, re-hash, compare, then rename.
/// The rename is atomic within a filesystem, so a reader never observes a
/// partially written frame at a path the database believes in.
///
/// `delete_source` is opt-in per import job and honoured only after the
/// destination has been verified — deleting a user's original because we
/// *believe* we copied it correctly is not good enough.
pub fn materialize(
    library_root: &Path,
    staging_dir: &Path,
    source: &Path,
    relative_dest: &Path,
    expected_hash: &str,
    delete_source: bool,
) -> Result<Materialized> {
    let dest = library_root.join(relative_dest);

    if dest.exists() {
        // Re-import of something already in place. The hash is in the path, so
        // an existing file is almost certainly identical, but verify rather than
        // assume before reporting success.
        let actual = hash_file(&dest)?;
        if actual == expected_hash {
            if delete_source && source != dest {
                fs::remove_file(source).ok();
            }
            return Ok(Materialized::AlreadyPresent);
        }
        bail!(
            "{} already exists with different content (have {}, expected {})",
            dest.display(),
            &actual[..16.min(actual.len())],
            &expected_hash[..16.min(expected_hash.len())]
        );
    }

    fs::create_dir_all(staging_dir)
        .with_context(|| format!("creating staging directory {}", staging_dir.display()))?;
    let staged = staging_dir.join(format!("{}.part", uuid::Uuid::new_v4()));

    // Copy rather than rename into staging: the source may be on a different
    // filesystem (a USB stick, a NAS mount), where rename would fail with EXDEV.
    let copy_result = (|| -> Result<()> {
        fs::copy(source, &staged)
            .with_context(|| format!("copying {} to staging", source.display()))?;
        // fsync the file so the verification below reads what is actually on
        // disk rather than what the page cache remembers.
        let f = fs::File::open(&staged)?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(e) = copy_result {
        fs::remove_file(&staged).ok();
        return Err(e);
    }

    let actual = hash_file(&staged)?;
    if actual != expected_hash {
        fs::remove_file(&staged).ok();
        bail!(
            "copy of {} does not match its hash — the source may have changed mid-import",
            source.display()
        );
    }

    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    fs::rename(&staged, &dest)
        .with_context(|| format!("moving staged file into place at {}", dest.display()))?;

    if delete_source {
        fs::remove_file(source).ok();
    }
    tracing::debug!(path = %relative_dest.display(), "filed a frame");
    Ok(Materialized::Placed)
}

/// Move a file that made it into the tree but whose import later failed.
///
/// It goes to `quarantine/<job_id>/` rather than being deleted: a file the user
/// handed us is never thrown away just because our pipeline had a bad day.
pub fn quarantine(library_root: &Path, job_id: i64, relative_path: &Path) -> Result<PathBuf> {
    let from = library_root.join(relative_path);
    if !from.exists() {
        return Ok(from);
    }
    let to = library_root
        .join("quarantine")
        .join(job_id.to_string())
        .join(relative_path);
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(&from, &to).with_context(|| format!("quarantining {}", from.display()))?;
    tracing::warn!(job_id, path = %relative_path.display(), "quarantined a file after a failed import");
    Ok(to)
}

/// Write bytes to a library-relative path atomically (staging + rename).
pub fn write_atomic(library_root: &Path, relative: &Path, bytes: &[u8]) -> Result<()> {
    let dest = library_root.join(relative);
    let parent = dest
        .parent()
        .ok_or_else(|| anyhow::anyhow!("{} has no parent directory", dest.display()))?;
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".{}.part", uuid::Uuid::new_v4()));
    {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, &dest)?;
    Ok(())
}

/// BLAKE3 of a whole file, streamed.
///
/// BLAKE3 rather than SHA-256 because every byte of every file is hashed on
/// every scan and it is several times faster; the choice is not
/// security-sensitive, it is a content identity.
pub fn hash_file(path: &Path) -> Result<String> {
    let mut file =
        fs::File::open(path).with_context(|| format!("opening {} for hashing", path.display()))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// Whether a path looks like a FITS file we should consider.
pub fn is_fits_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| FITS_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use astro_core::model::FrameType;

    fn parts(frame_type: FrameType) -> PathParts {
        PathParts {
            frame_type,
            target: Some("M 31".into()),
            panel_index: Some(0),
            session_id: Some(12),
            train: Some("Esprit100 + ASI2600MM".into()),
            filter: Some("Ha".into()),
            camera: "ZWO ASI2600MM Pro".into(),
            bin_x: 1,
            bin_y: 1,
            gain: Some(100),
            offset_adu: Some(30),
            readout_mode: None,
            exposure_s: 300.0,
            set_temp_c: Some(-10.0),
            date_obs_utc: "2026-07-25T22:14:03.250Z".into(),
            content_hash: "abcdef0123456789".repeat(4),
        }
    }

    #[test]
    fn every_frame_type_lives_under_its_session() {
        // The whole point of the layout: one night is one directory, whatever
        // was shot that night.
        for ty in [
            FrameType::Light,
            FrameType::Flat,
            FrameType::DarkFlat,
            FrameType::Dark,
            FrameType::Bias,
        ] {
            let path = frame_path(&parts(ty));
            assert!(
                path.starts_with("data/sessions/12/"),
                "{ty:?} went to {path:?}"
            );
        }
    }

    #[test]
    fn light_paths_group_by_target_panel_train_and_filter() {
        // No date component below the session directory: the session already
        // says which night this is.
        let p = frame_path(&parts(FrameType::Light));
        assert_eq!(
            p.to_str().unwrap(),
            "data/sessions/12/lights/m-31/p00/esprit100-asi2600mm/ha/\
             20260725-221403_300s_g100_abcdef01.fits"
        );
    }

    #[test]
    fn the_session_directory_is_the_id_alone() {
        // Retyping a session's night, site or name must not move a single file:
        // that is the whole reason the id is the only thing in the name.
        let p = parts(FrameType::Light);
        assert_eq!(session_dir(&p), "12");
        let mut other = parts(FrameType::Light);
        other.session_id = Some(13);
        assert_ne!(session_dir(&p), session_dir(&other));
    }

    #[test]
    fn a_frame_with_no_session_still_gets_a_stable_directory() {
        let mut p = parts(FrameType::Light);
        p.session_id = None;
        assert_eq!(session_dir(&p), "unassigned");
    }

    #[test]
    fn masters_live_inside_the_session_that_owns_them() {
        let hash = "abcdef0123456789".repeat(4);
        let p = master_path(
            Some(12),
            astro_core::model::CalibRole::Dark,
            "ZWO ASI2600MM Pro",
            "300s -10C",
            &hash,
        );
        assert_eq!(
            p.to_str().unwrap(),
            "data/sessions/12/masters/dark/zwo-asi2600mm-pro/master_dark_300s-10c_abcdef01.fits"
        );

        // Only a pre-migration master reaches this branch; it must still produce a
        // path rather than panic.
        let orphan = master_path(
            None,
            astro_core::model::CalibRole::Bias,
            "ZWO ASI2600MM Pro",
            "b1x1",
            &hash,
        );
        assert!(
            orphan.starts_with("data/sessions/unassigned/masters"),
            "{orphan:?}"
        );
    }

    #[test]
    fn calibrated_lights_mirror_the_light_tree_inside_the_session() {
        // Folder for folder the same as `frame_path`'s light branch, one level
        // down under the session's own `calibrated/`: the point is that the two
        // trees can be compared directly, and that the session holds both.
        let parts = parts(FrameType::Light);
        let out_hash = "9876543210fedcba".repeat(4);
        let calibrated = calibrated_path(&parts, &out_hash);
        let original = frame_path(&parts);

        assert_eq!(
            calibrated.to_str().unwrap(),
            "data/sessions/12/calibrated/lights/m-31/p00/esprit100-asi2600mm/ha/\
             20260725-221403_300s_g100_cal_98765432.fits"
        );
        // Same directory structure below the two roots.
        assert_eq!(
            calibrated
                .strip_prefix("data/sessions/12/calibrated")
                .unwrap()
                .parent(),
            original.strip_prefix("data/sessions/12").unwrap().parent()
        );
        // And the original is untouched by any of this: a calibrated light is an
        // additional file, never a replacement.
        assert_ne!(calibrated, original);
        // The output is named by its *own* hash, not the source frame's, which is
        // what lets a recalibration coexist with what it supersedes.
        assert!(!calibrated.to_str().unwrap().contains("abcdef01"));
    }

    #[test]
    fn darks_are_filed_under_the_session_by_camera_and_signature() {
        let p = frame_path(&parts(FrameType::Dark));
        assert_eq!(
            p.to_str().unwrap(),
            "data/sessions/12/darks/zwo-asi2600mm-pro/b1x1_g100_o30/300s_m10C/\
             20260725-221403_abcdef01.fits"
        );
    }

    #[test]
    fn a_dark_with_no_set_point_drops_the_temperature_component() {
        // Uncooled cameras report no set point; the exposure directory must not
        // grow an empty or misleading temperature for them.
        let mut p = parts(FrameType::Dark);
        p.set_temp_c = None;
        let path = frame_path(&p);
        assert!(
            path.to_str().unwrap().ends_with(
                "darks/zwo-asi2600mm-pro/b1x1_g100_o30/300s/20260725-221403_abcdef01.fits"
            ),
            "{path:?}"
        );
    }

    #[test]
    fn readout_mode_appears_in_the_calibration_signature_directory() {
        let mut p = parts(FrameType::Bias);
        p.readout_mode = Some("High Gain".into());
        p.exposure_s = 0.001;
        let path = frame_path(&p);
        assert!(
            path.to_str().unwrap().contains("b1x1_g100_o30_high-gain"),
            "{path:?}"
        );
    }

    #[test]
    fn flats_are_filed_by_date_train_and_filter_not_by_target() {
        // Flats belong to the optics, not to the object, so a target must never
        // appear in their path.
        let p = frame_path(&parts(FrameType::Flat));
        let s = p.to_str().unwrap();
        assert!(
            s.starts_with("data/sessions/12/flats/esprit100-asi2600mm/ha/"),
            "{s}"
        );
        assert!(!s.contains("m-31"), "{s}");
    }

    #[test]
    fn sub_second_exposures_do_not_produce_a_dot_in_the_path() {
        let mut p = parts(FrameType::Bias);
        p.exposure_s = 0.001;
        let path = frame_path(&p);
        assert!(!path.to_str().unwrap().contains('.') || path.extension().is_some());
        assert_eq!(exposure_slug(0.001), "0s001");
        assert_eq!(exposure_slug(1.5), "1s500");
        assert_eq!(exposure_slug(300.0), "300s");
    }

    #[test]
    fn missing_target_and_filter_fall_back_rather_than_producing_an_empty_component() {
        let mut p = parts(FrameType::Light);
        p.target = None;
        p.filter = None;
        p.train = None;
        let path = frame_path(&p);
        assert_eq!(
            path.to_str().unwrap(),
            "data/sessions/12/lights/unsorted/p00/unknown-train/none/\
             20260725-221403_300s_g100_abcdef01.fits"
        );
    }

    #[test]
    fn mosaic_panels_get_their_own_directory() {
        let mut p = parts(FrameType::Light);
        p.panel_index = Some(3);
        assert!(frame_path(&p).to_str().unwrap().contains("/p03/"));
    }

    #[test]
    fn slugs_are_ascii_lowercase_and_never_empty() {
        assert_eq!(slug("M 31 — Andromède"), "m-31-andromede");
        assert_eq!(slug("Ha 3nm / 2\""), "ha-3nm-2");
        assert_eq!(slug("///"), "unnamed");
        assert_eq!(slug(""), "unnamed");
        assert_eq!(slug("---leading and trailing---"), "leading-and-trailing");
        assert!(slug(&"x".repeat(200)).len() <= 48);
    }

    #[test]
    fn temperature_slugs_avoid_a_leading_minus() {
        assert_eq!(temp_slug(-10.0), "m10");
        assert_eq!(temp_slug(-9.6), "m10");
        assert_eq!(temp_slug(5.0), "p5");
        assert_eq!(temp_slug(0.0), "p0");
    }

    #[test]
    fn thumbnails_fan_out_by_hash_prefix() {
        let p = thumb_path("abcdef0123");
        assert_eq!(p.to_str().unwrap(), "thumbs/ab/abcdef0123.jpg");
    }

    #[test]
    fn fits_extensions_are_recognised_case_insensitively() {
        assert!(is_fits_path(Path::new("/a/b.fits")));
        assert!(is_fits_path(Path::new("/a/b.FIT")));
        assert!(is_fits_path(Path::new("/a/b.Fts")));
        assert!(!is_fits_path(Path::new("/a/b.jpg")));
        assert!(!is_fits_path(Path::new("/a/b")));
    }

    // ── Materializing ────────────────────────────────────────────────────────

    fn temp_library() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    #[test]
    fn materialize_copies_verifies_and_leaves_the_source_alone_by_default() {
        let dir = temp_library();
        let root = dir.path().join("lib");
        let staging = root.join(".staging");
        let src = dir.path().join("source.fits");
        fs::write(&src, b"some fits bytes").unwrap();
        let hash = hash_file(&src).unwrap();

        let rel = Path::new("data/lights/x/frame.fits");
        let outcome = materialize(&root, &staging, &src, rel, &hash, false).unwrap();

        assert_eq!(outcome, Materialized::Placed);
        assert_eq!(fs::read(root.join(rel)).unwrap(), b"some fits bytes");
        assert!(src.exists(), "the original must survive a copy-mode import");
        // Staging must not be left holding anything.
        assert_eq!(fs::read_dir(&staging).unwrap().count(), 0);
    }

    #[test]
    fn materialize_deletes_the_source_only_when_asked() {
        let dir = temp_library();
        let root = dir.path().join("lib");
        let src = dir.path().join("source.fits");
        fs::write(&src, b"bytes").unwrap();
        let hash = hash_file(&src).unwrap();

        materialize(
            &root,
            &root.join(".staging"),
            &src,
            Path::new("data/x.fits"),
            &hash,
            true,
        )
        .unwrap();
        assert!(!src.exists());
    }

    #[test]
    fn materialize_refuses_a_hash_mismatch_and_leaves_nothing_behind() {
        // Guards against a source that changes underneath us mid-import.
        let dir = temp_library();
        let root = dir.path().join("lib");
        let staging = root.join(".staging");
        let src = dir.path().join("source.fits");
        fs::write(&src, b"bytes").unwrap();

        let rel = Path::new("data/x.fits");
        let err = materialize(&root, &staging, &src, rel, &"0".repeat(64), false).unwrap_err();
        assert!(err.to_string().contains("does not match its hash"), "{err}");
        assert!(!root.join(rel).exists());
        assert_eq!(fs::read_dir(&staging).unwrap().count(), 0);
    }

    #[test]
    fn re_materializing_identical_content_is_a_no_op() {
        let dir = temp_library();
        let root = dir.path().join("lib");
        let staging = root.join(".staging");
        let src = dir.path().join("source.fits");
        fs::write(&src, b"bytes").unwrap();
        let hash = hash_file(&src).unwrap();
        let rel = Path::new("data/x.fits");

        assert_eq!(
            materialize(&root, &staging, &src, rel, &hash, false).unwrap(),
            Materialized::Placed
        );
        assert_eq!(
            materialize(&root, &staging, &src, rel, &hash, false).unwrap(),
            Materialized::AlreadyPresent
        );
    }

    #[test]
    fn a_destination_collision_with_different_content_is_an_error_not_an_overwrite() {
        let dir = temp_library();
        let root = dir.path().join("lib");
        let rel = Path::new("data/x.fits");
        fs::create_dir_all(root.join("data")).unwrap();
        fs::write(root.join(rel), b"existing important data").unwrap();

        let src = dir.path().join("source.fits");
        fs::write(&src, b"new bytes").unwrap();
        let hash = hash_file(&src).unwrap();

        let err = materialize(&root, &root.join(".staging"), &src, rel, &hash, false).unwrap_err();
        assert!(err.to_string().contains("different content"), "{err}");
        assert_eq!(
            fs::read(root.join(rel)).unwrap(),
            b"existing important data"
        );
    }

    #[test]
    fn quarantine_preserves_the_relative_path() {
        let dir = temp_library();
        let root = dir.path().to_path_buf();
        let rel = Path::new("data/lights/m31/frame.fits");
        fs::create_dir_all(root.join(rel).parent().unwrap()).unwrap();
        fs::write(root.join(rel), b"x").unwrap();

        let to = quarantine(&root, 7, rel).unwrap();
        assert!(
            to.ends_with("quarantine/7/data/lights/m31/frame.fits"),
            "{to:?}"
        );
        assert!(to.exists());
        assert!(!root.join(rel).exists());
    }

    #[test]
    fn write_atomic_leaves_no_partial_file() {
        let dir = temp_library();
        let root = dir.path().to_path_buf();
        write_atomic(&root, Path::new("thumbs/ab/x.jpg"), b"jpegbytes").unwrap();
        assert_eq!(
            fs::read(root.join("thumbs/ab/x.jpg")).unwrap(),
            b"jpegbytes"
        );
        let leftovers: Vec<_> = fs::read_dir(root.join("thumbs/ab"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".part"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn hashing_is_stable_and_content_dependent() {
        let dir = temp_library();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::write(&a, b"same").unwrap();
        fs::write(&b, b"same").unwrap();
        assert_eq!(hash_file(&a).unwrap(), hash_file(&b).unwrap());
        fs::write(&b, b"different").unwrap();
        assert_ne!(hash_file(&a).unwrap(), hash_file(&b).unwrap());
    }

    #[test]
    fn hashing_handles_files_larger_than_the_read_buffer() {
        let dir = temp_library();
        let big = dir.path().join("big");
        fs::write(&big, vec![7u8; 3 * 1024 * 1024 + 17]).unwrap();
        let h = hash_file(&big).unwrap();
        assert_eq!(h.len(), 64);
    }
}
