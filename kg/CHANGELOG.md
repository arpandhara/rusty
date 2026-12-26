# Changelog

All notable changes to `kg` are documented in this file. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
semantic versioning once releases are tagged.

## [Unreleased]

### Added

- **Embedding API for first-party VCS hosts.** `kg::repository` now owns the
  manifest, initialization, and status logic previously private to the CLI, and
  re-exports `init_kg_repository`, `init_kg_repository_with_store`,
  `status_kg_repository`, `status_kg_repository_with_store`, `InitOutcome`,
  `StatusOutcome`, `Manifest`, and the manifest constants. `kg init` and
  `kg status` keep their existing output and behavior.
- **Configurable ignore filenames.** `DiscoveryOptions::ignore_filenames` and
  `EngineConfig::ignore_filenames` accept additional ignore files. The default
  remains `.kgignore`; a host such as Rusty passes
  `[".kgignore", ".rustyignore"]` so full discovery matches its own ignore rules.
- A symlinked store directory is rejected by the init API, and init is
  idempotent (`AlreadyInitialized` on a second call).

### Changed

- Pin `tree-sitter-language` to 0.1.7 for Rust 1.88 and refresh the locked
  Serde, JSON and pin-project-lite dependencies. No graph format change.
- Test the embedding example as a doctest and include both license texts in
  the standalone package.
- Store directory resolution is shared by the CLI and the library instead of
  being duplicated in `src/main.rs`.
