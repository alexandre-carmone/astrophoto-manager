//! Command-line / environment configuration.
//!
//! One clap `Parser` struct is the single source of truth for every knob the
//! server takes. Resolution helpers (`db_path`, `staging_dir`, …) derive paths
//! from `library_root` so callers never hand-assemble them.

use std::path::PathBuf;

use clap::Parser;

#[derive(Debug, Parser)]
#[command(
    name = "astro-server",
    about = "Astrophotography library manager — an archive of calibrated lights and a shared master bias/dark library"
)]
pub struct Config {
    /// Address the HTTP server binds to.
    #[arg(long, default_value = "0.0.0.0:8090", env = "ASTRO_HTTP_ADDR")]
    pub http_addr: String,

    /// Root of the managed library. Holds the database, the FITS tree and thumbnails.
    #[arg(long, default_value = "./library", env = "ASTRO_LIBRARY_ROOT")]
    pub library_root: PathBuf,

    /// Directory holding the built frontend (Trunk's output).
    #[arg(long, default_value = "astro-web/dist", env = "ASTRO_DIST_DIR")]
    pub dist_dir: PathBuf,

    /// Override the database location. Defaults to `<library_root>/library.db`.
    #[arg(long, env = "ASTRO_DB_PATH")]
    pub db_path: Option<PathBuf>,

    /// Maximum size accepted for a single uploaded file, in mebibytes.
    #[arg(long, default_value_t = 512, env = "ASTRO_MAX_UPLOAD_MIB")]
    pub max_upload_mib: usize,

    /// Worker permits for CPU-bound stages (parse, thumbnail, star detection).
    /// Defaults to `num_cpus - 1` so the request threads keep breathing room.
    #[arg(long, env = "ASTRO_CPU_WORKERS")]
    pub cpu_workers: Option<usize>,

    /// Plate solve lights whose header carries no usable WCS.
    ///
    /// Turning this off costs only solver-derived coordinates: header
    /// coordinates and field identification keep working.
    #[arg(
        long,
        default_value_t = true,
        env = "ASTRO_SOLVE_ENABLED",
        action = clap::ArgAction::Set
    )]
    pub solve_enabled: bool,

    /// The ASTAP command-line binary. When it is not there, solving is skipped
    /// and everything else runs unchanged.
    #[arg(long, default_value = "astap_cli", env = "ASTRO_ASTAP_BIN")]
    pub astap_bin: PathBuf,

    /// Directory holding the star index (d50/h17/h18), passed to ASTAP as `-d`.
    /// Unset lets ASTAP use its own default location.
    #[arg(long, env = "ASTRO_ASTAP_INDEX_DIR")]
    pub astap_index_dir: Option<PathBuf>,

    /// Wall-clock budget for one solve, in seconds.
    #[arg(long, default_value_t = 60, env = "ASTRO_SOLVE_TIMEOUT_S")]
    pub solve_timeout_s: u64,

    /// Search radius around the header's pointing, in degrees.
    #[arg(long, default_value_t = 5.0, env = "ASTRO_SOLVE_RADIUS_DEG")]
    pub solve_radius_deg: f64,

    /// Attempt an all-sky solve for frames whose header gives no pointing at
    /// all. Off by default: it can take minutes per frame, and a light with no
    /// pointing whatsoever is rare enough not to spend an import on.
    #[arg(
        long,
        default_value_t = false,
        env = "ASTRO_SOLVE_BLIND",
        action = clap::ArgAction::Set
    )]
    pub solve_blind: bool,

    /// ASTAP `-z` downsample factor. 2 suits modern sensors; 0 lets ASTAP pick.
    #[arg(long, default_value_t = 2, env = "ASTRO_SOLVE_DOWNSAMPLE")]
    pub solve_downsample: u8,
}

impl Config {
    pub fn db_path(&self) -> PathBuf {
        self.db_path
            .clone()
            .unwrap_or_else(|| self.library_root.join("library.db"))
    }

    /// Same-filesystem landing zone. Files are written here, verified, and only
    /// then renamed into the managed tree, so a crash never leaves a torn file
    /// at a path the database believes in.
    pub fn staging_dir(&self) -> PathBuf {
        self.library_root.join(".staging")
    }

    /// Where files go when they were already materialized but a later ingest
    /// stage failed. Never silently discarded.
    pub fn quarantine_dir(&self) -> PathBuf {
        self.library_root.join("quarantine")
    }

    /// Where an uploaded file waits while you decide whether it really belongs
    /// in the session it was dropped into. Under staging so it shares the
    /// filesystem with the library and can still be renamed into place, and
    /// per-job so discarding one confirmation cannot delete another's files.
    pub fn held_dir(&self, job_id: i64) -> PathBuf {
        self.staging_dir().join("held").join(job_id.to_string())
    }

    pub fn thumbs_dir(&self) -> PathBuf {
        self.library_root.join("thumbs")
    }

    /// Scratch space for the solver's sidecar output. Under staging because it
    /// is disposable — `reconcile` empties it on every start.
    pub fn solve_dir(&self) -> PathBuf {
        self.staging_dir().join("solve")
    }

    /// Whether the solver binary can actually be run.
    ///
    /// Probed once at startup so the log says plainly whether plate solving is
    /// on, rather than leaving the user to infer it from frames that quietly
    /// never get coordinates.
    pub fn solver_available(&self) -> bool {
        if self.astap_bin.components().count() > 1 {
            return self.astap_bin.is_file();
        }
        // A bare command name: look it up the way the shell would.
        std::env::var_os("PATH")
            .map(|paths| {
                std::env::split_paths(&paths).any(|dir| dir.join(&self.astap_bin).is_file())
            })
            .unwrap_or(false)
    }

    /// Root of the FITS tree itself, kept separate from thumbs/staging so a
    /// user can back up just `data/`.
    pub fn data_dir(&self) -> PathBuf {
        self.library_root.join("data")
    }

    /// Where sessions live, and with them the calibrated lights each one holds.
    pub fn sessions_dir(&self) -> PathBuf {
        self.data_dir().join("sessions")
    }

    /// The master bias and master dark library. A sibling of `sessions/` rather
    /// than inside it, because a master belongs to no session: one dark serves
    /// every night shot with the same camera settings.
    pub fn masters_dir(&self) -> PathBuf {
        self.data_dir().join("masters")
    }

    pub fn cpu_workers(&self) -> usize {
        self.cpu_workers
            .unwrap_or_else(|| num_cpus::get().saturating_sub(1).max(1))
    }

    pub fn max_upload_bytes(&self) -> usize {
        self.max_upload_mib * 1024 * 1024
    }
}
