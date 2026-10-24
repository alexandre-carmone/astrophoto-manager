//! The managed directory tree: where a file goes, and how it gets there safely.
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
//!     ├── sessions/<id>/lights/<target>/p<NN>/<train>/<filter>/…
//!     └── masters/<bias|dark>/<camera>/<b1x1_g100_o30[_mode]>/…
//! ```
//!
//! Every light lives under the session it was shot in — one night, one
//! directory. That makes a session a self-contained unit on disk: it can be
//! copied to a stacking machine, archived or handed to somebody else whole, and
//! what a night produced is legible from the tree without opening the database.
//! The session already fixes the night, so no date repeats further down.
//!
//! The directory is the session id and nothing else. A night and a site are
//! things you retype — a date entered a day off, a site renamed — and anything
//! editable in the directory name would turn a metadata correction into a bulk
//! move of every file the session owns. The id never changes, so the only thing
//! that relocates a frame is being reassigned to a different session, or to a
//! different target, panel, train or filter, which are genuinely different
//! places for it to live.
//!
//! Masters are the one thing outside `sessions/`, because they belong to no
//! session: a master dark describes the camera at a gain, offset, temperature
//! and exposure, and serves every night shot that way. They are filed by camera
//! and acquisition settings, which is how you go looking for one.
//!
//! Every file is stored exactly as it arrived. Its content hash is its identity,
//! and its path and thumbnail both key on it, so nothing here ever rewrites a
//! file in place.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use astro_core::model::MasterType;

/// Extensions a scan picks up. `.fz` and `.xisf` are included only so the
/// ingest can say "decompress this first" or "export it as FITS" rather than
/// skipping them without a word.
pub const SCANNED_EXTENSIONS: &[&str] = &["fits", "fit", "fts", "fz", "xisf"];

/// Descriptive fields a light's canonical path is built from.
#[derive(Debug, Clone)]
pub struct PathParts {
    pub target: Option<String>,
    pub panel_index: Option<i64>,
    /// The session this frame belongs to. Every path starts from it, so a frame
    /// reassigned to another session is a frame that has to move.
    pub session_id: Option<i64>,
    pub train: Option<String>,
    pub filter: Option<String>,
    pub gain: Option<i64>,
    pub exposure_s: f64,
    /// UTC observation timestamp, used for the filename prefix.
    pub date_obs_utc: String,
    pub content_hash: String,
}

/// Build the library-relative path for a light.
///
/// Deterministic: the same frame always resolves to the same path, which is what
/// makes re-import a no-op and makes a torn import recoverable.
pub fn frame_path(p: &PathParts) -> PathBuf {
    let stamp = timestamp_slug(&p.date_obs_utc);
    let hash8 = &p.content_hash[..8.min(p.content_hash.len())];

    PathBuf::from("data")
        .join("sessions")
        .join(session_dir(p))
        .join("lights")
        .join(slug(p.target.as_deref().unwrap_or("unsorted")))
        .join(format!("p{:02}", p.panel_index.unwrap_or(0)))
        .join(slug(p.train.as_deref().unwrap_or("unknown-train")))
        .join(slug(p.filter.as_deref().unwrap_or("none")))
        .join(format!(
            "{stamp}_{}_{}_{hash8}.fits",
            exposure_slug(p.exposure_s),
            gain_slug(p.gain)
        ))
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

/// What a master's path is built from.
#[derive(Debug, Clone)]
pub struct MasterPathParts<'a> {
    pub master_type: MasterType,
    pub camera: &'a str,
    pub bin_x: i64,
    pub bin_y: i64,
    pub gain: Option<i64>,
    pub offset_adu: Option<i64>,
    pub readout_mode: Option<&'a str>,
    /// The filename's descriptive middle: exposure and temperature for a dark.
    pub detail: &'a str,
    pub content_hash: &'a str,
}

