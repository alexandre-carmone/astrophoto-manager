//! Handing a whole session to somebody else: one ZIP, one download.
//!
//! A session is already a self-contained unit on disk (see the layout notes in
//! [`crate::library`]), so exporting one is mostly a question of naming the files
//! it owns and streaming them out. Two things make it more than a `zip -r`:
//!
//! - **The masters come from the database, not from a walk.** They live inside the
//!   session tree now — they are session-owned since `0011`, and before that they
//!   were shared out in `data/masters/`, which is why a recursive zip used to
//!   produce an archive whose flats were missing exactly when they mattered. The
//!   list is still taken from the rows, so a retired or externally-imported master
//!   is included with its provenance rather than by whatever happens to be on
//!   disk.
//! - **The database holds what the tree cannot say.** Site, Bortle, seeing, which
//!   train shot what, why a frame was rejected — none of it is in the FITS files.
//!   `manifest.json` carries the rows themselves, so the archive stays readable
//!   without this program.
//!
//! # Streaming
//!
//! Nothing is buffered and no temporary archive is written: a session is
//! routinely tens of gigabytes, so both would cost as much disk as the library
//! itself. The zip is produced straight into the response body, which has one
//! consequence worth stating plainly — the status line is sent before the first
//! file is read, so a failure halfway through cannot become a 500. Everything
//! that *can* be checked up front (the session exists, the files are where the
//! database says, how big they are) is checked in [`plan`], while a status code
//! is still available; a failure after that truncates the download and is logged.
//!
//! Entries are stored uncompressed by default. FITS from a cooled sensor is
//! close to incompressible — a few percent, for a deflate pass that runs at a
//! fraction of disk speed — so compressing by default would trade a long wait
//! for nothing. `compress=true` is there for the cases that do pay, notably a
//! session of short subs with large empty margins.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use async_zip::{Compression, ZipDateTime, ZipEntryBuilder};
use axum::body::Body;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::AppState;
use crate::error::{ApiError, ApiResult};

/// What to put in the archive.
///
/// Only `manifest.json` is not optional — it is what makes the rest legible, and
/// it costs kilobytes. Everything else is a category that can be dropped:
/// frames, because a machine that only stacks wants the calibrated lights and
/// not the fifty gigabytes they were made from; masters, because a machine that
/// already has them does not want them twice; calibrated lights, because they
/// are derived and would roughly double a full export.
///
/// The defaults describe "hand this night to somebody else". `frames=false,
/// masters=false, calibrated=true` describes the other common ask — the
/// calibrated lights alone, ready to stack.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(default)]
pub struct Options {
    pub frames: bool,
    pub masters: bool,
    pub calibrated: bool,
    pub compress: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            frames: true,
            masters: true,
            calibrated: false,
            compress: false,
        }
    }
}

/// One file the archive will carry.
#[derive(Debug, Clone, Serialize)]
pub struct Entry {
    /// Where it lands inside the archive. Always forward-slashed, always under
    /// the single top-level folder.
    pub zip_path: String,
    /// Where it came from, library-relative, so the manifest can be read against
    /// the library it was exported from.
    pub library_path: String,
    pub size_bytes: u64,
    #[serde(skip)]
    absolute: PathBuf,
    #[serde(skip)]
    modified: Option<std::time::SystemTime>,
}

/// A row whose file is not where the database says it is.
///
/// Not an error: an export of 499 of 500 frames is worth having, and being told
/// which one is missing is worth more than a refusal. Recorded in the manifest
/// too, so the gap is visible to whoever unpacks the archive rather than only to
/// whoever made it.
#[derive(Debug, Clone, Serialize)]
pub struct Missing {
    pub library_path: String,
    pub reason: String,
}

/// Everything the archive will contain, resolved and measured.
#[derive(Debug, Clone)]
pub struct Plan {
    session_id: i64,
    /// Names both the download and the single folder inside it.
    stem: String,
    filename: String,
    frames: Vec<Entry>,
    masters: Vec<Entry>,
    calibrated: Vec<Entry>,
    missing: Vec<Missing>,
    total_bytes: u64,
    manifest: Value,
    compress: bool,
}

