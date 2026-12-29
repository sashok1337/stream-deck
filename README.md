# neo

A standalone macOS terminal dashboard for the Stream Deck Neo. The single `main` profile drives USB HID directly. Quit Elgato Stream Deck and OpenDeck before starting live mode.

## Run

From this directory with stable Rust installed (`brew install rust` on a new Mac), run the commands below. The first build downloads the locked dependencies. After that, preview and tests work offline.

```sh
cargo run --locked -- --preview
cargo run --locked -- --doctor
cargo run --locked -- --live
```

Preview needs no hardware or accounts. Open [the composite](target/preview/composite.png), [4× inspection](target/preview/composite-4x.png), [JPEG proof](target/preview/jpeg-proof.png) or [InfoBar](target/preview/infobar.png). Individual keys are `target/preview/key-0.png` through `key-7.png`.

Doctor checks the device, apps, CLI and cache without changing them. For daily use, run `cargo build --release --locked` and then `NEO_BRIGHTNESS=45 ./target/release/neo --live` (0–100, default 45). Keep the terminal open. Ctrl-C stops the dashboard.

| Key | Display | Press to focus or open |
|---|---|---|
| 0 | All-core CPU usage | Activity Monitor |
| 1 | RAM in use | Activity Monitor |
| 2 | Claude five-hour and seven-day usage | iTerm2 |
| 3 | Codex seven-day usage | Codex desktop (`com.openai.codex`, named ChatGPT on this Mac) |

Graphs show the last 60 one-second samples on a fixed 0–100% scale. CPU needs a second reading. On macOS, `sysinfo` 0.37.2 counts active, wired, compressed-storage and speculative pages. RAM shows those bytes in decimal GB (10⁹ bytes) and as a percentage of physical memory. Activity Monitor can account for memory differently.

## Optional usage feeds

Live mode works with either or both feeds missing. Bars show percent **used** and time until reset. `~` marks a reading at least 15 minutes old. `--` means missing or expired. After a reset, the display waits for a new observation.

**Codex.** Sign in to the Codex CLI with a supported account. Neo looks for `codex` on PATH, then the CLI bundled with ChatGPT.app. To override discovery, run `NEO_CODEX_PATH="/absolute/path with spaces/codex" ./target/release/neo --live`. Neo initializes [Codex app-server](https://developers.openai.com/codex/app-server/) over stdio and calls `account/rateLimits/read` about every five minutes, with retries on failure. The CLI may contact its service. Neo requests no generation.

**Claude Code.** Neo never edits Claude settings. To opt in, install a stable copy of the release binary. Repeat the install after rebuilding.

```sh
cargo build --release --locked
mkdir -p "$HOME/.local/lib/neo"
install -m 755 target/release/neo "$HOME/.local/lib/neo/neo"
```

Save your current `statusLine` entry, if any, from `~/.claude/settings.json`. Choose one setup below. The paths use this Mac’s home directory.

**Fresh status line.** Merge this field into the top-level JSON object, keeping other settings intact. The status line shows the working directory name.

```json
{
  "statusLine": {
    "type": "command",
    "command": "\"/Users/sashok/.local/lib/neo/neo\" claude-status >/dev/null 2>&1 || :; printf '%s' \"${PWD##*/}\""
  }
}
```

**Keep an existing status line.** Save this as `/Users/sashok/.local/lib/neo/status.bash`. Replace the example command inside the parentheses with the original shell command, including arguments. The Bash built-ins preserve the full JSON input, including trailing newlines. Only the original command supplies visible output and exit status.

```bash
#!/bin/bash
IFS= read -r -d '' payload || :
printf '%s' "$payload" | "/Users/sashok/.local/lib/neo/neo" claude-status >/dev/null 2>&1 || :
printf '%s' "$payload" | ( "$HOME/.claude/My Status Line.sh" )
```

Keep the other `statusLine` fields and replace only its `command` field with

```json
"command": "/bin/bash \"/Users/sashok/.local/lib/neo/status.bash\""
```

Restart Claude Code. The [status line](https://code.claude.com/docs/en/statusline) may first supply limits after an eligible API response. Neo picks up changes automatically. Only usage percentages, reset timestamps and observation times go into `~/Library/Caches/neo/claude.json` (directory 0700, file 0600). To relocate it, set `NEO_CACHE_DIR` to the same absolute private directory in both environments.

**Rollback.** Restore the saved `statusLine` entry or remove the newly added field, then restart Claude Code. Optionally delete the helper and wrapper you installed under `~/.local/lib/neo/` and the dedicated Neo cache directory.

## Verify and troubleshoot

- Run `cargo test --locked` for offline tests or `cargo test --locked --test claude` for the helper with a temporary cache.
- If the Neo is unavailable, quit other deck controllers and reconnect the USB cable. Live mode retries automatically. If macOS asks for unexpected privileges, decline and use preview while investigating. No elevated access is required by design.
- For a hardware smoke test, check upright labels, updating graphs, four blank inactive bottom keys, local time at a minute change and two orange LEDs. Press and hold each top key to check one activation per press. Touch points should do nothing. Unplug and reconnect, then sleep and wake the Mac. Confirm a full redraw each time.
