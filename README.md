# Astrophoto Manager

A self-hosted web tool for keeping a FITS astrophotography archive: your
**calibrated light frames**, filed by night, target and optical train, and a
shared **library of master bias and master darks** to calibrate the next night
with. It answers the questions that actually come up at the telescope:

- How much integration do I have on this project, through this filter?
- Which master bias and dark do I calibrate tonight's lights with?
- Which subs should I throw away?

```
┌──────────────────────┐  calibrate  ┌───────────────┐  scan / upload  ┌──────────────┐     ┌─────────────┐
│ Ekos / N.I.N.A.      │ ──────────▶ │ Siril /       │ ──────────────▶ │ astro-server │ ──▶ │ library/    │
│ raw lights + flats   │             │ PixInsight    │  calibrated     │  axum+sqlx   │     │  data/…     │
└──────────────────────┘             └───────┬───────┘  lights         └──────┬───────┘     │  thumbs/…   │
                                             ▲ master bias/dark               │ REST + SSE  │  library.db │
                                             └────────── download ────────────┤             └─────────────┘
                                                                       ┌──────▼───────┐
                                                                       │  astro-web   │
                                                                       │ Leptos/WASM  │
                                                                       └──────────────┘
```

## What it keeps, and what it does not

**Calibration happens before the files arrive**, in Siril, PixInsight or
N.I.N.A. The library does not stack or calibrate anything. What it keeps:

| | Kept | Why |
|---|---|---|
| Calibrated lights | yes | They are the archive. |
| Master bias, master dark | yes, shared | They describe the camera — its read pattern, its thermal signal at a gain, offset, temperature and exposure — so one master serves every night and every project shot with the same settings. |
| Raw lights | no | Calibrated before import; the calibrated light is what is kept. |
| Raw bias, darks, flats, dark-flats | no | Stacked into masters by the tool that calibrated the lights. |
| Master flats | no | A flat describes one night's optics — dust, focus, rotation — and was applied before the lights arrived. Keeping it would only invite reusing it where it does not fit. |

## What it does

**Sessions** — a session is one night's imaging, and the unit you import into.
Create one (name, date and site all optional) and add its calibrated lights: a
folder on the server is walked, or files are dragged into the browser. Files are
**copied** into the managed tree and verified by hash; deleting the originals is
opt-in per import. Re-scanning the same folder is a no-op.

**Only lights get in.** A folder of calibrated output usually holds more than
the lights — the raw darks next to them, the masters Siril built, an integration
— and each of those is **skipped with its reason**: *"raw dark frame: calibration
frames are not archived — build a master and import it on the Masters page"*,
*"an integration of 40 frames, not a single sub"*. PixInsight's `.xisf` and
Siril's single-file FITS sequences are refused with a message rather than
half-read. A skipped file is never deleted, whatever the import was told to do
with the files it keeps.

