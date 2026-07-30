# Astrophoto Manager

A self-hosted web tool for managing a FITS astrophotography library. It ingests
your captures, reads their headers, files them into a canonical directory tree,
records every metadata field in SQLite, and answers the questions that actually
come up at the telescope:

- How much integration do I have on this target, with this gear, through this filter?
- Which darks, flats and bias frames apply to these lights — and *why*?
- Which subs should I throw away?

```
┌──────────────┐   scan / upload   ┌──────────────┐        ┌─────────────┐
│ Ekos capture │ ────────────────▶ │ astro-server │ ─────▶ │ library/    │
│ directory    │                   │  axum+sqlx   │        │  data/…     │
└──────────────┘                   └──────┬───────┘        │  thumbs/…   │
                                          │ REST + SSE     │  library.db │
                                   ┌──────▼───────┐        └─────────────┘
                                   │  astro-web   │
                                   │ Leptos/WASM  │
                                   └──────────────┘
```

## What it does

**Ingest** — point it at a folder on the server and it walks the tree, or drag
files into the browser. Files are **copied** into the managed tree and verified
by hash; deleting the originals is opt-in per import job. Re-scanning the same
folder is a no-op, so you can point it at your capture directory as often as you
like.

**Metadata** — every FITS card is archived verbatim, and the fields that matter
are mapped into columns with the vendor quirks handled (see
`astro-core/src/headers.rs`). Frames Ekos writes into the capture directory but
which are not science data — focus runs, alignment exposures — are skipped rather
than counted.

**Import overrides** — a few things genuinely cannot be read reliably from a
header, so the import form lets you assert them instead. All optional:

| Field | What it does |
|---|---|
| Frame type | Files everything in the import as lights, darks, flats, bias or dark-flats, whatever `IMAGETYP` says — and whether or not it says anything. Pick one from the row of buttons above the scan and upload controls. |
| Target | Files every light in the import under one target, whatever `OBJECT` says. For when the header holds a sequence name, or nothing. Calibration frames are unaffected. |
| Date (night of) | Assigns everything to that session, and lets frames with no `DATE-OBS` be imported at all. Each frame keeps its own timestamp where it has one. |
| Panel number | Puts every light on one mosaic panel, for the layout where each panel was captured into its own folder. |
| Split panels by pointing | Last resort for frames with no panel number anywhere: pointings outside every known panel become new panels. |

They apply to the folder scan and to uploads alike, and are recorded on the job
so the import history still explains itself weeks later.

The frame type is the one that decides whether a file can be imported *at all*.
`IMAGETYP` is usually present and every spelling of it we have met is understood,
so the default — read it from the header — is normally right; but a DSLR
conversion or a script's output often carries none, the directory-name fallback
only fires when the directory happens to be called `Darks`, and the file was then
**skipped** with no way to answer the question. Choosing a type answers it. It
wins outright, including over a header naming something we would otherwise refuse
to import: it is an assertion you typed about files you chose. The protection
against sweeping up focus runs and alignment exposures still applies to every
import that leaves it unset, which is all of them by default.

