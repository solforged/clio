# Clio Design

Clio is a modern, fast, Rust-based music library manager and autotagger — a successor to `beets` with friendlier defaults, transactional disk safety, a rich MusicBrainz-aligned metadata model, and first-class integration with **Tern** (as an everyday terminal/workspace music player) and **Meret** (via clean, canonical files on disk).

## 1. Position and Boundaries

### Clio vs. Meret
- **Clio owns disk curation:** importing incoming audio, fingerprinting, matching against online catalogs, interactive review, writing canonical tags and cover art, and organizing files into a predictable folder hierarchy.
- **Files + standard tags are the interchange contract.** Meret watches Clio's organized music folders directly; Clio and Meret do not share a SQLite database or fight over tag write-back.
- **Meret owns deep listening and exploration:** bit-perfect CoreAudio/AAudio playback, trails, idioms UI, audio embeddings/sky, and multi-source streaming hub. Clio does not duplicate Meret's custom HAL audio engine or exploration graph.

### Clio + Tern
- Clio includes a lean, auto-started local playback/queue daemon that delegates actual audio decoding and output to **`mpv` via JSON IPC** behind a pluggable `AudioBackend` trait.
- **TSP (`tern-sdk`)** renders rich interactive surfaces when `clio` runs inside a Tern pane (`review`, `ls`, `show`, `player`) and degrades cleanly to plain text / ANSI outside Tern.
- A thin **Tern Luau plugin** (`tern/`) connects to Clio via `clio` CLI commands and a streaming `clio events --jsonl` process to provide a Now Playing chrome widget, palette commands, pickers and Carly tools. The one player is the `clio player` TSP surface; the plugin opens it rather than drawing its own.

## 2. Core Invariants

1. **Disjoint Hybrid Truth Model (One Owner per Field)**
   - **Files own music metadata:** titles, artists, album artists, dates, track/disc numbers, works/movements, structured role credits, MusicBrainz IDs, ISRCs, label/catalog numbers, genres, and cover art.
   - **SQLite owns library-layer state:** fast search/query indexes (FTS5), match provenance and confidence scores, the undoable transaction journal, the persistent import review queue, user-defined flexible attributes (`soundtrack=game`, `mood=rainy`, etc.), saved crates/queries, provider HTTP cache, and playback queue/resume/play log.
   - **No 3-way tag sync:** Every tag edit in Clio writes atomically to disk and updates SQLite in one undoable transaction. External file edits (Picard, re-rips) are detected on scan and absorbed cleanly into SQLite without clobbering library-layer attributes (matched stably by relative path, audio hash, and MBID).
2. **Every Disk Mutation Is Previewable and Undoable**
   - `import`, `retag`, and `organize` construct an explicit mutation plan (file copies/moves, before/after tags, collisions) and persist a reversible transaction snapshot in SQLite before touching files.
   - `clio undo [batch-id]` restores prior paths and tag values cleanly.
3. **NAS & Multi-Host Portability**
   - `library.db`, HTTP caches, and daemon sockets always live on **local disk** (`$XDG_DATA_HOME/clio`, `$XDG_CACHE_HOME/clio`, `$XDG_RUNTIME_DIR/clio`), never on an SMB/NFS mount.
   - Track paths are stored **relative to the configured library root**, so the same shared NAS mounted at `/Volumes/Data/Media/Music` on macOS and `/mnt/media/Music` on Linux maps cleanly.
   - Scans use parallel stat/mtime/size diffing so unchanged NAS libraries rescan rapidly without re-reading audio payloads.
4. **Unmatched Is a First-Class State**
   - Obscure releases missing from MusicBrainz are never blocked from entering the library. Users can accept them as-is (preserving local tags + filename-inferred fields) with `provenance = local`, and re-attempt matching later.

## 3. Domain Model and Tag Contract

Clio models music with MusicBrainz-aligned semantics from day one so classical works, multi-role credits, game/film soundtracks, compilations, and multi-format editions work cleanly without flat-tag hacks.

