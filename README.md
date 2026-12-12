# Clio

Clio is a fast, Rust-based music library manager and autotagger — a modern successor to `beets` with friendlier defaults, transactional undoable disk writes, a rich MusicBrainz-aligned metadata model, and first-class integration with [Tern](https://stencil.so) and Meret.

## Design

See [docs/design.md](docs/design.md) for the full architecture, domain model, path layout presets, query language, playback daemon, and Tern integration plan.

## Development

Tooling is managed with [mise](https://mise.jdx.dev/):

```sh
mise run fmt
mise run lint
mise run test
mise exec -- cargo run -- --help
```