/// Where a master is filed: in the shared library, by camera and the settings
/// that decide which lights it fits.
pub fn master_path(p: &MasterPathParts) -> PathBuf {
    let hash8 = &p.content_hash[..8.min(p.content_hash.len())];
    PathBuf::from("data")
        .join("masters")
        .join(p.master_type.as_str())
        .join(slug(p.camera))
        .join(signature_slug(
            p.bin_x,
            p.bin_y,
            p.gain,
            p.offset_adu,
            p.readout_mode,
        ))
        .join(format!(
            "master_{}_{}_{hash8}.fits",
            p.master_type,
            slug(p.detail)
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

/// The acquisition-settings component of a master's path.
fn signature_slug(
    bin_x: i64,
    bin_y: i64,
    gain: Option<i64>,
    offset_adu: Option<i64>,
    readout_mode: Option<&str>,
) -> String {
    let mut s = format!(
        "b{bin_x}x{bin_y}_g{}_o{}",
        gain.map(|g| g.to_string()).unwrap_or_else(|| "x".into()),
        offset_adu
            .map(|o| o.to_string())
            .unwrap_or_else(|| "x".into())
    );
    if let Some(mode) = readout_mode {
        s.push('_');
        s.push_str(&slug(mode));
    }
    s
}

/// `300s`, `1s5` for fractional, `0s001` for sub-second bias exposures. A `.` in
/// a path component is legal but reads like an extension, so it becomes `s`.
pub fn exposure_slug(seconds: f64) -> String {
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
pub fn temp_slug(celsius: f64) -> String {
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

/// Whether a scan should consider this file.
pub fn is_scanned_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| SCANNED_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// PixInsight's native format. Picked up by a scan only to be turned away with
/// a reason, since its default output is the one people forget to change.
pub fn is_xisf_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("xisf"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts() -> PathParts {
        PathParts {
            target: Some("M 31".into()),
            panel_index: Some(0),
            session_id: Some(12),
            train: Some("Esprit100 + ASI2600MM".into()),
            filter: Some("Ha".into()),
            gain: Some(100),
            exposure_s: 300.0,
            date_obs_utc: "2026-07-25T22:14:03.250Z".into(),
            content_hash: "abcdef0123456789".repeat(4),
        }
    }

    #[test]
    fn light_paths_group_by_target_panel_train_and_filter_under_the_session() {
        // No date component below the session directory: the session already
        // says which night this is.
        let p = frame_path(&parts());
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
        let p = parts();
        assert_eq!(session_dir(&p), "12");
        let mut other = parts();
        other.session_id = Some(13);
        assert_ne!(session_dir(&p), session_dir(&other));
    }

    #[test]
    fn a_frame_with_no_session_still_gets_a_stable_directory() {
        let mut p = parts();
        p.session_id = None;
        assert_eq!(session_dir(&p), "unassigned");
    }

    fn master(master_type: MasterType, readout_mode: Option<&'static str>) -> PathBuf {
        let hash = "abcdef0123456789".repeat(4);
        master_path(&MasterPathParts {
            master_type,
            camera: "ZWO ASI2600MM Pro",
            bin_x: 1,
            bin_y: 1,
            gain: Some(100),
            offset_adu: Some(30),
            readout_mode,
            detail: "300s m10C",
            content_hash: &hash,
        })
    }

    #[test]
    fn masters_live_in_the_shared_tree_by_camera_and_settings() {
        // Outside every session: one master serves them all.
        assert_eq!(
            master(MasterType::Dark, None).to_str().unwrap(),
            "data/masters/dark/zwo-asi2600mm-pro/b1x1_g100_o30/\
             master_dark_300s-m10c_abcdef01.fits"
        );
    }

    #[test]
    fn readout_mode_appears_in_the_master_settings_directory() {
        let path = master(MasterType::Bias, Some("High Gain"));
        assert!(
            path.to_str().unwrap().contains("b1x1_g100_o30_high-gain"),
            "{path:?}"
        );
    }

    #[test]
    fn exposures_do_not_produce_a_dot_in_the_path() {
        assert_eq!(exposure_slug(0.001), "0s001");
        assert_eq!(exposure_slug(1.5), "1s500");
        assert_eq!(exposure_slug(300.0), "300s");
    }

    #[test]
    fn missing_target_and_filter_fall_back_rather_than_producing_an_empty_component() {
        let mut p = parts();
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
        let mut p = parts();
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
    fn scanned_extensions_are_recognised_case_insensitively() {
        assert!(is_scanned_path(Path::new("/a/b.fits")));
        assert!(is_scanned_path(Path::new("/a/b.FIT")));
        assert!(is_scanned_path(Path::new("/a/b.Fts")));
        assert!(is_scanned_path(Path::new("/a/b.xisf")));
        assert!(is_xisf_path(Path::new("/a/b.XISF")));
        assert!(!is_xisf_path(Path::new("/a/b.fits")));
        assert!(!is_scanned_path(Path::new("/a/b.jpg")));
        assert!(!is_scanned_path(Path::new("/a/b")));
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