### Core Entities
- **Release**: album, soundtrack, compilation, EP, or single; carries `idiom` (`album`, `classical`, `score`, `compilation`, `live`, `single`, `spoken`), release date, original date, label, catalog number, MB release & release-group IDs, and cover art reference.
- **Edition / Source Copy**: a concrete set of files for a release (e.g., FLAC and MP3 copies of the same release stay distinct on disk when present, linked logically to the release).
- **Recording / Track**: disc number, track number, title, duration, codec/bitrate/sample-rate/bit-depth, audio head-hash + AcoustID fingerprint, MB recording & track IDs, ISRC, and optional link to a **Work**.
- **Work & Movement**: hierarchical composition entity (parent work + movement number/title, MB work ID, original composer).
- **Agent & Credit**: normalized person/ensemble plus typed role (`artist`, `album_artist`, `composer`, `original_composer`, `lyricist`, `arranger`, `conductor`, `performer` with optional instrument, `producer`, `engineer`, `mixer`).
- **Provenance**: every matched release/recording records source (`musicbrainz`, `acoustid`, `local`, `user`), match score/confidence, and timestamp; uncertain matches carry a review flag (`≈`).

### Standard File Tag Mapping
Clio writes clean, portable tags via `lofty` (Vorbis Comments for FLAC/Opus/Ogg, ID3v2.4 for MP3/AIFF, MP4/iTunes atoms for M4A/ALAC) compatible with Meret, MusicBrainz Picard, Navidrome, and Roon:
- Core: `TITLE`, `ARTIST`, `ALBUMARTIST`, `ALBUM`, `DATE`, `ORIGINALDATE`, `TRACKNUMBER`, `TRACKTOTAL`, `DISCNUMBER`, `DISCTOTAL`, `GENRE`, `LABEL`, `CATALOGNUMBER`, `ISRC`
- Works & Credits: `WORK`, `MOVEMENT`, `MOVEMENTNAME`, `COMPOSER`, `ORIGINAL_COMPOSER`, `CONDUCTOR`, `LYRICIST`, `ARRANGER`, `PERFORMER` (`Name (instrument)`), `PRODUCER`, `ENGINEER`, `MIXER`
- Identifiers: `MUSICBRAINZ_ALBUMID`, `MUSICBRAINZ_RELEASEGROUPID`, `MUSICBRAINZ_TRACKID`, `MUSICBRAINZ_RELEASETRACKID`, `MUSICBRAINZ_WORKID`, `MUSICBRAINZ_ARTISTID`, `MUSICBRAINZ_ALBUMARTISTID`, `ACOUSTID_ID`
- Artwork: embed front cover in audio files **and** keep `cover.jpg` (configurable filename) in the release directory.

## 4. Curation Pipeline (v1 Scope)

### v1 Built-In Providers (Core Triad)
1. **MusicBrainz** (rate-limited to 1 req/s with local SQLite HTTP cache, polite User-Agent)
2. **AcoustID** (in-process audio decoding via `symphonia` + fingerprinting via `rusty-chromaprint`; no external `fpcalc` required)
3. **Cover Art Archive** (high-resolution front cover fetch, cached and embedded + written as `cover.jpg`)

### Non-Blocking Import & Review Flow
1. `clio import <paths...>`:
   - Walks incoming directories in parallel, groups candidate releases, reads existing tags, and computes fingerprints/hashes concurrently.
   - Queries MusicBrainz / AcoustID / CAA through the rate-limited cached client.
   - **High-confidence matches** (above configurable score threshold, no destructive conflict) apply cleanly via **CoW reflink/copy** (falling back to streaming copy across filesystems; `--move` and `--dry-run` supported), writing tags, artwork, and undo journal records.
   - **Ambiguous, low-confidence, or unmatched releases** never block a batch: they are persisted into the **Review Queue** (with fetched candidates cached).
   - For a single ambiguous release in an interactive terminal, `clio import` can jump straight into `clio review` unless `--batch` / `--non-interactive` is set.
2. `clio review`:
   - Walks queued uncertain releases one by one (rich interactive TSP diff cards in Tern; crisp ANSI prompt elsewhere).
   - Shows side-by-side tag diffs, destination path preview, confidence scores, candidate switching, audio snippet preview (`mpv`), manual MBID entry, **Accept As-Is**, **Set Flexible Attr** (e.g., `soundtrack=game`), or **Skip**.
3. `clio scan` / `clio adopt <root>`:
   - Indexes an existing library root non-invasively without moving or rewriting files.
   - Detects moved files via head-hash + size + MBID so flexible attributes and crates stay attached.
   - Infers initial idioms and routing hints (e.g., files under `Soundtracks/Games/` inherit `idiom=score` and `soundtrack=game`).
4. `clio organize [query]`:
   - Computes and previews all proposed directory/filename moves against current path rules before applying in a single undoable transaction.
