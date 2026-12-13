# Clio v2 Architecture Blueprint — Owned Workbench + Obscure-Music Digging

> [!NOTE]
> Builds on [docs/design.md](design.md) and `TODO.md` following the Meret audit and Clio v2 design session. Evolves directly inside this repository (`~/src/clio`), absorbing Meret's portable Rust crown jewels and dense visual language while retiring Flutter, streaming-API dependency, and the branching trail-tree UI tax. `~/src/meret` stays archived as a read-only reference.

---

## 1. Core Product Thesis & Scope Boundaries

Two equal, tightly coupled seams built for a power-user audience where **obscure music absent from mainstream streaming catalogs** is the baseline:

1. **The Workbench (Owned Music):** Instant analytical browsing (typed query bar, cascaded facets, brushable histograms, saved smart views/crates), FRBR relational depth (Works, Recordings, Editions/DR comparison, Credits, Labels, Games, multi-format copy merging), local audio intelligence (EBU R128 loudness, TT DR, 240-bin Body, local GPU-embedding sonic radio), and truthful listening memory (elapsed-time listens, Last.fm + ListenBrainz bidirectional scrobbling & history import, Today/Resume/Dormant/explainable Picks).
2. **Digging (Obscure Discovery & Acquisition):** A four-signal evidence-convergence engine (**Lineage**, **Taste Neighbors**, **Discography/Edition Gaps**, and **Local Sonic Similarity**) surfaced through **Convergent Clue Lenses**, a **Queryable Lead Table**, lightweight **Hunt Dossiers**, built-in `mpv` auditioning (Bandcamp, Internet Archive, YouTube audio-only via `yt-dlp`), and a **Want/Hunt Ledger** that **auto-clears when files land in `clio import`**.

**Explicitly Out of v1 (Deferred cleanly behind traits):**
- Interactive 2D GPU Sonic Map (*the Sky*).
- Custom bit-perfect PipeWire/CoreAudio HAL engine (`meret-engine`), verifiable `SignalPath`, native chiptune/VGM decoders, and score loop points (`AudioBackend` stays pluggable so `meret-engine` can slot in later).
- Offline satellite SQLite replication (`rev`/ULID sync) and OpenSubsonic shims.

---

## 2. System Topology (Hub-First on `amarna` over Tailscale)

```mermaid
flowchart TB
    NAS["NAS Music Root (Files + Spotless Standard Tags)"]
    GPU["uv / CUDA Sidecar (Blackwell GPU · MERT/CLAP)"]
    Ext["Open/Community APIs (MB · Wikidata · Discogs · Last.fm · ListenBrainz)"]
    Aud["Audition Sources (Bandcamp · Archive.org · yt-dlp)"]

    subgraph Amarna["amarna (Single Rust Workspace & Daemon)"]
        DB[("library.db (Catalog · FRBR · Listens · Leads · Wants · Views)")]
        Cache[("Disposable Sidecars (http.db · embeddings.f16 · cover cache)")]
        Daemon["clio-daemon (Unix Socket + Axum HTTP/WS + Audio Streamer + mpv IPC)"]
        Hot["In-Memory HotColumns (RoaringBitmaps · Facets · Histograms)"]
        WebBundle["Embedded Svelte 5 + Canvas2D Static Bundle"]
    end

    Tern["Tern CLI / Luau Plugin (amarna local)"]
    Clients["Web UI (amarna frameless · Mac · Phone over Tailscale)"]

    Daemon <--> NAS
    Daemon <--> DB
    Daemon <--> Cache
    Daemon <--> Hot
    Daemon <--> GPU
    Daemon <--> Ext
    Daemon <--> Aud
    Daemon --- WebBundle
    Tern <-->|"Unix Socket NDJSON"| Daemon
    Clients <-->|"Tailscale HTTP/WS + Lossless / Opus Stream"| Daemon
```

