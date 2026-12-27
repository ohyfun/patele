# Third-party licenses

patele itself is MIT-licensed (see `Cargo.toml::workspace.package.license`).
This file lists the third-party assets that ship inside the patele binary
or repository, with their respective licenses.

## Rust source code (adapted)

### OpenAI Codex — daemon lifecycle

- **Adapted into**: `crates/patele-core/src/daemon.rs` (pid-record ownership,
  operation lock, SIGTERM stop ladder, readiness probe) and
  `crates/patele-cli/src/{daemon_cli,legacy_takeover}.rs` (the `patele daemon`
  lifecycle command surface), introduced in v0.9.7.
- **Derived from**: `codex-rs/app-server-daemon` — chiefly
  `src/backend/pid.rs` (`PidRecord`, setsid detach, `process_start_time`
  PID-reuse guard, stop poll + grace ladder), `src/lib.rs` (lifecycle
  command/status enums, `daemon.lock` operation lock) and `src/client.rs`
  (control-socket `initialize` readiness probe). The code was rewritten for
  patele's MCP Unix socket and paths, not copied verbatim.
- **Upstream**: <https://github.com/openai/codex>
- **License**: [Apache License, Version 2.0](https://github.com/openai/codex/blob/main/LICENSE)
- **Copyright**: OpenAI Codex, Copyright 2025 OpenAI (see the upstream `NOTICE`).

The Apache-2.0 license permits use, modification, and redistribution under
the terms of the license, including in MIT-licensed projects, provided the
attribution and license notice above are retained.

### OpenAI Codex — install channel + self-update

- **Adapted into**: `crates/patele-core/src/install_channel.rs` (install-method
  enum + `detect()` priority ladder) and `crates/patele-cli/src/update.rs`
  (`patele update` channel→action mapping), introduced in v0.9.7.
- **Derived from**: `codex-rs/install-context/src/lib.rs` (`InstallMethod`
  enum + `current()` env/path detection) and `codex-rs/tui/src/update_action.rs`
  (`UpdateAction` enum + per-channel command mapping). The managed-package /
  releases machinery was dropped, a marker-file layer was added, the command
  table was replaced with patele's install.sh pipeline, and the upgrade-restart
  contract (probe → drain → graceful restart → version verify) is
  patele-specific — this is a rewrite, not a verbatim copy.
- **Upstream**: <https://github.com/openai/codex>
- **License**: [Apache License, Version 2.0](https://github.com/openai/codex/blob/main/LICENSE)
- **Copyright**: OpenAI Codex, Copyright 2025 OpenAI (see the upstream `NOTICE`).

## Fonts

### JetBrains Mono Regular

- **Vendored at**: `crates/patele-core/assets/fonts/JetBrainsMono-Regular.ttf`
- **Used by**: V0.2.2 F38 — terminal screenshot pipeline. Baked into the
  `patele` binary via `include_bytes!` so screenshot rendering has zero
  system-font dependencies. Users can override at runtime by setting
  the `PATELE_SCREENSHOT_FONT_TTF` environment variable.
- **Upstream**: <https://github.com/JetBrains/JetBrainsMono>
- **Version vendored**: v2.304 (released 2023-01-14)
- **License**: [SIL Open Font License, Version 1.1](https://scripts.sil.org/OFL)
- **Copyright**: Copyright 2020 The JetBrains Mono Project Authors
  (<https://github.com/JetBrains/JetBrainsMono>)

The OFL permits embedding and redistribution of the font as part of
software, including binary forms; it forbids sale of the font as a
standalone product. Derivative works of the font (which patele does
not produce) must use a Reserved Font Name distinct from the original.

## JavaScript / Web assets

### Scalar API Reference standalone bundle

- **Vendored at**: `crates/patele-web/assets/scalar-standalone.js`
- **Used by**: `/api/docs` interactive OpenAPI reference (served by the embedded web layer).
- **Upstream**: <https://github.com/scalar/scalar>
- **License**: MIT License (see the header notice inside the vendored file).

### Web fonts (self-hosted)

- **Vendored at**: `crates/patele-web/web/public/fonts/` (`Outfit-Variable.woff2`, `IBMPlexMono-*.woff2`)
- **Upstream**: Outfit (Google Fonts / Rodrigo Fuenzalida) and IBM Plex Mono (IBM), both under the SIL Open Font License 1.1.

Portions of the web console are derived from Agent of Empires (MIT) — see `crates/patele-web/web/LICENSE.aoe-mit` and `crates/patele-web/web/NOTICE`.