5. `clio undo [batch-id]`:
   - Reverts file moves/copies and previous embedded tag snapshots from a recorded transaction batch.

## 5. Configuration and Folder Organization

Configuration lives at `~/.config/clio/config.toml` (overridable via `CLIO_CONFIG` or `--config`). Clio runs with zero configuration out of the box using sensible XDG defaults.

### Path Layout Defaults & Presets
- **Default (`simple` preset):** Friendly out-of-the-box layout for new libraries:
  - Albums: `{album_artist}/{year} - {album}/{disc_track} - {title}`
  - Compilations: `Compilations/{year} - {album}/{disc_track} - {title}`
  - Various-Artist Soundtracks: `Soundtracks/{year} - {album}/{disc_track} - {title}`
  - Singles: `{artist}/Singles/{title}`
- **Built-in `nas-depth5` preset:** Matches the depth-5 alpha-bucketed NAS convention directly (so adopting an existing NAS library requires zero moves):
  - `singleton`: `Artists/{alpha_bucket(artist)}/{artist}/Singles/{title}`
  - `soundtrack:game`: `Soundtracks/Games/{alpha_bucket(album)}/{album}{unique}/{track} {title}`
  - `soundtrack:score` or `idiom:score`: `Soundtracks/Scores/{alpha_bucket(album)}/{album}{unique}/{track} {title}`
  - `default`: `Artists/{alpha_bucket(album_artist)}/{album_artist}/{album}{unique}/{track} {title}`
- **Path engine features:**
  - Ordered query-matched rules (`when = "soundtrack:game"`, `template = "..."`) — no nested `%if{...}` macros.
  - Built-in helpers: `alpha_bucket(s)` (`A`–`Z` or `_` for non-ASCII-alpha), `{unique}` automatic collision disambiguation (year / edition / format), `{disc_track}` / `per_disc_numbering`, optional `asciify_paths`, safe Unicode/path sanitization, and clutter file stripping (`.DS_Store`, `Thumbs.db`).

```toml
[library]
root = "~/Music"
preset = "simple"          # or "nas-depth5"
asciify_paths = false
per_disc_numbering = true
art_filename = "cover"
embed_art = true

[import]
mode = "reflink"           # reflink (fallback copy) | copy | move | in_place
auto_apply_threshold = 0.92
languages = ["en"]

[playback]
backend = "mpv"
mpris = true

[hooks]
# post_import = ["notify-send", "Clio imported {count} tracks"]
```

## 6. Query Language

Clio adopts a **Meret-aligned typed query syntax**, shared across `clio ls`, `clio play`, `clio organize`, saved crates, path rules, and the Tern picker:

- **Free text:** accent-insensitive word-prefix FTS5 search (`olafsson` matches `Ólafsson`, `"goldberg variations"`).
- **Typed clauses:** `artist:`, `albumartist:`, `album:` / `release:`, `title:`, `composer:`, `performer:`, `sung:`, `conductor:`, `arranger:`, `producer:`, `engineer:`, `work:`, `genre:`, `label:`, `format:` (`flac`, `mp3`, `opus`, `alac`, `lossless`, `lossy`), `idiom:` (`album`, `classical`, `score`, `compilation`, `live`, `single`, `spoken`), `provenance:` (`mb`, `local`, `approx`), `year:` (`1995`, `1990s`, `1990..2000`, `>=2020`), `added:` (`last:30d`).
- **Flexible attributes:** any unknown key (`soundtrack:game`, `mood:rainy`) queries SQLite flexible attributes cleanly.
- **Negation:** `-format:mp3` or `not:lossy`.
- **Quoted values & regex:** `composer:"Justin E. Bell"`, `title:~"^Prelude"`.

## 7. Playback Daemon and IPC

- **Auto-started local daemon:** `clio daemon` listens on `$XDG_RUNTIME_DIR/clio.sock` (or `~/.local/state/clio/clio.sock` on macOS) using newline-delimited JSON-RPC. Any playback command (`clio play`, `clio pause`, `clio next`, `clio status`, `clio events`) transparently connects to the daemon or spawns it on demand.
- **Pluggable `AudioBackend` trait:** v1 ships `MpvBackend`, launching a managed `mpv --no-video --idle=yes --gapless-audio=yes --input-ipc-server=...` subprocess and driving it over mpv's JSON IPC socket.
- **Queue & playback semantics:**
  - Work-aware queueing and shuffle (never splits movements of a multi-part classical work or shuffles inside an ordered album when playing by release/work).
  - Queue entries can be removed and moved (`clio queue --remove N`, `clio queue --move FROM --to TO`, 1-based). The cursor keeps naming the same entry, and removing the playing entry plays the one after it.
  - Persists active queue, cursor, and playback position to SQLite on state changes and clean shutdown for instant resume.
  - Records a lightweight local `listen` row (track, started_at, played_ms) for history and future scrobbling.
