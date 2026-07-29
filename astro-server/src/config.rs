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
    about = "Astrophotography library manager — FITS ingest, metadata, calibration matching"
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

    /// Root of the FITS tree itself, kept separate from thumbs/staging so a
    /// user can back up just `data/`.
    pub fn data_dir(&self) -> PathBuf {
        self.library_root.join("data")
    }

    pub fn cpu_workers(&self) -> usize {
        self.cpu_workers
            .unwrap_or_else(|| num_cpus::get().saturating_sub(1).max(1))
    }

    pub fn max_upload_bytes(&self) -> usize {
        self.max_upload_mib * 1024 * 1024
    }
}
