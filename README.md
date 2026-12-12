# Clio

Clio is a fast, Rust-based music library manager and autotagger — a modern successor to `beets` with friendlier defaults, transactional undoable disk writes, a rich MusicBrainz-aligned metadata model, and first-class integration with [Tern](https://stencil.so) and Meret.

## Design

See [docs/design.md](docs/design.md) for the full architecture, domain model, path layout presets, query language, playback daemon, and Tern integration plan.

## Tern Integration

Running `clio ls`, `clio show`, `clio review`, or `clio player` inside [Tern](https://stencil.so) renders native Tern Surface Protocol (TSP) tables, detail cards, and interactive surfaces (and falls back cleanly to plain text everywhere else, or when `TERN_TSP=0`).

To enable the `clio/now-playing` chrome widget, `clio.player` host block, and command palette launchers (`Clio: Pick Release & Play…`, `Clio: Play / Pause`, etc.), link the bundled plugin:

```sh
tern plugin link ./tern
```

## Development

Tooling is managed with [mise](https://mise.jdx.dev/):

```sh
mise run fmt
mise run lint
mise run test
mise exec -- cargo run -- --help
```
