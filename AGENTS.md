# AGENTS.md — PHASE

PHASE is a **Windows desktop app** (Rust + `egui`/`eframe` 0.27) for the Poly Haven team to move
**HDRI/Texture asset folders** between the Local working drive, the production NAS, and an archive
drive, while keeping each asset's workflow status in sync with the Notion-backed admin backend.
It also ingests photos off camera memory cards onto the NAS (see **Card ingest**) and sorts them into their To-do assets (see **Sorting ingests**).

Licensed **GPL-3.0-or-later** (see `LICENSE`); `NOTICE` records the LGPL-2.1 `rawler` dependency.

## Build / run / test
- `cargo build` → `target\debug\phase.exe`; `cargo build --release` → `target\release\phase.exe`.
- `cargo test` (~400 tests, fast; the heavier ignored ones are listed under **Playground and headless UI tests**). `cargo clippy` has ~9 **pre-existing** warnings (auth/notion/mod) — don't treat as new.
- `[profile.release]` deliberately does **not** set `panic = "abort"`: card ingest wraps every RAW
  decode in `catch_unwind` because `rawler` panics on some malformed files, and detecting those
  without taking PHASE down with them is the entire point of decoding them.
- Toolchain: **Rust MSVC** (Windows-only; `build.rs` sets the icon via `winres`, `main.rs` uses the windows subsystem).
- **Gotcha:** if the app is running it holds a lock on `target\debug\phase.exe`, so `cargo build` fails at link with `Access is denied (os error 5)`. Stop the process first (`Stop-Process -Name phase -Force`); compilation already succeeded if you see this.
- Debug builds hit the backend at `http://localhost:3001/`; release builds hit `https://admin.polyhaven.com/` (`auth::phase_api_base_url`).
- Runtime data in `%APPDATA%\phase\`: `config.toml` (+`.bak`), `phase.log`, `cache\thumbnails\`, `sort_session.json`.
  **Debug builds read and write `config.debug.toml` instead**, so a `cargo run` instance never
  shares the installed copy's Auth0 tokens — Auth0 rotates the refresh token on use, so sharing
  one file makes whichever instance refreshes second present a spent token, take a 403, and pop
  a browser login at whoever is using the real app. Expect to log a debug build in separately.

## Architecture
- `src/main.rs` — `eframe::run_native`; logging via `simplelog`; per-frame `update()` = `pump()` then `draw()`.
- `src/ui/` — all UI. `mod.rs` holds **`AppState`** (≈90-field god-object) + `pump`/`draw`. Other modules: `table` (asset grid + rows), `jobs` (transfer dispatch), `scripts` (context menu + admin HDRI scripts), `dialogs` (modals/settings), `thumbnails`, `file_watcher`, `validation` glue, `menu`, `layout`, `colors`, `textures` (SVG icon loaders).
- `src/copy/` — transfer engine: `plan` (walk+classify), `job` (worker threads), `engine` (BLAKE3 stream copy + verify).
- `src/validation/` — background asset checks (`root_entries`, `local_freshness`, `needs_review`).
- `src/ingest/` — memory-card ingest: `scan` (walk + classify + pair), `exif` (Make/Model/orientation),
  `thumb` (RAW decode → 64px JPEG), `job` (two-stage worker pools), `manifest`, `log` (card summary).
  UI lives in `src/ui/ingest.rs`.
- `src/sort/` — sorting ingests into assets: `shots` (EXIF cache), `group` (bodies → sessions → sets → brackets), `matcher` (evidence scoring and proposals), `session` (connections, overrides, undo), `slug`, `solar`, `job` (the moves), `eval` (tests against a real trip). UI lives in `src/ui/sort.rs`.
- `src/playground.rs` — `--playground <dir>`: every root, the config, the cache and Notion itself redirected into a sandbox folder.
- `src/{auth,notion,polyhaven,config,cache,slug,updater,removable_media,taskbar}.rs` — Auth0 login, admin API,
  public-API published-slug cache, config, JSON cache, slug parse/validate, self-update, card detection,
  Windows taskbar progress.

### Concurrency model (important)
All slow work runs on **background threads** and reports back via **`mpsc` channels stored in `AppState`**.
`pump()` drains every channel each frame (jobs, plan_jobs, verifications, archive_deletes, validation, thumbnails,
notion fetch, auth, update check, …). `draw()` requests repaints while work is in flight (incl. while unfocused, for the watcher). Keep this pattern: spawn thread → push receiver into an `AppState` map → drain in `pump()`.

## Domain model
- `notion::Asset { page_id, slug, author(s), author_profiles, url, status: Option<AssetStatus> }`.
- `AssetStatus { id, name, color, group, sort_order }`; `StatusGroup { ToDo, InProgress, Complete }`. **"Done" is a status *name* in the `Complete` group** — gate "finished" features on `group == Complete`, not the name.
- `AssetType { Hdris, Textures }`; `folder()` → `"HDRIs"`/`"Textures"`.
- Path roots (config): `prod_root`=`P:\Assets`, `local_root`=`C:\PHASE`, `archive_root`=`A:\` (note: archive has **no** `Assets` segment). Helpers: `prod_root_for/local_root_for/archive_root_for(AssetType)`.
  - Prod/Local asset dir: `{root}\{HDRIs|Textures}\{slug}`; Archive: `{archive_root}\{HDRIs|Textures}\{slug}`.
  - Per-asset subfolders: `raw`, `staging`, `work`. Primary file: `staging\{slug}.exr` (→`.hdr` fallback) for HDRIs, `staging\{slug}.blend` for Textures (`table::asset_file_path`). Thumbnail: `staging\renders\primary.png`.
- `RowKey { asset_type, slug }` identifies a row/asset everywhere.

## Transfer pipeline (`TransferKind { Push, Pull, Archive, Unarchive }`)
One unified pipeline; differs only by roots, progress color/direction, and post-copy steps:
`start_job`/`start_archive`/`start_unarchive` → **plan_jobs** (thread builds a `Plan`) → `spawn_copy_job` → **jobs** (copy workers) → terminal step. Per-asset concurrency (keyed by `RowKey`); the row's ✕ sets `progress.cancel`.
- **Verify timing** (`copy/engine.rs`, BLAKE3): Pull/Archive/Unarchive verify **inline** per file (`spawn_immediate_verify` / `copy_one_file`); Push copies deferred then runs a **separate** verify pass (`spawn_verification` → `verifications` map, shown by the small bottom-edge bar). Copy-level `Direction { Push, Pull }` only encodes verify timing — don't confuse with `TransferKind`.
- **Archive** = Prod→Archive, skips `*.tif/.tiff` anywhere under `work/` (`build_archive_plan`/`is_work_tif`); after a fully-verified copy it deletes the whole Prod slug folder via **`delete_prod_after_archive`** (a re-scan safety gate that refuses to delete any file not archived/verified and not a work-tif). Then tracked in `archive_deletes`.
- **Unarchive** = Archive→Prod, non-destructive (archive copy kept).
- Conflicts: dialog for Push/Pull; auto-overwrite (source authoritative) for Archive/Unarchive.
- UI: full-row "wash" = copy progress (Push purple-LTR, Pull blue-RTL, Archive/Unarchive green LTR/RTL); small bottom bar = a separate verify step (today only Push).

## Card ingest (`src/ingest/`, `src/ui/ingest.rs`)

Copies every still image off an inserted card to `{ingest_root}\{card}\` (default `P:\_INGEST`,
config `ingest_root`), **mirroring the card's own folder tree**. The card is usually formatted after
a shoot, so the ingested copy is often the only copy — which is why every stage verifies rather than
trusts, one bad file never aborts a run, nothing is dropped without being counted, and a
`phase_log.txt` is left on the card saying whether it is **safe to format**.

- **Detection** — `removable_media::{list_card_drives, fingerprint}` polled on a background
  thread every 2s focused / 15s not, guarded against stacking. Polling threads must call
  `suppress_no_media_dialogs()`: an empty reader slot still reports `DRIVE_REMOVABLE`, and querying
  it otherwise raises the shell's "please insert a disk" modal. Identity is `signature`; the folder
  name is `friendly_name` (`120GB_671658`). Reformatting a card changes its identity by design.
  - **The screen shows what is plugged in now.** `reconcile_ingest_runs` drops a run whose card
    the last poll did not see, however far through it got — gating on `started` instead meant every
    card ever ingested stayed on screen, so doing three in a row left three regions with one card
    in the reader. Two things outlive the card: a run still copying (its workers are mid-file and
    its remaining files need somewhere to report failing) and one that still owes the manifest a
    write (that record is what stops the next ingest re-copying verified files). Both clear within
    seconds. Removal is noticed the same way for our own eject, Windows' "Safely Remove", and
    yanking the reader — the poll simply stops seeing the drive.
  - **`DRIVE_REMOVABLE` is not enough.** CFexpress readers are USB-to-NVMe bridges and hand the
    card over as an ordinary **fixed** disk — the Transcend TS-RDE2 reports `DRIVE_FIXED`, so the
    original filter missed a 512 GB card of NEFs entirely and silently. A fixed disk therefore also
    qualifies when `IOCTL_STORAGE_QUERY_PROPERTY` puts it on a hot-pluggable bus (USB/SD/MMC/1394)
    **and** its root holds a `DCIM` folder. Nothing at the device layer separates such a reader
    from a USB SSD, so the `DCIM` check (DCF makes every camera write it) is what stops an external
    backup drive being offered as a card. Removable media skips that check, so a blank card still
    appears as an empty one. The verdict is cached per (drive letter, volume serial) so a
    spun-down USB disk is not woken every poll; the refresh button calls `forget_dcim_cache()`.
- **Scan** — deep walk, extension allowlist (`RAW_EXTENSIONS` / `STILL_EXTENSIONS`; `bmp` is
  deliberately excluded because Magic Lantern installs a folder of them). **JPEGs are dropped when a
  RAW of the same stem sits in the same directory** — per-directory on purpose, since two image
  folders may hold different shots under the same name. Camera names come from *sampled* files: one
  per (directory, name prefix, extension, run of consecutive numbers), not one per file.
  - **Reported in two stages** (`ScanMsg`), because they cost very different amounts. Walking the
    card is quick; working out what each file needs is a `stat` per file against the destination,
    which over SMB is thousands of round trips and the slow part of opening the screen. `Walked`
    hands over the file list as soon as the walk is done, so the header fills in and the grid is
    drawn at full size with one **outline** per file; `Resolved` batches of `SCAN_BATCH` then fill
    those outlines in as the checks land, against a `scanned_upto` watermark. A blank screen saying
    "scanning" told the user nothing about how long they were waiting. Note the scan starts at card
    *detection*, not when the ingest screen is opened, so it is often finished before anyone looks.
- **Two stages, shared pools** (`job.rs`) — stage A copies and hashes the source
  (`copy::engine::copy_one_file_hashed`); stage B reads the destination back **once**, checks the
  hash, and decodes the image from the same buffer. Pools are shared across cards so two cards take
  turns over one link. A file marks purple only when a verify worker actually has it — the hand-off
  queue is `COPY_WORKERS` deep so the grid cannot show more busy files than are really in flight.
  Failures retry, then go red; the run continues. Opposite of `copy/job.rs`, which fails fast.
- **Thumbnails** — `thumb.rs` decodes the **actual sensor data** via `rawler`, not the embedded
  preview: corrupt raw payload leaves the preview perfectly readable, so a preview check would pass a
  ruined photo. Only the decode runs at full size; the CFA is box-averaged straight down to 64px and
  rawler's own white-balance/colour-matrix/sRGB maths then runs on a few thousand pixels. Rendered
  **scene-linear with no exposure normalisation** — these are bracketed HDRI shoots, and a dark frame
  should look dark. `exif::looks_like_raw` gates the decoder: handed 4 KB of zeroes, rawler sniffs
  them into some format and allocates past 6 GB, which `catch_unwind` cannot save you from.
- **Idempotency** — `.phase-ingest.json` in the card's ingest folder records the verified BLAKE3 per
  file. A re-run skips instantly when source *and* destination still match their recorded
  `(size, mtime)` within ±2s; a whole-hour shift (FAT/DST) re-hashes the source instead of re-copying.
  - **The manifest is the only record that a file is done**, so anything it has not recorded is
    copied off the card again — a complete, verified file already on the NAS counts for nothing.
    That makes write *frequency* a correctness-adjacent concern, not a tuning detail: it is flushed
    every `MANIFEST_FLUSH_INTERVAL` (2s) as well as every `MANIFEST_FLUSH_EVERY` entries, and
    `on_exit` writes it synchronously. Flushing on count alone once meant a run killed inside the
    first 50 files left the NAS holding verified files nothing knew about. `flush_manifest` skips a
    card with a write already in flight, so a slow destination coalesces flushes rather than
    queueing them.
- **Where the time goes** — measured, not assumed, and the answer is the hardware. Per
  48.7 MB Nikon NEF in a release build: copy card→NAS 690 ms, read back 536 ms, BLAKE3
  11 ms, RAW decode 382 ms. None of those is the limit. The pipeline is bound by the
  **gigabit NIC**, and because each file is written and then read back for verification it
  costs 97.4 MB of traffic per 48.7 MB file — about 1.3 files/s, so ~27 minutes for a
  2120-file card. Things that were measured and did **not** help: doubling either worker
  pool (within noise), skipping the RAW decode entirely (1.29 vs 1.28 files/s — the decode
  is completely hidden behind I/O), and deepening the hand-off queue. A slow card can bind
  instead: on a USB 2 port the same card read a flat 32 MB/s and that became the ceiling, so
  check the card before suspecting the code. `benchmark_ingest_stages`,
  `benchmark_stage_a_concurrency` and `benchmark_dir_cache` in `ingest::job` measure all of
  this against real hardware.
  - Beware when benchmarking this by hand: reading a file back moments after writing it
    looks like a 1.7x penalty, but only if the reader opens the file *while* it is still
    being written. Reading a completed file is no slower whether it was written seconds or
    hours ago. Likewise, re-reading the same files measures the Windows page cache, not the
    network — always read a set you have not touched.
  - The one lever that would actually move the number is halving the traffic by dropping
    the read-back verification, which trades away the guarantee that what landed on the NAS
    is what was read off the card. That is a deliberate product decision, not a tuning knob.
- **Taskbar** — an ingest runs for most of an hour, so it reports to the shell as well as to the
  window. The button shows an indeterminate bar while a card is being scanned and a filled one while
  it copies (`taskbar.rs`, hand-rolled `ITaskbarList3` COM — nothing in egui/winit wraps it), and
  flashes when the last card settles via `ViewportCommand::RequestUserAttention`, which is winit's
  `FlashWindowEx`. Two things that look like details and are not: the bar counts **both** pipeline
  stages against twice the byte total, because `bytes_verified` only moves when a whole 50 MB file
  lands and a bar fed on it alone sits at zero for the first half-minute; and it is reported in
  thousandths, because one percent of a 36-minute card is 20 seconds of apparently nothing. The
  flash keys off a card *settling*, not off "nothing is running" — cancelling also stops a card, and
  whoever just clicked cancel is already looking at the screen.
- **Eject** — offered only when every file is green. Many multi-slot readers do not implement media
  eject and Windows' own "Safely Remove" fails on them too; that is reported as a note, not a fault,
  because the data is already verified.

## Sorting ingests (`src/sort/`, `src/ui/sort.rs`)

Moves ingested files from `{ingest_root}\{card}\` into `{prod_root}\{HDRIs|Textures}\{slug}\raw\` for the To-do card each dataset belongs to, flat (sub-folders are the processor's job). The header's **SORT INGESTS · N** shows while any manifest entry is neither `sorted_to` nor `ignored`; `start_sort_count` counts on startup, when an ingest settles and after a sort, and never polls (`P:` is SMB).

- **Shot metadata**: `ingest::exif::read_shot` takes DateTimeOriginal, SubSec, Offset, exposure, body serial and GPS from each header (a 32 KB read, with extra window reads only when an IFD pointer lands further in). `sort::shots` caches it per card in `.phase-shots.json`, a sidecar so the ingest manifest keeps a single writer.
- **Grouping is camera-agnostic** (`sort::group`): nothing assumes a bracket size or order. Body = model + serial (a drone whose DNGs and JPGs carry different serials is merged when they interleave; serial-less bodies merge across cards when the numbering carries on). Session = a 20 min gap. A bracket ends when an exposure recurs or on a pause far longer than its own cadence. A set is a run of one exposure configuration, so sun shots, colour charts and test shots come out as sets of their own, which is what automatic `pano`/`sun_shot`/`spare` sub-folders can later build on. Pauses inside a set never split it (measured: they overlap the pauses between assets too much); those over 60 s are only marked as cut points. Bracketed vs fixed exposure is judged on the middle half, so exposure tests at the start cannot flip it.
- **Everything a person does is keyed by file** (`FileId { card, rel }`): cuts, joins, clock corrections, set-asides, dismissals and connections live in `SortSession`, saved to `sort_session.json` (`sort_session.playground.json` in the playground) with snapshot undo/redo. A node is known by its first file, so each connection also carries its node's last file, stamped on every save: after a sort is interrupted part way through a node, `reconcile` follows that to the files left behind. A set merged into another loses its own connection on purpose.
- **Matching** (`sort::matcher`) sums evidence terms, each with a reason the UI shows: camera kind (a hard mask, except sun-shot candidates for aerial cards), Notion `created_time` (the strongest signal; phadmin's `pageToAsset` sends it), GPS, time-of-day words against solar elevation, same-camera order and evening-batch chains. `Date & Time Captured` is never used: it is filled in during processing, after sorting. A pair is proposed only at a score of 5 with a 2.5 margin both ways. Proposals are applied as `Auto` when the screen loads and offered in a dialog after each change a person makes. An unticked suggestion is declined for good (`dismissed`, `declined_splits`); "Not now" only snoozes, until PHASE restarts, and a snoozed one is not quietly auto-applied by the next load either. `sort::eval` replays a real trip against the team's own pre-sort; the bar is zero wrong auto-connections.
- **Names**: a card is always shown, and sorted, under a valid slug (`sort::slug::suggested_slug`: `slug::fix`, repeated `_` collapsed, a trailing `drone` becomes `aerial`). Uniqueness is checked across HDRIs, Textures and Models, against both titles and other To-do cards' pending fixes. A typed name is renamed in Notion at once; an untouched fix only when that card is sorted.
- **The job** (`sort::job::run`) renames Notion titles first and skips a card whose rename fails, rather than make a folder Notion disagrees with. Then, per file: verified copies to any extra cards, a line in the card's `phase_sort_log.txt`, then `fs::rename` into the first card's `raw`. On the SMB share that rename happens on the server: instant, no NIC traffic, mtime kept (os error 17, roots on different volumes, falls back to copy, verify, delete). A clashing name gets its DCIM folder appended (`DJI_0006_102MEDIA.DNG`), and an identical file already there counts as done. Manifest writes are batched as ingest's are.
  - **A move the manifest never heard about must still reach it.** The log line names the destination and every copy, and `recover_from_log` (when the screen loads) writes such moves back into the manifest, not just into memory: the manifest is what stops the next ingest of that card copying the files off it again (`ingest::job::plan_for` honours `sorted_to[0]`). Thumbnails of sorted files are deleted only after the manifests are saved.

## Supporting subsystems
- **Validation** runs on a worker pool over visible assets, debounced after watcher events; results keyed by `RowKey` in `validation_results`. Checks: `root_entries` (expected `raw/staging/work`), `local_freshness` (local newer than prod when needs-review), `needs_review` (required staging files present for review statuses).
- **File watcher** is activity-aware: real-time `notify` watching when the window is active, polling (≈30s→idle) when not.
- **Thumbnails**: source priority Local → Prod → Archive (Archive only when status is Complete); cached by `(mtime,size)`, pruned >60 days.
- **Admin** (`AppState::is_admin`, from the JWT role claim): admin-only HDRI context-menu scripts `Normalize`/`Render` (Python under `~/Poly Haven Dropbox/Assets/PH Utils/Scripts/HDRIs`).
- **Updates** are silent and automatic (`updater.rs`): PHASE checks GitHub on startup and hourly, and installs anything newer straight over its own exe (`self_replace`) without asking — the running process is untouched, so the new version takes over on the next start. `staged_update` then drives a status-bar "click to restart" prompt, shown **only for a minor/major** bump; patches just turn up. Restarting is `restart_requested` → `draw` closes the window → `main::on_exit` relaunches, so the layout is still saved. `AUTO_UPDATE_ENABLED` disables all of this in debug builds, which would otherwise get a release binary written over `target\debug\phase.exe`.
- **"What's new"** (`ui/changelog.rs`) shows the release notes for every version between `config.last_run_version` and the running one, on the first launch after an update (patches included). `last_run_version` is only recorded once the notes actually arrive, so an offline start retries rather than swallowing them — and a version GitHub has no release for (a local build) is never recorded at all. Notes are parsed by a small hand-rolled Markdown subset; see the release conventions below for what renders.
- **Auth**: Auth0 PKCE browser login, callback `127.0.0.1:45873`, **started by a click** in the prompt and never on its own — it opens on any auth failure, transient ones included, and a browser appearing unbidden in front of the user is worse than one click; tokens stored (unencrypted) in `config_path()` (`config.debug.toml` for debug builds), auto-refreshed (`auth::ensure_access_token`, 60s buffer). The refresh token **rotates on every use**, so two instances sharing one config file log each other out.
- **API**: `GET api/phase/assets?type=`, `PATCH api/phase/assets/{page_id}/status`, `…/title`. HTTP via `reqwest::blocking`.
- **Renames** are admin's, not PHASE's (`rename.rs`, `ui/rename.rs`): admin renames the Notion title, the Prod/Archive files and the slug inside the `.blend`, and serves its log at `GET api/phase/renames?since=` (cached in memory, refreshed with the asset lists; `<playground>\notion\renames.json` in a playground). PHASE only follows it. **Guards fail closed**: Sort Ingests (`sort::job::run`'s `Guard`, which re-reads the log as the job starts) and Push/Archive/Unarchive (each re-reads the log first) refuse an asset with a pending rename, a folder that is an old name, or when the log could not be read. A local folder under an old name offers **Update local copy**: unedited (every rewritten file's md5 equals the earliest matching `old_md5` in the chain, or none exists) it renames the folder and old-slug files and fetches the rewritten files from Prod; otherwise it renames only the folder and writes a marker to `rename_conflicts.json` in the app dir, which blocks Push until no file carries an old name (HAT › Change Slug). Name rules and the marker only touch files directly in `staging/` and `staging/textures/`; a row `resolved_by_hand`, or one moving a primary file with no `rewritten` entry (unless imported), counts as edited; the update re-reads the log first and journals its moves (`.phase-rename` files plus `.phase-rename-journal.json`) so an interrupted one is undone before the next. Renaming itself is a "Rename in admin" link to `admin.polyhaven.com/slugCheck`, shown to Editors/Admins.

## Playground and headless UI tests
- **Playground** (`--playground <dir>`, e.g. `E:\tmp\PHASE_playground`): roots point inside the folder, Notion cards come from `<dir>\notion\{hdris,textures,models}.json` and every Notion write (renames, statuses) goes there instead of the API, the config is `config.playground.toml` and the cache `cache-playground`, card detection is off, and a red PLAYGROUND chip shows. Build and prove anything that moves files or writes to Notion here before Prod. `seed_playground_fixtures` writes the fixtures from the Notion cache, plus a Models clash, a pending-fix clash and a pre-filled `raw`.
- **Headless UI** (`ui/visual.rs`, tests only): `Harness` runs the real `pump`/`draw` against synthetic mouse and keyboard events, tessellates with egui and rasterises in software (top-left fill rule, bilinear, premultiplied, like the GPU) to PNG, and records on-screen geometry (`SortScreen::geometry`) so steps can aim at real buttons, sockets and rows. It never touches the screen, so it runs while the machine is in use; its config, caches and Notion writes are kept in its output folder (`config::use_app_dir_for_tests`, `playground::use_dir` over a copy of the fixtures). `sort_screen_walkthrough` (`PHASE_VISUAL_SANDBOX`, `PHASE_VISUAL_OUT`) walks the whole sort screen; look at every PNG it writes for spacing, alignment, contrast and clipping, at the minimum window size too.
- **Playground runs** (`ui/playground_run.rs`, `PHASE_PLAYGROUND_SORT`): `playground_sort_end_to_end` sorts real files (a move, a copy to two cards, a name clash, a pre-filled `raw`, a Notion rename, a restart); `playground_sort_survives_being_killed` kills a child process mid-sort with `TerminateProcess` and finishes after a restart. They refuse any path without "playground" in it or on a share, back the playground up on first use and restore it before each run; `playground_reset` restores it alone. Run with `--test-threads 1`.

## Conventions
- Commits: `feat:` / `fix:` / etc. prefix.
- Releases are built and published **locally** (no CI — a workflow run took ~10 min for a <1 min job). Bump `version` in `Cargo.toml` (the tag derives from it), commit, push the branch, then `pwsh scripts/release.ps1 -Publish -NotesFile <file>` — it tests, builds, packages `dist\phase-v*-x86_64-pc-windows-msvc.zip`, creates the lightweight `v*` tag, pushes it, and creates the GitHub Release with the zip + bare `phase.exe` attached. Commit/tag/push only when asked.
  - **Write the notes yourself, and keep them extremely short.** PHASE shows them verbatim in a small "What's new" box, and long text simply won't be read. Aim for **≤5 bullets of ≤15 words**, one per user-visible change, grouped under `### Features` / `### Fixes` (drop a group if it's empty, drop the headings entirely for a single-bullet release). No preamble, no "## What's new" heading (the dialog supplies one), no explaining the implementation. Cover everything since the previous tag, but a change nobody would notice doesn't need a bullet. Only `### headings`, `- bullets`, `**bold**` and `` `code` `` render — everything else shows as plain text. Omitting `-NotesFile` writes a placeholder to fix up with `gh release edit v* --notes-file <file>`.
  - Don't rename the zip: the in-app `updater` (`self_update`) finds its download by matching the `x86_64-pc-windows-msvc` target in the asset name, and extracts `phase.exe` from the archive root.
- **`Cargo.lock` is gitignored** (so is `/target` and `/docs/superpowers/`) — version bumps touch only `Cargo.toml`.
- **Icons are SVG only.** Text/Unicode characters as icons are forbidden. New icons come from `C:\Git\bootstrap-icons\`, copied into `src/assets/` before use; if nothing there fits, ask the user to approve another source.
  - An icon drawn at about 16 points or less goes through `SmallIcon` / `small_icon`, which rasterises it at its on-screen pixel size. `load_svg_texture` renders at 4x and egui has no mipmaps, so the GPU's bilinear shrink drops thin strokes and a small icon comes out as a few dots.
- Match surrounding style; new background work should follow the thread→channel→`pump()` pattern, and new per-asset settings go in `config.rs` + the Settings dialog (`dialogs::settings`).
