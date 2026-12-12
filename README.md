# Clio

Clio is a fast, Rust-based music library manager and autotagger — a modern successor to `beets` with friendlier defaults, transactional undoable disk writes, a rich MusicBrainz-aligned metadata model, and first-class integration with [Tern](https://stencil.so) and Meret.

## Design

See [docs/design.md](docs/design.md) for the full architecture, domain model, path layout presets, query language, playback daemon, and Tern integration plan.

## Tern Integration

Running `clio ls`, `clio show`, `clio review`, or `clio player` inside [Tern](https://stencil.so) renders native Tern Surface Protocol (TSP) tables, detail cards, and interactive surfaces (and falls back cleanly to plain text everywhere else, or when `TERN_TSP=0`).

To build and install the release `clio` binary (`~/.local/bin/clio`) and link/reload the bundled Tern plugin in one step:

```sh
mise run install
```

Or link the plugin on its own (the `clio/now-playing` chrome widget, palette commands such as Pick release… and Open Clio player, and Carly tools):

```sh
mise run tern:link
```

## Development

Tooling is managed with [mise](https://mise.jdx.dev/):

```sh
mise run fmt
mise run lint
mise run test
mise exec -- cargo run -- --help
```

To check the Tern surfaces by eye, `mise run shots` renders the scenarios in `tests/shots/` against a synthetic library (`mise run fixture` rebuilds it) into `target/shots/clio/`, and `mise run audit` reports touch problems at phone width.