impl Plan {
    fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.frames
            .iter()
            .chain(&self.masters)
            .chain(&self.calibrated)
    }

    pub fn file_count(&self) -> usize {
        self.frames.len() + self.masters.len() + self.calibrated.len()
    }

    /// What the UI needs to say "142 files, 8.4 GiB" before starting a download
    /// nobody wants to be surprised by.
    ///
    /// Counts and totals only: the per-file list is what `manifest.json` is for,
    /// and the browser already has the frame list from the session view.
    pub fn summary(&self) -> Value {
        json!({
            "session_id": self.session_id,
            "filename": self.filename,
            "frame_count": self.frames.len(),
            "master_count": self.masters.len(),
            "calibrated_count": self.calibrated.len(),
            "file_count": self.file_count(),
            // The archive is a little larger than this — headers, the manifest —
            // but for a stored archive of FITS the difference is noise, and a
            // size that is honest about being a file total is more useful than a
            // guess at the exact byte count.
            "total_bytes": self.total_bytes,
            "compress": self.compress,
            "missing": self.missing,
        })
    }
}

// ── Planning ─────────────────────────────────────────────────────────────────

/// Resolve everything the archive will hold, before any of it is sent.
///
/// Every failure that can be reported as a status code happens here: an unknown
/// session, or a session with nothing in it at all. A missing *file* is not one
/// of those — see [`Missing`].
pub async fn plan(state: &AppState, session_id: i64, opts: Options) -> ApiResult<Plan> {
    let session = sqlx::query(
        "SELECT s.*, si.name AS site_name,
                COALESCE(s.bortle, si.bortle) AS effective_bortle,
                COALESCE(s.night_of, (SELECT MIN(date(f.date_obs_utc)) FROM frames f
                                      WHERE f.session_id = s.id AND f.deleted_at IS NULL))
                    AS effective_night_of
         FROM sessions s LEFT JOIN sites si ON si.id = s.site_id
         WHERE s.id = ?",
    )
    .bind(session_id)
    .fetch_optional(&state.db.read)
    .await?
    .ok_or_else(|| ApiError::not_found("session"))?;
    let session = crate::api::row_to_json(&session);

    let frame_rows = sqlx::query(
        "SELECT f.*,
                t.name  AS target_name,  p.panel_index,
                fi.name AS filter_name,  fi.kind AS filter_kind,
                ot.name AS train_name,   c.name AS camera_name
         FROM frames f
         LEFT JOIN targets        t  ON t.id  = f.target_id
         LEFT JOIN mosaic_panels  p  ON p.id  = f.panel_id
         LEFT JOIN filters        fi ON fi.id = f.filter_id
         LEFT JOIN optical_trains ot ON ot.id = f.optical_train_id
         LEFT JOIN cameras        c  ON c.id  = f.camera_id
         WHERE f.session_id = ? AND f.deleted_at IS NULL
         ORDER BY f.frame_type, f.date_obs_utc, f.id",
    )
    .bind(session_id)
    .fetch_all(&state.db.read)
    .await?;

    // Masters the session owns, retired ones included: a retired master is still
    // what some of these lights were calibrated with, and an archive that drops
    // it cannot reproduce them.
    let master_rows = if opts.masters {
        sqlx::query(
            "SELECT m.*, c.name AS camera_name, fi.name AS filter_name, ot.name AS train_name
             FROM calibration_masters m
             JOIN      cameras        c  ON c.id  = m.camera_id
             LEFT JOIN filters        fi ON fi.id = m.filter_id
             LEFT JOIN optical_trains ot ON ot.id = m.optical_train_id
             WHERE m.session_id = ?
             ORDER BY m.master_type, m.created_at, m.id",
        )
        .bind(session_id)
        .fetch_all(&state.db.read)
        .await?
    } else {
        Vec::new()
    };

    // Only the current calibration of each light. A superseded output is a file
    // that has been replaced; carrying it would make the archive contradict
    // itself about what "the calibrated frames" are.
    let calibrated_rows = if opts.calibrated {
        sqlx::query(
            "SELECT cf.*, f.path AS source_library_path, f.date_obs_utc, f.exposure_s,
                    t.name AS target_name, fi.name AS filter_name
             FROM calibrated_frames cf
             JOIN      frames  f  ON f.id  = cf.source_frame_id
             LEFT JOIN targets t  ON t.id  = f.target_id
             LEFT JOIN filters fi ON fi.id = f.filter_id
             WHERE f.session_id = ? AND f.deleted_at IS NULL AND cf.is_superseded = 0
             ORDER BY cf.created_at, cf.id",
        )
        .bind(session_id)
        .fetch_all(&state.db.read)
        .await?
    } else {
        Vec::new()
    };

    let night = session
        .get("effective_night_of")
        .and_then(Value::as_str)
        .unwrap_or("undated");
    let name = session.get("name").and_then(Value::as_str).unwrap_or("");
    let stem = archive_stem(session_id, night, name);

    let mut missing = Vec::new();
    let mut taken = HashSet::new();

    // `frames.path` is `data/sessions/<id>/…` by construction, so stripping that
    // prefix reproduces the session's own tree — `lights/m-31/p00/…` — under one
    // folder in the archive. The tree is how a night is legible without a
    // database, so it is worth preserving exactly.
    let session_prefix = format!("data/sessions/{session_id}/");
    // Masters live inside the session too since `0011`, in its own `masters/`
    // subtree, so the prefix to strip is that subtree — otherwise the tail would
    // be `masters/dark/…` under a `masters/` folder.
    let master_prefix = format!("{session_prefix}masters/");
    let calibrated_prefix = format!("{session_prefix}calibrated/");

    // The frame rows stay in the manifest even when their files are left out:
    // that metadata is the whole reason a calibrated-lights-only archive is
    // readable, since a calibrated file's exposure, target and pointing live on
    // the row it came from. `export_path` being null is what says "not in here".
    let mut frames = Vec::new();
    let mut frame_manifest = Vec::new();
    for row in &frame_rows {
        let mut record = crate::api::row_to_json(row);
        let library_path = record
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if !opts.frames {
            record["export_path"] = Value::Null;
            frame_manifest.push(record);
            continue;
        }
        match resolve(
            state,
            &library_path,
            &place(&stem, "frames", &library_path, &session_prefix),
            &mut taken,
        )
        .await
        {
            Ok(entry) => {
                record["export_path"] = json!(entry.zip_path);
                frames.push(entry);
            }
            Err(m) => {
                record["export_path"] = Value::Null;
                record["export_missing"] = json!(m.reason);
                missing.push(m);
            }
        }
        frame_manifest.push(record);
    }

    let mut masters = Vec::new();
    let mut master_manifest = Vec::new();
    for row in &master_rows {
        let mut record = crate::api::row_to_json(row);
        let library_path = record
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        match resolve(
            state,
            &library_path,
            &place(&stem, "masters", &library_path, &master_prefix),
            &mut taken,
        )
        .await
        {
            Ok(entry) => {
                record["export_path"] = json!(entry.zip_path);
                masters.push(entry);
            }
            Err(m) => {
                record["export_path"] = Value::Null;
                record["export_missing"] = json!(m.reason);
                missing.push(m);
            }
        }
        master_manifest.push(record);
    }

    let mut calibrated = Vec::new();
    let mut calibrated_manifest = Vec::new();
    for row in &calibrated_rows {
        let mut record = crate::api::row_to_json(row);
        let library_path = record
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        match resolve(
            state,
            &library_path,
            &place(&stem, "calibrated", &library_path, &calibrated_prefix),
            &mut taken,
        )
        .await
        {
            Ok(entry) => {
                record["export_path"] = json!(entry.zip_path);
                calibrated.push(entry);
            }
            Err(m) => {
                record["export_path"] = Value::Null;
                record["export_missing"] = json!(m.reason);
                missing.push(m);
            }
        }
        calibrated_manifest.push(record);
    }

    if frames.is_empty() && masters.is_empty() && calibrated.is_empty() {
        // Two different empties, and the difference is the whole message: one is
        // a choice to fix in the form, the other is a session with nothing on
        // disk behind it.
        return Err(ApiError::bad_request(
            if !opts.frames && !opts.masters && !opts.calibrated {
                "nothing to export: no category is selected"
            } else if opts.calibrated && !opts.frames && !opts.masters {
                "nothing to export: this session has no calibrated lights yet — apply its masters first"
            } else {
                "nothing to export: this session holds no file that could be found on disk"
            },
        ));
    }

    let total_bytes = frames
        .iter()
        .chain(&masters)
        .chain(&calibrated)
        .map(|e| e.size_bytes)
        .sum();

    let manifest = json!({
        "format": "astrophoto-manager/session-export",
        "format_version": 1,
        "app_version": env!("CARGO_PKG_VERSION"),
        "exported_at": chrono::Utc::now().to_rfc3339(),
        "session": session,
        "counts": {
            "frames": frames.len(),
            "masters": masters.len(),
            "calibrated": calibrated.len(),
        },
        "total_bytes": total_bytes,
        "frames": frame_manifest,
        "masters": master_manifest,
        "calibrated": calibrated_manifest,
        "missing": missing,
    });

    Ok(Plan {
        session_id,
        filename: format!("{stem}.zip"),
        stem,
        frames,
        masters,
        calibrated,
        missing,
        total_bytes,
        manifest,
        compress: opts.compress,
    })
}

