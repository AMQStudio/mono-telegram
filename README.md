# Mono-Telegram

Connects a Telegram bot to an assistant of MonoHarness. People write to the bot, in private or in groups, and the assistant answers.

## Connect a bot

Create a bot with [@BotFather](https://t.me/BotFather), then give its token on the plugin's page in MonoHarness. A bot sees only the chats it was added to, and nothing that was written before.

## Build / test

Needs [`mono-sdk`](https://github.com/AMQStudio/mono-sdk) in a folder next to this one:

```sh
git clone https://github.com/AMQStudio/mono-sdk
git clone https://github.com/AMQStudio/mono-telegram
cd mono-telegram
cargo test
cargo build --release   # produces body-telegram
```

Offline smoke (no token, pure NDJSON on stdout):

```sh
./target/release/body-telegram --offline   # answer body/discover on stdin
```

## History and channels

- **No chat history API**: the Telegram Bot API (`https://core.telegram.org/bots/api`) provides no history method. Pending updates from `getUpdates` are stored by Telegram for **at most 24 hours**. Pending updates newer than 12 hours are delivered normally (so the assistant can still reply to someone who wrote while offline); updates older than 12 hours are emitted with `history: true` and no addressees.
- **Channels**: `channel_post` and `edited_channel_post` (in channels where the bot is an administrator) are emitted read-only as `tg:channel:<id>` with `chat_kind: "channel"` and `chat_title`. Anonymous reaction counts (`message_reaction_count`), non-anonymous poll votes (`poll_answer`), and bot membership changes (`my_chat_member`) are requested in `allowed_updates`.
- **Stickers**: static stickers send the WebP image as attachment. Animated (`.tgs`) and video (`.webm`) stickers send the static `thumbnail` as the attachment with `is_animated: true` (or metadata only when Telegram provides no thumbnail).

## Configuration

- Token: `--token-env TELEGRAM_BOT_TOKEN` (Gateway preset default) or env `TELEGRAM_BOT_TOKEN`.
- Config file: `MONOHARNESS_PLUGIN_CONFIG` (auto-generates a commented default `telegram.toml`).
- State: `MONOHARNESS_PLUGIN_STATE_DIR` (fallback `MONOHARNESS_BODY_STATE_DIR` via `monoharness-body-kit`).
- Optional: `MONOHARNESS_TG_USERNAME_ACTORS="username=actor_id,..."` maps Telegram usernames to Waist-2 actor ids (case-insensitive, `@` optional); unset falls back to `tg:user:<numeric_id>`.
- Capability metadata (`kind`, `spill`, `label`) is declared in `mono.plugin.toml`.

## Conformance

Waist-2 B-MUST conformance is authoritative in MonoHarness (`monoharness-conformance`). Run:

```sh
MONOHARNESS_DIR=/path/to/MonoHarness scripts/conformance.sh ./target/release/body-telegram
```

License: Apache-2.0.