- **OS integration:** MPRIS2 D-Bus service on Linux (`amarna` media keys, Hyprland/Omarchy status) and native media-key bridge on macOS.
- **Event stream:** `clio events --jsonl` streams state anchors (track metadata, play/pause state, position/timestamp anchor, queue summary, active import/scan job status) for Tern and scripts.

## 8. Tern Integration

### CLI Surfaces via TSP (`tern-sdk`)
- `clio` detects Tern automatically through the `tern-sdk` handshake (respecting `TERN_TSP=0` and non-TTY piping).
- `clio review`: candidates with match badges, a detail card (Apply, Import as-is, Add MBID…, Set attribute…, Next, Skip), and Pairing / Destination / Tag changes views computed by the same planner the apply uses, so the preview cannot drift. Apply, as-is and Skip run at once and offer Undo (toast, head button, `z`), which reverts the batch and reopens the item. Any incoming file can be previewed through the daemon. Esc never ends the session; `q` leaves remaining items pending.
- `clio ls` / `clio show`: structured tables and release/work/person summary cards.
- `clio player [--tab releases|tracks|queue] [query]`: the one player, a fullscreen `screen` surface (`font = "sans"`). Releases, Tracks and Queue views share a filter (text and idiom) and sortable tables with real totals; the selected item's card (with cover art) sits beside the table, above it below ~90 columns so it works from Tern on a phone. The dock holds seek and volume sliders and transport. Play replaces the queue and says so in a toast; Play next and Append sit beside it; queue entries are removed and moved from row menus, card buttons or keys. It reopens on the view and filter it was left on, and reconnects when the daemon restarts (Offline, retrying).
- Outside Tern, every command renders clean plain text / ANSI tables or `--json`.