/// `session-12-2026-07-25-ngc-7000`.
///
/// The id leads because it is the only part that is unique and the only part
/// that cannot be retyped; the night and the name follow because a folder called
/// `session-12` in a downloads directory tells you nothing a week later.
fn archive_stem(session_id: i64, night: &str, name: &str) -> String {
    let mut stem = format!("session-{session_id}-{}", crate::library::slug(night));
    if !name.trim().is_empty() {
        stem.push('-');
        stem.push_str(&crate::library::slug(name));
    }
    stem
}

/// Where a library-relative path lands in the archive.
///
/// Keeps the tail of the path below `prefix`, so the archive mirrors the library
/// rather than flattening a few hundred files into one directory. A path that
/// does not start with the prefix it should is not worth refusing an export
/// over — it still has a filename, and the manifest still records where it
/// really came from.
fn place(stem: &str, folder: &str, library_path: &str, prefix: &str) -> String {
    let tail = library_path.strip_prefix(prefix).unwrap_or_else(|| {
        Path::new(library_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unnamed.fits")
    });
    format!("{stem}/{folder}/{tail}")
}

/// Check a stored path, measure it, and claim a unique name in the archive.
async fn resolve(
    state: &AppState,
    library_path: &str,
    zip_path: &str,
    taken: &mut HashSet<String>,
) -> Result<Entry, Missing> {
    let miss = |reason: &str| Missing {
        library_path: library_path.to_string(),
        reason: reason.to_string(),
    };

    // Same reasoning as the file-download endpoints: the path comes from the
    // database, so traversal is not reachable — but a stored path is only as
    // trustworthy as whatever wrote it, and here it also becomes an entry name
    // in an archive somebody else will unpack.
    let relative = Path::new(library_path);
    if library_path.is_empty()
        || relative.is_absolute()
        || relative
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(miss("stored path is not library-relative"));
    }

    let absolute = state.config.library_root.join(relative);
    let meta = match tokio::fs::metadata(&absolute).await {
        Ok(m) if m.is_file() => m,
        Ok(_) => return Err(miss("not a file")),
        Err(e) => return Err(miss(&format!("unreadable: {e}"))),
    };

    // Two rows resolving to one entry name would silently drop a file, and the
    // manifest would claim it was there. Filenames carry a content hash so this
    // should not happen; if it does, both files ship and both are findable.
    let mut zip_path = zip_path.to_string();
    if !taken.insert(zip_path.clone()) {
        for n in 2.. {
            let candidate = match zip_path.rsplit_once('.') {
                Some((head, ext)) => format!("{head}-{n}.{ext}"),
                None => format!("{zip_path}-{n}"),
            };
            if taken.insert(candidate.clone()) {
                zip_path = candidate;
                break;
            }
        }
    }

    Ok(Entry {
        zip_path,
        library_path: library_path.to_string(),
        size_bytes: meta.len(),
        absolute,
        modified: meta.modified().ok(),
    })
}

