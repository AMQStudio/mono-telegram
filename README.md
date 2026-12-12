# Mono-Telegram

Telegram Waist-2 (`monoagens.body.v1`) body binary `body-telegram` — extracted from MonoHarness `plugins/telegram` into its own repository. Plugin id in MonoHarness Gateway remains `telegram`; binary name, config name (`plugins/telegram.toml` via `MONOAGENS_PLUGIN_CONFIG`), state directory (`MONOAGENS_PLUGIN_STATE_DIR`), and wire format are unchanged, so existing state/pairing keep working.

## Build / test

Requires the sibling SDK repository (unpublished gate, see `EXTRACTION.md`):

```sh
# layout: <staging>/Mono-SDK  <staging>/Mono-Telegram
cargo test
cargo build --release   # produces body-telegram
```

Offline smoke (no token, pure NDJSON on stdout):

```sh
./target/release/body-telegram --offline   # answer body/discover on stdin
```

## Configuration

- Token: `--token-env TELEGRAM_BOT_TOKEN` (Gateway preset default) or env `TELEGRAM_BOT_TOKEN`.
- Config file: `MONOAGENS_PLUGIN_CONFIG` (auto-generates a commented default `telegram.toml`).
- State: `MONOAGENS_PLUGIN_STATE_DIR` (fallback `MONOAGENS_BODY_STATE_DIR` via `monoagens-body-kit`).
- Optional: `MONOAGENS_TG_USERNAME_ACTORS="username=actor_id,..."` maps Telegram usernames to Waist-2 actor ids (case-insensitive, `@` optional); unset falls back to `tg:user:<numeric_id>`. See `docs/owner-delta-telegram.patch`.

## Conformance

Waist-2 B-MUST conformance is authoritative in MonoHarness (`monoagens-conformance`). Run:

```sh
MONOHARNESS_DIR=/path/to/MonoHarness scripts/conformance.sh ./target/release/body-telegram
```

License: Apache-2.0.
