# Extraction

- Source: MonoHarness@`292c7435`, path `plugins/telegram/` → repository root.
- History attribution: `EXTRACTION-HISTORY.txt` (`git log --follow -- plugins/telegram` at extraction; `git-filter-repo` unavailable, no history rewrite in the source repo).
- Package/binary: `body-telegram` `0.1.0`, edition 2024, Apache-2.0 (`LICENSE` copied). Gateway plugin id stays `telegram`.
- Manifest changes vs source (only):
  - Dropped `[workspace]` inheritance → explicit `0.1.0` / `2024` / `Apache-2.0`, own `[workspace]` root, per-package lints identical to MonoHarness workspace lints.
  - `monoharness-body-kit` / `monoharness-body-sdk`: `{ version = "0.1.0", path = "../Mono-SDK/..." }` (portable sibling-relative; publish later drops `path`).
  - Independent `Cargo.lock` generated in this repo.
- No `.rs` changes in the extraction commit.

## Owner delta (reconciled only here)

The original checkout (`/home/muqsith/Projects/MonoHarness`) carries an uncommitted owner edit to `plugins/telegram/src/lib.rs` (+102/−8 vs `292c7435`) that extraction must not lose and must not touch in place. It is reconciled in this repository as a **separate commit on top of extraction**, derived read-only via `git diff`:

- Verbatim patch: `docs/owner-delta-telegram.patch`
- SHA-256: `9de0791f940c08f1b010618820df64daa3c42059eef37547fd7a26d874b46727`
- Content: `resolve_tg_user_actor` / `resolve_tg_user_actor_with_map` honoring `MONOHARNESS_TG_USERNAME_ACTORS` (`username=actor_id,...`, case-insensitive, `@` optional) before falling back to `tg:user:<id>`; 7 call sites + unit test. Unset variable ⇒ behavior identical to `292c7435`.
- Untracked original-checkout files (`lab/adapters/venv-freeze.txt`, `training/venv-freeze.txt`) were not copied or modified.
- Cutover precondition: before `plugins/telegram` is removed from MonoHarness, land this delta (or this commit) there and re-verify; do not apply the patch twice.

## Compatibility contract

- Waist-2 `monoharness.body.v1`, protocol `1.0`; compat `(M_msg == M_gw) && (m_msg <= m_gw)` (authority: MonoHarness `crates/protocol`).
- Binary file name `body-telegram` (Gateway discovery by name), config `telegram.toml` via `MONOHARNESS_PLUGIN_CONFIG`, state via `MONOHARNESS_PLUGIN_STATE_DIR`/`MONOHARNESS_BODY_STATE_DIR`. No migration.

## Gates

1. **SDK publication:** `Mono-SDK` crates unpublished — a lone clone will not build until `../Mono-SDK` sits beside this repo or the crates reach crates.io.
2. **Conformance:** `monoharness-conformance body --level must` runs from MonoHarness (`scripts/conformance.sh`); authority not relocated.
3. **Cutover:** MonoHarness `plugins/telegram` stays until independent tests + install/upgrade fixtures pass and owner-requested delta is landed upstream. No remote/push/publication performed by extraction.
- OpenSpec: MonoHarness change `extract-telegram-whatsapp-pilots`.