// ── Streaming the archive ────────────────────────────────────────────────────

/// The response: a zip produced as it is sent.
///
/// Takes only the plan — every path in it is already absolute and already
/// checked, so nothing here has to reach for the config or the database again.
pub fn respond(plan: Plan) -> Response {
    let filename = plan.filename.clone();

    // A megabyte of slack between the archive writer and the socket, so a disk
    // read and a network write are not lock-stepped. Bounded, so a client that
    // stops reading stalls the writer instead of being paid for in memory — and
    // dropping the response drops the reader, which is how an abandoned download
    // stops the work rather than running to completion unwatched.
    let (writer, reader) = tokio::io::duplex(1024 * 1024);

    tokio::spawn(async move {
        let session = plan.session_id;
        let files = plan.file_count();
        match write_archive(&plan, writer).await {
            Ok(()) => tracing::info!(session, files, bytes = plan.total_bytes, "session exported"),
            // The status line left with the first byte, so there is no error
            // code left to answer with: the client gets a truncated archive.
            // This log is the only place the reason exists.
            Err(e) => tracing::warn!(session, error = %e, "session export did not finish"),
        }
    });

    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/zip".to_string()),
            (
                header::CONTENT_DISPOSITION,
                // The stem is built out of `slug`, so it is lowercase ASCII and
                // needs no quoting beyond the quotes themselves.
                format!("attachment; filename=\"{filename}\""),
            ),
            // Long enough that a proxy or a browser must not be caching it.
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        Body::from_stream(tokio_util::io::ReaderStream::new(reader)),
    )
        .into_response()
}

