# PHASE

![PHASE screenshot](https://u.polyhaven.org/6kE/2026-06-05_12-14-04.png)

PHASE is a Windows desktop tool for managing Poly Haven asset folders between the production NAS and local working folders, while keeping the asset list and workflow status in sync with the admin system. It also ingests photos off camera memory cards onto the NAS, verified and ready to sort.

## Intent

PHASE is designed to make common asset-handling tasks faster and safer for the team: finding the right asset, seeing its current status, pulling it locally to work on it, pushing changes back to production, and spotting issues before they become pipeline problems.

## Primary workflow

1. Sign in through the browser.
2. Browse HDRIs and Textures, then filter by status or author.
3. Pull an asset from production to the local work folder.
4. Work on the asset and push changes back when ready.
5. Use the row status, warnings, and validation messages to catch issues and track progress.

## Card ingest

Insert a camera memory card and PHASE offers to ingest it. Every still image is copied to
`P:\_INGEST\{card}\`, mirroring the card's own folder layout. Each file is checked twice: its
BLAKE3 hash is compared against what actually landed on the NAS, and its RAW data is decoded to
prove the photo itself survived. The 64px thumbnail that comes out of that decode is what the
sort step will use later.

Where a camera wrote both a RAW and a JPEG of the same shot, only the RAW is taken. Re-running an
ingest is safe and near-instant: PHASE remembers what it already verified. When a card finishes, a
`phase_log.txt` is written to the card itself recording what was copied and whether the card is
safe to format.

## Sorting ingests

While anything in `P:\_INGEST` is unsorted, a **Sort ingests** button shows how many files are waiting. It opens a two-column screen: the ingested photos on the left, grouped the way they were shot (camera, then session, then sets of one camera configuration, so a sun shot or colour chart sits apart from its pano), and the To-do HDRI and Texture cards from Notion on the right.

PHASE connects what it is confident about by itself, using when each card was made, GPS, the time of day in the name, the camera kind and the order a camera shot in. Everything else is joined by dragging a noodle from a set's socket to a card's. Each connection a person makes can make other matches certain, and those are offered in a dialog. Sets can be split with the scissors between two thumbnails and merged with the strip between two rows; Undo and Redo (Ctrl+Z, Ctrl+Shift+Z) cover all of it, and everything survives a restart.

Card names are always shown as valid slugs (`_drone` becomes `_aerial`); typing a new one renames the card in Notion straight away. Nothing moves until **Sort** is confirmed: files then land flat in each asset's `raw` folder, moved on the NAS itself so nothing crosses the network, and a set given to two cards is copied and verified first. Each card's manifest records where every file went, so a card inserted again is not copied off twice, and a `phase_sort_log.txt` beside the ingest folder lets a sort that was interrupted finish cleanly.

# Development

## Build

Requires the Rust MSVC toolchain (install via [rustup](https://rustup.rs/)).

```powershell
cargo build
```

The executable is produced at `target\debug\phase.exe`.

## Run

```powershell
.\target\debug\phase.exe
```

On first launch, PHASE shows a login prompt; pressing **Log in** opens an Auth0 browser login and PHASE listens for the callback at `http://127.0.0.1:45873/callback`. PHASE stores Auth0 access/refresh tokens in `%APPDATA%\phase\config.toml`; it does not store a Notion API key. Debug builds use `config.debug.toml` so a development instance does not share tokens with an installed one.

Debug builds (default) call the local admin backend at `http://localhost:3001/`. Release builds (`cargo build --release`) call `https://admin.polyhaven.com/`. Logs are written to `%APPDATA%\phase\phase.log`.

## Playground

```powershell
.	arget\debug\phase.exe --playground E:	mp\PHASE_playground
```

Runs PHASE against a copy of real data without touching Prod or Notion: every root points inside that folder, Notion cards come from JSON fixtures in its `notion` folder (and renames are written there), card detection is off, and a red PLAYGROUND chip stays in the status bar. It keeps its own config and cache. `seed_playground_fixtures` (an ignored test) writes the fixtures from the Notion cache.

## Test

```powershell
cargo test
```

A few ignored tests do heavier checks against real data, each pointed at it by an environment variable:

- `sort_screen_walkthrough` drives the real sort screen headlessly with synthetic mouse and keyboard input and writes a PNG after each step (`PHASE_VISUAL_SANDBOX`, `PHASE_VISUAL_OUT`). Nothing takes over the screen, and its config, caches and Notion writes stay in the output folder.
- `playground_sort_end_to_end` and `playground_sort_survives_being_killed` sort real files inside a playground (`PHASE_PLAYGROUND_SORT`), the second by killing a sort part way and finishing it after a restart. The playground is backed up on the first run and restored at the start of each; `playground_reset` restores it on its own.
- The `sort::eval` tests replay the matcher and grouping against the team's own pre-sort of a trip.

# Licence

PHASE is free software under the [GNU General Public License v3.0 or later](LICENSE). See
[NOTICE](NOTICE) for third-party components, notably [rawler](https://github.com/dnglab/dnglab)
(LGPL-2.1), which decodes camera RAW files during card ingest.