**Lights that look raw** — integer samples, and nothing in the header that a
calibrating tool writes (`CALSTAT`, `PEDESTAL`, a calibration `HISTORY` line,
Siril or PixInsight as the program, Siril's `pp_` prefix) — are imported with a
warning and flagged, never refused: the heuristic cannot be certain, and you can.
**The same sub calibrated twice** is a different file with a different hash, so
it is caught by camera, start time and exposure instead, and flagged too.

Calibrated lights are typically 32-bit floats in `[0, 1]`, and may be debayered
colour images. Both are handled: thumbnails and star measurements use the mean of
a colour light's three planes, and saturation is judged on the normalised scale
rather than against the camera's 65535 ADU ceiling.

**Projects** — a project is a target shot through one optical train: the frames
that integrate together. The same object through a different scope or camera is
a different data set, so it is a different project. Projects are made for you
the first time a light of that target arrives through that train; you name them
and see integration per filter and per mosaic panel, and the sessions that fed
them.

**The master library** — import a master bias or dark built anywhere (Siril,
WBPP, N.I.N.A., a dark library from three seasons ago), by server path or upload.
It is filed under `data/masters/` by camera and settings, never under a session,
and from then on it is **suggested for every session and project it fits**.

*Which master fits?* is computed on demand, for a session, a project, one frame,
or settings you type in. Lights are bucketed by camera, binning, gain, offset,
size, readout mode, exposure and temperature, and every master of that camera is
scored. Bias needs an identical signature and has no age limit. A dark also has
to match the exposure (or be bias-subtracted and scalable within 0.25–4×), and
the temperature: a cooled camera's darks are compared on the setpoint within an
age limit, an uncooled camera's on the measured sensor temperature — and a master
with no temperature is penalised rather than assumed equal. The best master is
shown with the rules that priced it; when nothing fits, the nearest misses and
the rule that refused each one: *"dark is 300s but the light is 180s, and it is
not marked scalable (only a bias-subtracted dark may be scaled to another
exposure)."*

Three things about a master are asked rather than guessed, because no header
answers them reliably: its **type** (`Master Dark` and the plain names are read,
so this is usually blank), whether its **bias has been subtracted** — the only
thing that decides whether it may be scaled to another exposure — and, when the
stacking tool dropped them, its **exposure** and **temperature**. A master with
no `INSTRUME` is **refused** rather than filed under "Unknown camera", where it
would never fit anything, and every import says how many lights share its
signature, so a master that will never be suggested says so at import time.

**Import overrides** — a few things genuinely cannot be read reliably from a
header, so the import form lets you assert them instead. All optional:

| Field | What it does |
|---|---|
| Target | Files every light in the import under one target, whatever `OBJECT` says. For when the header holds a sequence name, or nothing. |
| Panel number | Puts every light on one mosaic panel, for the layout where each panel was captured into its own folder. |
| Split panels by pointing | Last resort for frames with no panel number anywhere: pointings outside every known panel become new panels. |

They are recorded on the job, so the import history still explains itself weeks
later. A frame from another night than the session's is imported and reported; a
frame from another optical train is held and asked about, because the train
decides which project it counts towards.

**Field identification** — a light whose `OBJECT` card is a sequence name, or
blank, is not lost. Where the telescope pointed is read from the header's WCS,
or recovered by plate solving with [ASTAP](https://www.hnsky.org/astap.htm) when
the header has none, and matched against a bundled catalogue of ~14 000 deep-sky
objects (Messier, NGC, IC, Sharpless, Barnard, Lynds). The result is a
**suggestion, never an assignment**: the session page lists one row per object —
*"M 31 · 42 frames · 3h 30m"* — and you accept, rename or dismiss each one on its
own. Accepting one puts the frames in a project.

Renaming is always allowed and the catalogue's names come along: call M 31
"Andromeda, autumn 2026" and the next import's `OBJECT='M31'` still lands on the
same target.

Plate solving is optional. Without ASTAP installed, header coordinates and
identification work exactly as described; only the frames whose headers carry no
pointing at all go unnamed.

**Quality** — each light gets a stretched JPEG preview plus HFR, FWHM,
eccentricity, star count and background statistics, computed by a pure-Rust star
detector. These are deferred, so frames appear in the browser within seconds of a
scan starting and the images fill in behind you.

**Mosaics** — every light belongs to a panel; a simple target just has one. The
panel number is read from `OBJECT`, which is where capture software records it:
the KStars mosaic tool writes `M 31-2`, N.I.N.A.'s framing wizard writes
`M 31 Panel 2`. That is far more reliable than inferring panels from where the
telescope was pointing, which cannot distinguish a mosaic from the same target
reframed — so pointing-based splitting is off unless you ask for it. The `-<n>`
form is only read as a panel when what precedes it is already a complete
catalogue designation, so `Sh2-240` stays one target.

**Exporting a session** — one streamed zip: the session's calibrated lights in
its own folder tree, and a `manifest.json` carrying the database rows behind
them — the site, the Bortle, the seeing, the projects, why a frame was rejected —
plus which masters fit each kind of light. The masters themselves are opt-in:
they are shared, large, and probably already on the machine the archive is going
to. Nothing is buffered and no temporary archive is written; the size is shown
before the button, not after it.

On disk, a night is one directory, named by session **id** and nothing else — a
night typed a day off or a site renamed is an `UPDATE`, not a walk over every
file:

```
data/
├── sessions/12/lights/m-31/p00/esprit100-asi2600mm/ha/…
└── masters/dark/zwo-asi2600mm-pro/b1x1_g100_o30/master_dark_300s-m10c-b1x1_….fits
```

## Building

Needs `rustup`, `cargo` and `just`.

```sh
just install     # wasm target, trunk, and the Tailwind standalone binary
just build       # frontend (trunk) + server (cargo)
just run         # build, then serve on :8090
```

Development, two terminals:

```sh
just dev-wasm    # trunk watch — rebuilds WASM and CSS on change
just dev-server  # cargo run, serving astro-web/dist
```

Then `just check` for a fast typecheck of all three crates and `just test` for
the suite.

### Libraries from before the calibrated-lights rework

Earlier versions archived raw frames and built masters themselves. There is no
migration from such a library: its raw frames have no place in this one. The
server recognises an old database at startup and refuses it with instructions
rather than a migration error. Move `library.db` (with its `-wal` and `-shm`
files), `data/` and `thumbs/` out of the library root, calibrate the raw frames
in Siril, PixInsight or N.I.N.A., and import the results; import your master
bias and darks on the Masters page.

## Docker / NAS

The image builds both halves (Trunk frontend, cargo server) and ships only the
binary plus `dist/` on `debian:bookworm-slim`.

```sh
cp .env.example .env      # set ASTRO_LIBRARY_PATH, PUID/PGID for the NAS share
docker compose up -d --build
```

Prebuilt `linux/amd64` and `linux/arm64` images are published to GHCR by
`.github/workflows/docker.yml`, which runs on `v*` tags only — `git tag v0.1.0
&& git push --tags` cuts a release tagged `:0.1.0`, `:0.1` and `:latest`.
Ordinary pushes to `main` publish nothing; use the workflow's *Run workflow*
button for an off-tag build. On the NAS, pull instead of building:

```sh
docker pull ghcr.io/OWNER/astrophoto-manager:latest
```

Set `ASTRO_IMAGE` in `.env` to that reference and drop the `build:` block from
`docker-compose.yml`. Packages are private on first publish — make it public
once under *Package settings → Change visibility* on GitHub, or the NAS cannot
pull without credentials.

The library lives on the `/library` volume — database, FITS tree, thumbnails —
so the container itself is disposable. `PUID`/`PGID` must match the owner of
that share, otherwise ingest fails on the first write. Building needs a few GB
of RAM; on a low-power NAS build the image elsewhere and push it, or use
`docker buildx build --platform linux/arm64`.

## Layout

| Crate | What it is |
|---|---|
| `astro-core` | Pure logic, compiles to wasm32: the FITS reader, the header mapping (including what is archived and what is turned away), the star detector, and the master-matching rules and their wire types. No database, no filesystem. |
| `astro-server` | axum + tokio + sqlx. Ingest, resolution, master import and suggestions, the HTTP API, and static file serving. |
| `astro-web` | Leptos CSR frontend, built by Trunk. Deserializes the master suggestions into the same `astro-core` types the server serialized, so a change of shape breaks the build rather than the browser. |

`migrations/0001_initial.sql` is the schema and is heavily commented — it is the
best single place to understand the data model.

### Notable decisions

- **Calibration is not the library's job.** Siril and PixInsight calibrate
  better than a second implementation would, and the people using them already
  have settings they trust. The library keeps the result, keeps the masters that
  are worth reusing, and answers which master fits — the part those tools do not
  remember for you.
- **Masters are shared, and suggested rather than assigned.** A master bias or
  dark describes the camera, not a night, so nothing about it belongs to a
  session. Which master fits is computed on demand from the rules in
  `astro-core/src/calibration.rs` and never stored: it changes with every import,
  and nothing downstream depends on it.
- **Flats are not kept.** A flat is the one calibration frame tied to one
  night's optics; it was applied before import, and a stored flat is an
  invitation to apply it where the dust has moved.
- **The FITS reader is hand-written.** `fitsio` binds the cfitsio C library,
  needs a C toolchain, cannot target wasm32, and hard-errors on the malformed
  headers real software produces. The subset needed here is a few hundred lines,
  and the library never writes FITS at all.
- **A project is a pair, not a column.** A project is (target, optical train);
  frames carry those two ids and nothing else, and two triggers keep a project
  row for every pair in use — so no code path that changes a frame's target or
  train can forget its project.
- **Skipped rather than guessed.** A raw dark, a master, a stack or a FITS
  sequence in an import folder is turned away with its reason. A light that only
  *looks* raw is imported with a warning, because the evidence is a heuristic.
- **The row is committed before the file is moved.** A crash then leaves an
  orphaned *row*, findable with one indexed query, rather than an orphaned *file*
  that would require re-hashing the whole library to find.
- **Scoring is a sum of penalties, lower is better**, so a new rule can be added
  without rebalancing the existing ones. Zero is a perfect match.
- **Files are kept byte-for-byte.** `content_hash` is a file's identity, and its
  path and thumbnail both key on it, so nothing rewrites a file in place — not
  even the plate solver, which writes a sidecar.
- **A plate solve never assigns a target.** It says where the telescope pointed,
  which is not the same fact as what the picture is *of* — a field holds several
  catalogued objects, and a reframing is indistinguishable from a different
  target. So the solve produces a suggestion and a human accepts it. See
  `astro-server/src/identify.rs`.
- **The deep-sky catalogue is its own table, not rows in `targets`.** `targets`
  is the list of objects you are imaging; the catalogue is the list of objects
  that exist.

## Configuration

Every option is a flag with an environment variable equivalent; see
`astro-server/src/config.rs`.

```sh
astro-server --library-root ~/astro-library --http-addr 0.0.0.0:8090
```

Master-matching thresholds (temperature tolerances, dark age limit, exposure
tolerance and scaling bounds), the mosaic clustering fraction, identification
confidence and trash retention live in the database's `meta` table and can be
changed without a rebuild. The defaults are documented in
`astro-core/src/calibration.rs` and `migrations/0001_initial.sql`.

### Plate solving

The Docker image bundles ASTAP and the compact **d05** star database (~107 MB).
That is the smallest database that still solves ordinary deep-sky fields —
measured against d50 on fields from 3° down to 0.4°, it gave identical solutions
in the same time, at a seventeenth of the size. For a local build:

```sh
just astap-dev                    # astap_cli + d05 into ~/astap
export ASTRO_ASTAP_BIN=~/astap/astap_cli ASTRO_ASTAP_INDEX_DIR=~/astap
```

Solving is skipped, with a line in the startup log, when the binary is absent or
`ASTRO_SOLVE_ENABLED=false`. `ASTRO_SOLVE_BLIND=true` enables all-sky solving for
frames with no pointing at all — accurate but minutes per frame, so it is off by
default. A deeper database — d50 unpacks to 1.8 GB, h17/h18 are larger — is only
needed for very narrow fields, and should be mounted rather than baked into the
image; see the commented volume in `docker-compose.yml`, or rebuild with
`--build-arg ASTAP_INDEX=d50`.

The bundled object catalogue is generated by `scripts/build_dso_catalog.py`
(`just dso-catalog`) and committed, so builds and tests never need the network.
Attribution is in `astro-server/data/dso.LICENSE`.

## Not in this version

Calibration, registration and integration are out of scope: lights arrive
calibrated, and are handed back out to a stacker (Siril, PixInsight, APP) for
the rest. Which master *actually* calibrated a light is not recorded — the
library cannot know, and nothing in a calibrated header says so reliably.
PixInsight `.xisf` files, Siril FITS sequences and tile-compressed `.fz` files
are refused with a message rather than mis-read.