/// The tokio-flavoured writer alias, so the helpers below can name their type.
type Zip = async_zip::tokio::write::ZipFileWriter<tokio::io::DuplexStream>;

async fn write_archive(plan: &Plan, writer: tokio::io::DuplexStream) -> anyhow::Result<()> {
    let mut zip = async_zip::base::write::ZipFileWriter::with_tokio(writer);

    // The manifest and the readme go first, and are the two things in the
    // archive that compress: whoever opens it should be able to see what it
    // claims to hold from the first few kilobytes, before unpacking gigabytes.
    write_bytes(
        &mut zip,
        &format!("{}/manifest.json", plan.stem),
        serde_json::to_vec_pretty(&plan.manifest)?,
    )
    .await?;
    write_bytes(
        &mut zip,
        &format!("{}/README.txt", plan.stem),
        readme(plan).into_bytes(),
    )
    .await?;

    for entry in plan.entries() {
        write_file(&mut zip, entry, plan.compress)
            .await
            .with_context(|| format!("adding {}", entry.library_path))?;
    }

    zip.close().await?;
    Ok(())
}

async fn write_bytes(zip: &mut Zip, name: &str, data: Vec<u8>) -> anyhow::Result<()> {
    let builder = ZipEntryBuilder::new(name.to_string().into(), Compression::Deflate)
        .last_modification_date(ZipDateTime::from(&chrono::Utc::now()));
    zip.write_entry_whole(builder, &data).await?;
    Ok(())
}

/// Copy one file into the archive, a chunk at a time.
async fn write_file(zip: &mut Zip, entry: &Entry, compress: bool) -> anyhow::Result<()> {
    use futures_util::io::AsyncWriteExt as _;
    use tokio::io::AsyncReadExt as _;

    let mut builder = ZipEntryBuilder::new(
        entry.zip_path.clone().into(),
        if compress {
            Compression::Deflate
        } else {
            Compression::Stored
        },
    );
    // Extracted files keep the date the library gave them, rather than the 1980
    // that a zip with no timestamp means.
    if let Some(modified) = entry.modified {
        builder = builder.last_modification_date(ZipDateTime::from(
            &chrono::DateTime::<chrono::Utc>::from(modified),
        ));
    }

    let mut file = tokio::fs::File::open(&entry.absolute).await?;
    let mut sink = zip.write_entry_stream(builder).await?;

    // 256 KiB: large enough that a 50 MB frame is a couple of hundred reads,
    // small enough to stay well inside the duplex buffer.
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let read = file.read(&mut buf).await?;
        if read == 0 {
            break;
        }
        sink.write_all(&buf[..read]).await?;
    }

    // Without this the entry has no data descriptor and the archive is corrupt.
    sink.close().await?;
    Ok(())
}