### Dual-Mode Hub Playback
Every web/Tern client can toggle between two playback targets seamlessly, with **all playback reporting truthful elapsed audible time back to `library.db` + Last.fm/ListenBrainz**:
1. **Remote-control `amarna` speakers (`mpv` zone):** Local gapless FLAC/lossless playback + instant Bandcamp/Archive/`yt-dlp` auditioning via `mpv` IPC + Linux MPRIS2.
2. **Play on this device (Mac / Phone browser):** Original lossless HTTP range streaming on Mac/LAN (or local-NAS fast-path when mounted), optional on-the-fly **Opus transcoding** for mobile/bandwidth, and daemon-proxied audition streams (which can also be routed to `amarna`'s GPU embedder to score sonic similarity as you audition).

---

## 3. Domain Model & Storage Architecture

### Decoupled Filing Form vs. Playback / UI Behavior
Replaces the 4/7 Clio↔Meret idiom mismatch with one clean invariant:
- **Release Form (owned by disk curation & path templates):** Clio's 7 filing forms — `Album`, `Single`, `Compilation`, `Live`, `Score`, `Classical`, `Spoken`.
- **Orthogonal Policies (derived from Form + real metadata, overridable per release):**
  - `work_grouped_shuffle`: active whenever tracks link to multi-movement `Work`s (or `Form::Classical`).
  - `resume_rule`: `Exact` (`Spoken` −5 s), `MovementStart` (Work-linked tracks), `TrackStart` (`Album`/`Live`/`Score`), `None` (`Single`).
  - `gain_mode`: `Album` (for cohesive works/albums/live sets) vs. `Track` (for compilations/radio/shuffle).
  - `inspector_facets`: show Game/Studio/Platform block when linked to a `Game`; show Work/Movement/Recordings comparison when linked to `Work`s; show Editions/DR table when `editions > 1`.

### Unified `library.db` (Extending Clio's 12 Tables) + Disposable Sidecars
Keep Clio's existing curation/undo/review/playback tables intact and extend cleanly via migrations:
- **FRBR & Multi-Format Copies:**
  - `editions` (format, mastering/pressing notes, Discogs release ID, catalog number, label, aggregate DR/LUFS, preferred source selection) and `sources` (exact file copy paths + head+tail BLAKE3, allowing FLAC + MP3/24-bit copies of one release to merge cleanly without duplicate tracks).
  - `agents` (normalized Person/Group/Label/Studio with MBID/Wikidata/Discogs IDs) + `edges` (provenance-tagged relationships: `source`, `confidence`, `fetched_at`).
  - `games` (ported from Meret `0015_games.sql`: Wikidata QID, series, studio, platform, release year).
- **Audio Intelligence:**
  - `track_analysis` (`lufs`, `true_peak`, `dr_score`, `body_blob` `MBDY\x01` 240-bin 3-band summary, `analyzed_mtime`).
- **Digging, Leads & Hunts:**
  - `leads` (canonical unowned release/recording/work/artist keyed by MBID/Discogs/normalized key, status `new | auditioned | wanted | held | dismissed | owned`, `dismiss_reason`, `converged_score`).
  - `lead_clues` (`lead_id`, `lens` (`lineage | neighbor | gap | sonic`), `provider`, `weight`, `reason_text`, `seed_entity_ref`, `created_at` — combined via ported `meret-graph/src/leads.rs` noisy-OR convergence).
  - `hunt_dossiers` + `hunt_items` (lightweight named research crates with free-text notes, buy/find URLs, pinned leads, and automatic status flip to `owned` when `clio import` ingests a matching MBID or normalized artist+title!).
- **Saved Views & External Sync:**
  - `smart_views` (named saved query + sort + facet/histogram presets).
  - `scrobble_state` + `external_listens` (Last.fm & ListenBrainz cursor, outbound retry queue, imported historical plays deduplicated by timestamp+track).
- **Disposable Sidecars (never backed up, always rebuildable):**
  - `http.db` (Clio's existing rate-limited HTTP cache, shared by MB, CAA, Wikidata, Discogs, Last.fm, ListenBrainz).
  - `embeddings.f16` + lightweight cosine/HNSW index (written by the `uv`/CUDA sidecar, memory-mapped and queried natively in Rust).
  - `covers/` (ported from `meret-library/src/art.rs`: content-addressed cover sizes + clamped OKLCH accent light).

---

## 4. The Digging Engine (What Makes It Original)

Instead of a black-box recommendation grid, Digging turns obscure-music discovery into a **transparent, multi-clue workbench**:

1. **Four Composable Lenses** (each emits provenance-tagged `lead_clues` into `leads`):
   - **Lineage Lens** *(MusicBrainz + Discogs + Wikidata)*: Follow engineers, arrangers, session performers, small labels, catalog series, or game studios/composers outside your shelf (*"every unowned release on this label or arranged by this person"*).
   - **Taste Neighbor Lens** *(Last.fm + ListenBrainz)*: Combine Last.fm's dense obscure-artist similarity/tags with ListenBrainz's MBID-native similar-user collaborative filtering (*"4 closest neighbors spin this; 0 tracks in your library"*).
   - **Gap Lens** *(Local vs. MB + Discogs + Analysis)*: Surface missing studio albums/EPs from artists you play heavily, unowned performances of Works you love, or higher-DR / lossless editions compared against low-DR or lossy copies on disk.
   - **Sonic Lens** *(Blackwell GPU Embeddings)*: Embed owned library + auditioned clips with open MIT/Apache music encoders (`MERT` / `CLAP`); surface acoustic outliers in your own shelf ("unplayed sonic twin of what you spun all week") and rank auditioned unowned clips against your taste clusters.
2. **Noisy-OR Evidence Convergence:** Independent clues across lenses compound (`meret-graph/src/leads.rs`), so a 1979 small-label album that shows up via *one* Discogs label hop, *three* ListenBrainz neighbors, and a *0.89* sonic match rises straight to the top with human-readable clue chips.
3. **Unified Muscle Memory + 1-Key Triage:** Browse via the 4 Lenses *or* filter leads with the exact same typed query/facet/histogram bar (`lens:lineage clues>=2 year:1970s format:cd`). Act in one keystroke: **`p`** Audition (`mpv`/stream), **`w`** Want, **`h`** Hold, **`x`** Dismiss (with reason, suppressing noisy artists/labels permanently), **`d`** Pin to a named **Hunt Dossier**.
4. **Closed Acquisition Loop:** When files eventually land in `clio import`, Clio's matcher matches the MBID/release, runs atomic tag + organize, marks matching `leads` / `hunt_items` as `owned`, and surfaces them in **Today → Added lately** with their original digging provenance attached (*"Acquired from your 'Late-70s Japanese Fusion' hunt"*).

---

## 5. Workspace Crate Layout (Inside `~/src/clio`)

| Crate / Dir | Responsibility | Source / Heritage |
|---|---|---|
| `crates/clio-model` | Core types: Release Forms, orthogonal playback policies, FRBR entities, `Lead`/`Clue`/`Hunt`, `AudioFormat`, credit splitter | Clio `model.rs` + ported `meret-model` |
| `crates/clio-store` | Single-writer SQLite (`library.db` w/ proper `SAVEPOINT` batching), migrations, FTS5 + CJK `word_match`, in-memory `RoaringBitmap` `HotColumns` + facets + histograms | Clio `store.rs` + ported `meret-store/{columns,plan,search}` |
| `crates/clio-curation` | `lofty` tag read/write (with `ORIGINAL_COMPOSER` & double-save fixed), Chromaprint/AcoustID, matcher, path engine, atomic undoable `ops`, `review_queue`, `import` (w/ Want auto-clear) | Clio `tags`, `scan`, `paths`, `ops`, `matcher`, `import` |
| `crates/clio-analysis` | Streaming EBU R128 + FIR true peak, TT DR, 240-bin `BodySummary` (`MBDY\x01`), panic-safe decode wrapper, `Embedder` trait + float16 vector index reader, cover art + OKLCH light | Ported `meret-analysis` + `meret-library/src/art.rs` |
| `crates/clio-providers` | Shared rate-limited `http.db` client + MusicBrainz, CAA, AcoustID, Wikidata SPARQL (`provider-wikidata`), Discogs, Last.fm, ListenBrainz | Clio `provider/` + ported `provider-wikidata` & `provider-musicbrainz` |
| `crates/clio-digging` | 4 Lens runners (Lineage, Neighbor, Gap, Sonic), noisy-OR `converge`, audition resolver (Bandcamp/Archive/`yt-dlp`), Want/Hunt auto-clearance | Ported `meret-graph/src/leads.rs` + new |
| `crates/clio-player` | Pluggable `AudioBackend` (`MpvBackend` default, `NullBackend`), work-aware queue/shuffle, derived resume/gain rules, elapsed-time listens, MPRIS2, HTTP lossless/Opus streamer | Clio `player/` + ported `meret-player/src/resume.rs` |
| `crates/clio-daemon` | Unified daemon: local Unix-socket NDJSON RPC (CLI/Tern) + Axum HTTP/WS API + `rust-embed` Svelte 5 UI + background job runner (scan, analysis, enrichment, scrobble, embedder bridge) | Evolved Clio `daemon.rs` |
| `crates/clio-cli` | `clio` binary: all existing CLI subcommands, Tern TSP views (`ls`, `show`, `review`, `player`), `dig`/`want`/`hunt` CLI helpers | Clio `main.rs` + `ui/` |
| `web/` | Svelte 5 + TypeScript + Canvas2D (Body dial, 4 brushable histograms) carrying Meret's Instrument Sans + Geist Mono + OKLCH + Solforge-harmonious dark tokens | New (mined from `apps/meret` Dart specs) |
| `embedder/` | Isolated `uv` / Python CUDA sidecar on `amarna` (PEP 723 / `pyproject.toml`, MIT/Apache music encoder e.g. MERT/CLAP -> `embeddings.f16`) | New |
| `tern/` | Existing Tern Luau plugin (`host.luau`, `window.luau`, `plugin.toml`), extended cleanly with Want/Digging quick actions | Existing Clio `tern/` |

---

## 6. Phased Delivery Milestones

- **Milestone 0 — Clio Disk Hygiene & Workspace Split (~1–2 days, zero-regret foundation):**
  - Fix Clio's verified seam bugs: `ORIGINAL_COMPOSER` overwrite & double-save ([src/tags.rs](../src/tags.rs)), FLAC read double-parse ([src/tags.rs](../src/tags.rs)), full ISO `YYYY-MM-DD` date preservation, explicit `ARTISTS`/`ALBUMARTISTS` for ambiguous single names, wire `config.hooks` ([src/config.rs](../src/config.rs)).
  - Convert `~/src/clio` into the modular Cargo workspace with all 40 existing tests and Tern shots passing untouched.
- **Milestone 1 — FRBR Depth, Audio Analysis & Scrobble Bootstrap:**
  - Add `editions`/`sources` (multi-format copy merging), `agents`/`edges`/`games`, `track_analysis`, `smart_views`, and decoupled filing-form vs. playback-policy derivation.
  - Port `meret-analysis` (fixing the `Analyzer::new` & odd-channel `Analyzer::push` panic hazards), `provider-wikidata`, `art.rs` (fixing hue bucket 24 OOB), and `RoaringBitmap` `HotColumns` + CJK `word_match`.
  - Implement Last.fm + ListenBrainz historical scrobble import & live outbound scrobbling so `Today`/Dormant/Picks and play counts are rich on day one.
- **Milestone 2 — Hub Daemon (HTTP/WS + Dual-Mode Playback) & Svelte 5 Workbench:**
  - Add Axum HTTP/WS API, Tailscale-ready original/Opus audio streaming, and remote zone switching (`amarna` `mpv` vs. local device) to `clio-daemon`.
  - Ship the embedded **Svelte 5 Workbench**: instant query bar + cascaded facets + 4 Canvas2D brushable histograms + virtualized release/track table + FRBR Release/Edition/Work/Person/Label/Game inspector + 240-bin Canvas2D Body dial + Today/Resume/Dormant/Picks.
- **Milestone 3 — The Digging Engine, Auditioning & Want → Clio Loop:**
  - Add `leads`, `lead_clues`, `hunt_dossiers`, `hunt_items`, and port `leads::converge`.
  - Wire MusicBrainz relationship/discography digging, Wikidata game lineages, Discogs small-label/pressing lookups, Last.fm similar/tags, and ListenBrainz similar-user neighbors.
  - Wire `mpv`/proxied HTTP auditioning (Bandcamp, Internet Archive, `yt-dlp`), 1-key triage (`p`/`w`/`h`/`x`/`d`), and automatic Want clearance inside `clio import`.
- **Milestone 4 — Blackwell GPU Embeddings & Sonic Lens / Radio:**
  - Build the `embedder/` `uv` + CUDA sidecar worker on `amarna` (evaluating MERT vs. CLAP on a real subset of obscure tracks from your library first to verify quality before indexing the whole NAS).
  - Write `embeddings.f16`, expose Rust nearest-neighbor queries for owned-library **Sonic Radio** and the 4th Digging **Sonic Lens** (including embedding auditioned leads).