**Field identification** — a light whose `OBJECT` card is a sequence name, or
blank, is not lost. Where the telescope pointed is read from the header's WCS,
or recovered by plate solving with [ASTAP](https://www.hnsky.org/astap.htm) when
the header has none, and matched against a bundled catalogue of ~14 000 deep-sky
objects (Messier, NGC, IC, Sharpless, Barnard, Lynds). The result is a
**suggestion, never an assignment**: the session page lists one row per object —
*"M 31 · 42 frames · 3h 30m"* — and you accept, rename or dismiss each one on its
own. A session is open, so a night holding three objects produces three rows.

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

**Calibration matching** — every light is matched to the best available bias,
dark and flat, with the reasoning attached. When nothing matches, the nearest
miss and its rejecting rule are reported: *"dark is 300s but the light is 180s,
and it is not bias-subtracted so it cannot be scaled."*

The central rule is that **calibration is session-owned**. A session's bias,
darks, flats and the masters built from them belong to that session and calibrate
that session's lights — nothing else. The matcher refuses a candidate from another
session for every role, before it looks at temperature, exposure or age, and the
data model enforces the same thing structurally: every calibration group carries
its session as part of its identity, so there is no set for two nights to share.

Two things follow. What a night produced is answerable — "which frames calibrated
this light" can only reach inside one session, which is what makes a session an
archivable unit rather than a view onto shared state. And reuse becomes an act
rather than a coincidence: to calibrate tonight's lights with last month's master
dark you **copy** that master into tonight's session, and what you get is a file
of your own with the source master recorded in its header. Nothing is reused
because two signatures happened to line up.

The cooled/uncooled distinction still decides how a dark is *compared* — a cooled
camera holds a commanded setpoint, so its darks are matched on `SET-TEMP` under an
age limit, while an uncooled one tracks ambient and only its measured `CCD-TEMP`
means anything. It no longer decides reuse. Before, a cooled camera's darks
accumulated into one shared, sessionless group — the dark library — and a bias
group was shared always; migration `0011` split those per session and the matcher
stopped honouring them.

On disk, everything you shot is filed under the session it was shot in — one
night, one directory, calibration included — so a session is a self-contained
unit that can be copied, archived or handed over whole:

```
data/sessions/12/
├── lights/m-31/p00/esprit100-asi2600mm/ha/…
├── flats/esprit100-asi2600mm/ha/…
├── darks/zwo-asi2600mm-pro/b1x1_g100_o30/300s_m10C/…
├── bias/zwo-asi2600mm-pro/b1x1_g100_o30/…
├── masters/dark/zwo-asi2600mm-pro/…
└── calibrated/lights/m-31/p00/esprit100-asi2600mm/ha/…
```

The directory is the session **id** and nothing else. A night typed a day off or
a site renamed is then an `UPDATE`, not a walk over every file the session owns;
the only edit that ever moves a frame is reassigning it to a different session.
What the session *is* — its night, its site, its name — lives in the database
and in the UI.

Masters live inside the session too, in its own `masters/` subtree. They used to
be the one exception — a shared `data/masters/` tree, because one master dark was
built from and used by many nights — and since ownership makes that untrue, the
exception is gone. A session directory is now genuinely everything that session
owns.

**Exporting a session** — the Export panel hands the whole night over as one
streamed zip: the frames in the session's own folder tree, the masters the
session owns, and a `manifest.json` carrying the database rows behind them. The
reason it is not `zip -r data/sessions/12` is the manifest: the site, the Bortle,
the seeing, which train shot what and why a frame was rejected are in the
database, not in any FITS header, and the manifest is what keeps them once the
archive leaves this program.

Nothing is buffered and no temporary archive is written, because a session is
routinely tens of gigabytes; the zip is produced into the response as it is sent.
The size is shown before the button, not after it. Entries are stored
uncompressed by default: FITS from a cooled sensor is close to incompressible, so
compressing costs a long wait for a few percent. Calibrated lights are opt-in —
derived from what is already in the archive, and roughly a doubling of it.

Every category is a checkbox, including the frames themselves, so the other
common ask — the calibrated lights alone, ready to hand to a stacker — is the
"Calibrated lights only" button rather than a fifty-gigabyte download of what
they were made from. The frame rows stay in `manifest.json` even then, with a
null `export_path`: a calibrated file's exposure, target and pointing live on the
row it came from, so dropping them would make the archive unreadable.

**Building this session's masters** — a session has a Build masters panel with
the same form the Calibration tab uses: combine, rejection, normalization,
pedestal, bit depth, minimum frame count, bias subtraction. What it changes is the
scope: it offers exactly the calibration sets this session owns — bias, darks,
dark-flats, flats, and never the lights, which are integrated elsewhere and not
with these settings — so the night you just imported becomes masters without going
hunting for its group numbers. The masters it builds are the session's own, filed
under it and matched to its lights.

Next to it, in the order the two are done, is **Calibrate lights** for the same
session: `(light − bias − k·dark) / flat`, with the dark scaling, flat
normalization, cosmetic correction and output depth the Calibration tab offers,
applied to this session's lights only. Stacking re-runs the matcher when it
finishes, so by the time a build reports "done" the plan under the calibrate
button already reads *"42 of 60 lights ready"* — and the ones that are not say
why.

**A calibrated light never replaces the light it came from.** The original FITS
is never modified — its content hash is its identity, and its library path and
thumbnail both key on it — so calibration *adds* a file: the session grows a
`calibrated/lights/…` subtree mirroring its own `lights/…` tree, folder for
folder, and both stay side by side under the session. `diff -qr lights
calibrated` answers "what have I calibrated so far", the `_cal` in each filename
keeps a file identifiable as derived once it escapes into a stacking tool's import
folder, and recalibrating with different settings writes a new file beside the old
one rather than over it — the calibrated frame is named by its *own* hash, which
is what lets a recalibration supersede rather than overwrite.

**Copying a master into another session** — the sanctioned way to use one night's
calibration on another. The Masters panel copies in both directions: *Copy to
session…* on a master you own, and *Copy one in* to take a master from any other
session. What arrives is a real file inside the receiving session with the same
pixels, and the copy is what its lights are matched against.

It is a copy rather than a second pointer at one file for two reasons.
`content_hash` stays the identity of a master, rather than degrading into "these
bytes exist somewhere" with a refcount deciding when a file may be deleted; and
deleting or archiving a session can never reach into another one. The bytes cannot
be identical — the hash is UNIQUE — so the copy's header carries three added
cards, `SESSION`, `MSTRCOPY` and `COPYHASH`, naming the session that owns it and
the master it came from. The data unit is copied untouched, so the pixels are
bit-identical and every card the original carried survives; only the header grows.
Since those cards depend on nothing but the source and the target session, copying
twice is a no-op rather than a second quarter-gigabyte file.

Pinning a candidate by hand does *not* bypass this. Every other rejection is
overridable — the flat age limit, the exposure level, a rotation you know was
harmless — because those are heuristics about quality and you may know better.
Ownership is not a heuristic, and a pin is exactly what the matcher stops
re-examining, so a cross-session pin is refused with the copy named as the way
forward.

**Importing a master you already have** — a session's Masters panel takes a
master dark, bias, flat or dark-flat that was built somewhere else — Siril, WBPP,
N.I.N.A., or a dark library from three seasons ago — and files it exactly like
one built here. Give it a path on the server (preferred: a 32-bit master is
easily a quarter of a gigabyte) or upload it. From then on nothing downstream can
tell the difference; `built_by` records where it came from.

Three things are asked rather than guessed, because no header answers them
reliably: which **type** it is (`Master Dark`, `MASTERFLAT` and the plain names
are all read, so this is usually blank), whether its **bias has already been
subtracted** — which is the only thing that decides whether it may be scaled to
another exposure — and which **session** it belongs to, which is the point. The
session is required, not optional: a master owned by nobody is refused by the
matcher for every light, so accepting one would file a file that silently never
calibrates anything.

A master whose signature matches no light is the failure mode worth naming: the
matcher's lookup simply returns nothing, and the result is a file that visibly
imported and silently never calibrates anything. So a master with no `INSTRUME`
is **refused** rather than filed under "Unknown camera", and every import counts
the lights that share its signature and says so. Missing `GAIN`, missing
`FILTER`, an unknown frame count — each comes back as a warning next to the
imported file rather than as silence.

**Mosaics** — every light belongs to a panel; a simple target just has one. The
panel number is read from `OBJECT`, which is where capture software records it:
the KStars mosaic tool writes `M 31-2`, N.I.N.A.'s framing wizard writes
`M 31 Panel 2`. That is far more reliable than inferring panels from where the
telescope was pointing, which cannot distinguish a mosaic from the same target
reframed — so pointing-based splitting is off unless you ask for it.

The `-<n>` form is only read as a panel when what precedes it is already a
complete catalogue designation, so `Sh2-240` stays one target rather than
becoming panel 240 of `SH2`.

Flats carry a panel too, when their name has one, so per-panel flat sets are
matched per panel. It is a strong preference rather than a requirement: a flat
set describes the optical train, so unless the camera moved between panels
(which the rotation rule catches) one set works everywhere — and a panel whose
own flats were never shot borrows a neighbour's rather than going uncalibrated.

**Overriding a match** — in the Calibration tab, clicking any coverage cell lists
every candidate for that role, scored, *including the rejected ones and the rule
that rejected them*. Picking one pins it to every light in that row and it
survives later re-matching, until you press "Back to automatic". This is the way
out of cases the rules get wrong — flats older than the age limit when the optics
genuinely have not moved, say.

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
| `astro-core` | Pure logic, compiles to wasm32: the FITS parser, the header mapping, the star detector, and the calibration scoring rules. No database, no filesystem. |
| `astro-server` | axum + tokio + sqlx. Ingest pipeline, resolution, the HTTP API, and static file serving. |
| `astro-web` | Leptos CSR frontend, built by Trunk. Depends on `astro-core` for shared types so a schema change breaks the build rather than the browser. |

`migrations/0001_initial.sql` is the schema and is heavily commented — it is the
best single place to understand the data model.

### Notable decisions

- **The FITS parser is hand-written.** `fitsio` binds the cfitsio C library,
  needs a C toolchain, cannot target wasm32, and hard-errors on the malformed
  headers real capture software produces. The subset needed here is ~400 lines.
- **One `frames` table** for all five frame types. The matcher is fundamentally a
  self-join of lights against calibration rows; per-type tables would make it a
  four-way UNION whose column lists must stay in lockstep forever.
- **The row is committed before the file is moved.** A crash then leaves an
  orphaned *row*, findable with one indexed query, rather than an orphaned *file*
  that would require re-hashing the whole library to find.
- **Scoring is a sum of penalties, lower is better**, so a new rule can be added
  without rebalancing the existing ones. Zero is a perfect match.
- **Calibration is session-owned, and reuse is a copy.** A set or a master serves
  the session it was shot in and no other; the matcher refuses everything else
  before it looks at any physics. What makes this workable rather than restrictive
  is the copy: one action gives another session its own file, with the source
  master named in its header. The alternative — sharing by signature — made "which
  frames calibrated this light" a question that could reach anywhere in the
  library, and made a session something you could not archive or delete on its own.
- **A copy is new bytes, not a second row on one file.** `content_hash` is the
  identity of a master, and two sessions pointing at one file would turn it into
  "these bytes exist somewhere" plus a refcount deciding when deletion is safe.
  The copy's header gains three provenance cards and its data unit is copied
  verbatim, so the pixels are bit-identical and the hash is legitimately different.
- **Masters and calibrated frames are content-addressed and deterministic.**
  Nothing written into a derived FITS header reads the clock, so re-running an
  identical stack produces identical bytes — which turns the `content_hash`
  unique constraint into "already built" rather than a second copy on disk.
- **Stacking is never automatic.** Rejection settings, normalization and bit
  depth change the result and depend on things the server cannot see, so they
  are a form with a live preview rather than a default applied on import.
- **Calibration happens in the CFA domain.** Debayering before calibration
  spreads a defect across its neighbours before it has been removed, so masters
  and calibrated lights both keep `BAYERPAT` and stay mosaiced.
- **A plate solve never assigns a target.** It says where the telescope pointed,
  which is not the same fact as what the picture is *of* — a field holds several
  catalogued objects, and a reframing is indistinguishable from a different
  target. So the solve produces a suggestion and a human accepts it. See
  `astro-server/src/identify.rs`.
- **The deep-sky catalogue is its own table, not rows in `targets`.** `targets`
  is the list of objects you are imaging; the catalogue is the list of objects
  that exist. Merging them would put 14 000 rows in every target dropdown and
  break the position lookup, which is only meaningful because it insists on a
  single hit.
- **The solver is never allowed to rewrite a FITS file.** ASTAP's `-update` would
  edit the header in place, changing the bytes that the content hash, the
  library path and the thumbnail cache all key on. It writes a sidecar instead.

## Configuration

Every option is a flag with an environment variable equivalent; see
`astro-server/src/config.rs`.

```sh
astro-server --library-root ~/astro-library --http-addr 0.0.0.0:8090
```

Matching thresholds (temperature tolerance, flat age limit, mosaic clustering
fraction, identification confidence) live in the database's `meta` table and can
be changed without a rebuild. The defaults are documented in
`astro-core/src/calibration.rs` and `migrations/0006_*.sql`.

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

Registration and alignment are out of scope: calibrated frames are handed to a
stacker (Siril, PixInsight, APP) to be registered and integrated. Calibrating a
frame from a cropped readout is refused rather than mis-aligned, since the
masters are full-frame and nothing here re-indexes them. Tile-compressed `.fz`
files are refused with a message rather than mis-decoded.