#### Surface conventions
Both interactive surfaces follow Tern's design guide (`tern docs guides/design`):
- **Keys show sparingly.** A keycap appears only where the key is the point (play/pause, the selected item's primary action). The legend is one short line ending in `? keys`; `?` opens the full binding sheet. Narrow (phone) layouts show no keycaps. Aliases (j/k beside arrows, `[` `]` beside Tab) work but are never displayed.
- **Every action has a touch path:** buttons on the detail card, row menus, sliders. Nothing is reachable by key alone.
- **Fleeting outcomes are toasts; lasting failures are cards** with Retry. Loading, empty and error states are distinct.
- **Undo over confirm:** an undoable action (a review apply) runs at once and offers Undo; a confirm strip is kept for what cannot be undone (clearing the queue).
- **Color only where it means a state** (playing, paused, error); idioms are plain text.

### Thin Tern Luau Plugin (`tern/`)
- `tern/plugin.toml` (`schema = 1`, `id = "clio"`, no blocks), `tern/host.luau`, `tern/window.luau`, and `tern/lib/text.luau` (helpers both halves `require`).
- **Host half (`host.luau`):**
  - Keeps one `clio events --jsonl` stream open (`tern.process.spawn`), with backoff reconnects. Its state is one enum: connecting, live, offline.
  - Publishes the `clio/now-playing` chrome widget. Position is extrapolated from the snapshot's `anchor_unix_ms`; a once-a-second tick runs only while a track plays. The widget is always present: muted "Clio" when idle (card: Resume, Open player), "Clio offline" with Retry, or the playing track with transport, queue, volume and Open player rows. A click shows the card; it never toggles playback.
  - Card actions run on the host, so they reach the Clio of the machine serving the session; failures toast in the window that clicked. Open player goes through a `tern-clio:player` link the window half claims, since the host cannot lay out panes.
- **Window half (`window.luau`):**
  - Palette commands with terse titles under the "Clio" group (Play / pause, Next track, Stop playback, Shuffle queue, Cycle repeat, Volume up/down, Pick release…, Pick track…, Play query…, Open Clio player, Open Clio review queue). None ship default chords; media keys (MPRIS) cover transport, and every command is bindable.
  - Commands that run `clio` run it on the window's machine, so they hide on iOS and in windows showing a remote session. The two openers work everywhere: they focus an existing `clio player` / `clio review` pane or open one in a named tab on the session's host.
  - Pickers: Pick release… lists the whole library; Pick track… asks for a query first (remembered in `tern.kv`). Both end with Play now / Play next / Append and a toast naming the effect.
  - Carly tools (`search`, `now_playing`, `play`, `control`, `volume`): playback and lookup only, no disk writes.

## 9. Extensibility

- Internal Rust traits keep subsystems decoupled without premature dynamic plugin complexity:
  - `MetadataProvider` (MusicBrainz, AcoustID, Cover Art Archive in v1; Bandcamp/Discogs/Wikidata later)
  - `AudioBackend` (`MpvBackend` in v1; optional native Symphonia/PipeWire/CoreAudio later)
  - `Enricher` (future ReplayGain, lyrics, integrity verification)
- Lightweight user hooks in `config.toml` (`post_import`, `post_organize`, `post_retag`) invoke external commands with JSON event payloads on stdin so users can notify Meret, trigger backups, or integrate custom scripts cleanly.

## 10. Crate Layout and Implementation Roadmap

Clio starts as a **single Rust crate** (`src/lib.rs` + `src/main.rs`) with focused domain modules plus the `tern/` Luau plugin directory. We split crates only if a second consumer (e.g., Meret) later imports Clio as a Rust dependency.

```text
clio/
├── Cargo.toml
├── mise.toml
├── docs/
│   └── design.md
├── src/
│   ├── main.rs          # CLI entrypoint (clap)
│   ├── lib.rs           # Module wiring
│   ├── config.rs        # TOML config, XDG paths, layout presets
│   ├── model.rs         # Pure domain types (Release, Track, Work, Credit, Idiom, Provenance)
│   ├── query.rs         # Meret-aligned query lexer, parser, AST, SQL/FTS planner
│   ├── store.rs         # SQLite WAL migrations, FTS5, undo journal, review queue, flex attrs
│   ├── tags.rs          # lofty read/write mapping & cover art handling
│   ├── paths.rs         # Rule-based path template renderer (alpha_bucket, unique, asciify)
│   ├── provider/        # MetadataProvider trait, rate-limited cached HTTP, MB, AcoustID, CAA
│   ├── import.rs        # Parallel scan/adopt, non-blocking batch import, plan/apply/undo
│   ├── daemon.rs        # Unix socket JSON-RPC daemon + NDJSON event broadcaster
│   ├── player/          # Queue, work-aware playback, AudioBackend trait, mpv IPC, MPRIS
│   └── ui/              # TSP (tern-sdk) surfaces + plain ANSI/JSON renderers
└── tern/
    ├── plugin.toml      # Tern plugin manifest (schema = 1)
    ├── host.luau        # Event watcher, Now Playing chrome widget
    ├── window.luau      # Palette commands, pickers, tern-clio: links, Carly tools
    └── lib/text.luau    # Helpers shared by both halves
```

### Vertical Slices
1. **Slice 1 — Foundation & Non-Invasive Scan:** `config`, `model`, `store` (SQLite WAL + FTS5 + relative paths), `tags` (`lofty` read), `query` parser, and `clio scan` / `clio ls` / `clio show` (with `--json` and plain output).
2. **Slice 2 — Path Engine, Atomic Writes & Undo:** `paths` (simple + `nas-depth5` presets, `alpha_bucket`, `unique`), `tags` write-back, transaction journal, `clio organize`, `clio retag`, `clio attr`, and `clio undo`.
3. **Slice 3 — Identification & Non-Blocking Import:** `provider` (MusicBrainz + cached rate-limited HTTP, in-process `rusty-chromaprint` + AcoustID, Cover Art Archive), parallel `clio import` (reflink/copy + confidence auto-apply + persistent review queue), and `clio review` (TSP + ANSI).
4. **Slice 4 — Playback Daemon & `mpv` IPC:** `daemon` (auto-started Unix socket + `clio events --jsonl`), `player` (work-aware queue, `MpvBackend`, persisted resume + play log, MPRIS/media keys), `clio play/pause/next/status/queue`.
5. **Slice 5 — Tern Integration:** TSP interactive `clio review` & fullscreen `clio player` surfaces (`tern-sdk`) + `tern/` Luau plugin (chrome Now Playing widget, palette commands, `cx:pick` launchers, Carly tools).