/// A short note in the archive itself, for the version of you that opens this in
/// two years on a machine that has never heard of this program.
fn readme(plan: &Plan) -> String {
    let files = plan.file_count();
    let mut lines = vec![
        plan.stem.clone(),
        format!(
            "Exported by Astrophoto Manager {}.",
            env!("CARGO_PKG_VERSION")
        ),
        String::new(),
        "manifest.json  Every database row behind these files: the session and its".into(),
        "               conditions, and one record per frame with its target,".into(),
        "               filter, train, exposure, temperature, pointing and".into(),
        "               rejection state. Each record's \"export_path\" says where".into(),
        "               that frame's file is in here.".into(),
    ];
    if plan.frames.is_empty() {
        // The records are still there, so say what they are for rather than
        // leaving a reader to wonder why the manifest lists files it cannot find.
        lines.push(
            "               Frames whose \"export_path\" is null were left out of this".into(),
        );
        lines.push("               export; their metadata is here for what was kept.".into());
    } else {
        lines.push("frames/        The FITS files as acquired, in the session's own tree:".into());
        lines
            .push("               lights/<target>/p<NN>/<train>/<filter>/, flats/, darks/,".into());
        lines.push("               darkflats/, bias/.".into());
    }
    if !plan.masters.is_empty() {
        lines.push("masters/       Master calibration frames this session owns, by type.".into());
    }
    if !plan.calibrated.is_empty() {
        lines.push("calibrated/    Calibrated lights, in the session's own tree.".into());
        if !plan.frames.is_empty() {
            lines.push("               Derived: the originals under frames/ are untouched.".into());
        }
    }
    lines.push(String::new());
    lines.push(format!(
        "{files} file{}, {} bytes.",
        if files == 1 { "" } else { "s" },
        plan.total_bytes
    ));
    if !plan.missing.is_empty() {
        lines.push(String::new());
        lines.push(format!(
            "{} file{} the library has a record of could not be read, and {} NOT",
            plan.missing.len(),
            if plan.missing.len() == 1 { "" } else { "s" },
            if plan.missing.len() == 1 { "is" } else { "are" },
        ));
        lines.push("in this archive. They are listed under \"missing\" in manifest.json.".into());
    }
    lines.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_archive_is_named_after_the_night_and_not_only_the_id() {
        assert_eq!(
            archive_stem(12, "2026-07-25", "NGC 7000 narrowband"),
            "session-12-2026-07-25-ngc-7000-narrowband"
        );
        // A session with neither a name nor a date frames can imply still gets a
        // filename, and the id keeps it distinguishable from every other one.
        assert_eq!(archive_stem(3, "undated", ""), "session-3-undated");
    }

    #[test]
    fn entries_keep_the_session_tree_rather_than_being_flattened() {
        let stem = "session-12-2026-07-25";
        assert_eq!(
            place(
                stem,
                "frames",
                "data/sessions/12/lights/m-31/p00/newton/ha/20260725-221403_300s_g100_ab12cd34.fits",
                "data/sessions/12/",
            ),
            "session-12-2026-07-25/frames/lights/m-31/p00/newton/ha/\
             20260725-221403_300s_g100_ab12cd34.fits"
        );
        // A path that is not under the prefix it should be still ships, under
        // its own name, rather than taking the export down with it.
        assert_eq!(
            place(
                stem,
                "frames",
                "data/sessions/9/lights/stray.fits",
                "data/sessions/12/"
            ),
            "session-12-2026-07-25/frames/stray.fits"
        );
    }

    /// Two rows resolving to the same entry name would silently drop a file
    /// while the manifest claimed it was there.
    #[tokio::test]
    async fn a_colliding_entry_name_is_made_unique_rather_than_overwritten() {
        let h = crate::ingest::tests::Harness::new().await;
        let dir = h.state.config.library_root.join("data/sessions/1");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.fits"), b"first").unwrap();
        std::fs::write(dir.join("b.fits"), b"second").unwrap();

        let mut taken = HashSet::new();
        let one = resolve(
            &h.state,
            "data/sessions/1/a.fits",
            "x/frames/f.fits",
            &mut taken,
        )
        .await
        .unwrap();
        let two = resolve(
            &h.state,
            "data/sessions/1/b.fits",
            "x/frames/f.fits",
            &mut taken,
        )
        .await
        .unwrap();
        assert_eq!(one.zip_path, "x/frames/f.fits");
        assert_eq!(two.zip_path, "x/frames/f-2.fits");
        assert_eq!(one.size_bytes, 5);
    }

    /// The one test that says the feature works: scan real frames in, export the
    /// session, and read the archive back with a ZIP reader that has never heard
    /// of this code.
    ///
    /// Worth the setup. Streamed entries carry their sizes in a data descriptor
    /// rather than in the local header, and every one of them is zip64 — the two
    /// details most likely to produce a file that only *looks* like an archive,
    /// and neither is visible from anything smaller than a round trip.
    #[tokio::test]
    async fn the_archive_reads_back_as_a_zip_holding_the_session() {
        use futures_util::io::AsyncReadExt as _;

        let h = crate::ingest::tests::Harness::new().await;
        h.write_frame(
            "Light/M31/frame_001.fits",
            &[
                ("IMAGETYP", "'LIGHT'"),
                ("DATE-OBS", "'2026-07-25T22:14:03.250'"),
                ("EXPTIME", "300.0"),
                ("OBJECT", "'M 31'"),
                ("INSTRUME", "'ZWO ASI2600MM Pro'"),
                ("GAIN", "100"),
            ],
        );
        h.write_frame(
            "Bias/bias_001.fits",
            &[
                ("IMAGETYP", "'BIAS'"),
                ("DATE-OBS", "'2026-07-25T18:02:00.000'"),
                ("EXPTIME", "0.001"),
                ("INSTRUME", "'ZWO ASI2600MM Pro'"),
                ("GAIN", "100"),
            ],
        );
        h.scan().await.unwrap();

        let session_id: i64 = sqlx::query_scalar("SELECT session_id FROM frames LIMIT 1")
            .fetch_one(&h.state.db.read)
            .await
            .unwrap();

        let plan = plan(&h.state, session_id, Options::default())
            .await
            .unwrap();
        assert_eq!(plan.frames.len(), 2, "both frames belong to the session");
        assert!(plan.missing.is_empty(), "{:?}", plan.missing);

        // Collect the response body the way a browser would.
        let response = respond(plan.clone());
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_DISPOSITION)
                .unwrap()
                .to_str()
                .unwrap(),
            format!("attachment; filename=\"{}\"", plan.filename)
        );
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();

        let archive = async_zip::base::read::mem::ZipFileReader::new(bytes.to_vec())
            .await
            .expect("the response body is a readable zip");
        let mut found = std::collections::HashMap::new();
        for (index, entry) in archive.file().entries().iter().enumerate() {
            let name = entry.filename().as_str().unwrap().to_string();
            let mut data = Vec::new();
            archive
                .reader_with_entry(index)
                .await
                .unwrap()
                .read_to_end(&mut data)
                .await
                .unwrap();
            found.insert(name, data);
        }

        // Everything is under one folder, so unpacking in a downloads directory
        // does not scatter files across it.
        assert!(
            found
                .keys()
                .all(|k| k.starts_with(&format!("{}/", plan.stem))),
            "{:?}",
            found.keys()
        );

        let manifest: Value =
            serde_json::from_slice(&found[&format!("{}/manifest.json", plan.stem)]).unwrap();
        assert_eq!(manifest["counts"]["frames"], 2);
        assert!(found.contains_key(&format!("{}/README.txt", plan.stem)));

        // Each frame's bytes survive the round trip intact, at the path the
        // manifest says they are at, in the session's own tree.
        for record in manifest["frames"].as_array().unwrap() {
            let zip_path = record["export_path"].as_str().unwrap();
            let extracted = found
                .get(zip_path)
                .unwrap_or_else(|| panic!("{zip_path} is missing from the archive"));
            let original = std::fs::read(
                h.state
                    .config
                    .library_root
                    .join(record["path"].as_str().unwrap()),
            )
            .unwrap();
            assert_eq!(extracted, &original, "{zip_path} came out changed");
            assert_eq!(
                record["file_size"].as_i64().unwrap() as usize,
                extracted.len()
            );
        }
        assert!(
            found.keys().any(|k| k.contains("/frames/lights/m-31/p00/")),
            "the light keeps its place in the session tree: {:?}",
            found.keys()
        );
        assert!(
            found.keys().any(|k| k.contains("/frames/bias/")),
            "and so does the bias: {:?}",
            found.keys()
        );
    }

    /// The other export anyone asks for: the calibrated lights on their own,
    /// ready to hand to a stacker, without the fifty gigabytes they came from.
    #[tokio::test]
    async fn calibrated_only_ships_the_outputs_and_keeps_the_frames_in_the_manifest() {
        let h = crate::ingest::tests::Harness::new().await;
        h.write_frame(
            "Light/M31/frame_001.fits",
            &[
                ("IMAGETYP", "'LIGHT'"),
                ("DATE-OBS", "'2026-07-25T22:14:03.250'"),
                ("EXPTIME", "300.0"),
                ("OBJECT", "'M 31'"),
                ("INSTRUME", "'ZWO ASI2600MM Pro'"),
                ("GAIN", "100"),
            ],
        );
        h.scan().await.unwrap();

        let (frame_id, session_id): (i64, i64) =
            sqlx::query_as("SELECT id, session_id FROM frames WHERE frame_type = 'light'")
                .fetch_one(&h.state.db.read)
                .await
                .unwrap();

        // Stand in for a calibration run: a real file where the row says, which
        // is all the export cares about.
        let relative = format!("data/sessions/{session_id}/calibrated/lights/m-31/cal_001.fits");
        let absolute = h.state.config.library_root.join(&relative);
        std::fs::create_dir_all(absolute.parent().unwrap()).unwrap();
        std::fs::write(&absolute, b"calibrated pixels").unwrap();
        sqlx::query(
            "INSERT INTO calibrated_frames
                 (source_frame_id, path, content_hash, file_size, width_px, height_px,
                  bitpix, params_json, calibrator_version)
             VALUES (?, ?, 'deadbeef', 17, 16, 16, -32, '{}', 1)",
        )
        .bind(frame_id)
        .bind(&relative)
        .execute(&h.state.db.write)
        .await
        .unwrap();

        let plan = plan(
            &h.state,
            session_id,
            Options {
                frames: false,
                masters: false,
                calibrated: true,
                compress: false,
            },
        )
        .await
        .unwrap();

        assert!(plan.frames.is_empty(), "the raw lights are not carried");
        assert_eq!(plan.calibrated.len(), 1);
        assert_eq!(plan.total_bytes, 17, "and nothing else is paid for");
        assert!(plan.missing.is_empty(), "{:?}", plan.missing);
        assert!(
            plan.calibrated[0]
                .zip_path
                .contains("/calibrated/lights/m-31/"),
            "{}",
            plan.calibrated[0].zip_path
        );

        // The frame rows stay, without their files: that metadata is what makes
        // the calibrated file readable at the other end.
        let frames = plan.manifest["frames"].as_array().unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["export_path"], Value::Null);
        assert_eq!(frames[0]["exposure_s"], 300.0);
        assert_eq!(plan.manifest["counts"]["frames"], 0);
        assert_eq!(plan.manifest["counts"]["calibrated"], 1);

        // Unticking everything is a mistake to name, not an empty zip to send.
        let none = super::plan(
            &h.state,
            session_id,
            Options {
                frames: false,
                masters: false,
                calibrated: false,
                compress: false,
            },
        )
        .await
        .unwrap_err();
        assert!(
            format!("{none:?}").contains("no category is selected"),
            "{none:?}"
        );
    }

    /// A path the database holds but the disk does not is a gap to report, not a
    /// reason to refuse the other 499 frames.
    #[tokio::test]
    async fn a_file_that_is_not_there_is_recorded_rather_than_fatal() {
        let h = crate::ingest::tests::Harness::new().await;
        let mut taken = HashSet::new();
        let missing = resolve(
            &h.state,
            "data/sessions/1/gone.fits",
            "x/f.fits",
            &mut taken,
        )
        .await
        .unwrap_err();
        assert_eq!(missing.library_path, "data/sessions/1/gone.fits");
        assert!(missing.reason.starts_with("unreadable:"), "{missing:?}");

        // And a stored path that is not library-relative never reaches the
        // filesystem at all.
        let escaped = resolve(&h.state, "../../etc/passwd", "x/f.fits", &mut taken)
            .await
            .unwrap_err();
        assert_eq!(escaped.reason, "stored path is not library-relative");
    }
}
