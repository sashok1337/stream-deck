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

| Key | Display | Press |
|---|---|---|
| 0 | All-core CPU usage | Focus or open Activity Monitor |
| 1 | RAM in use | Focus or open Activity Monitor |
| 2 | Claude five-hour and seven-day usage | Focus or open iTerm2 |
| 3 | Codex seven-day usage and 24-hour reset forecast | Focus or open Codex desktop (`com.openai.codex`, named ChatGPT on this Mac) |
| 4 | All Mac inputs and an optional Teams meeting indicator | Mute or unmute all controllable inputs and sync Teams if available |
| 5–7 | Black | Inactive |

Graphs show the last 60 one-second samples on a fixed 0–100% scale. CPU needs a second reading. On macOS, `sysinfo` 0.37.2 counts active, wired, compressed-storage and speculative pages. RAM shows those bytes in decimal GB (10⁹ bytes) and as a percentage of physical memory. Activity Monitor can account for memory differently.

## Optional usage feeds

Live mode works with missing feeds. Personal usage bars show percent **used** and time until reset. `~` marks a reading at least 15 minutes old. `--` means missing or expired. After a reset, the display waits for a new observation.

**Codex.** Sign in to the Codex CLI with a supported account. Neo looks for `codex` on PATH, then the CLI bundled with ChatGPT.app. To override discovery, run `NEO_CODEX_PATH="/absolute/path with spaces/codex" ./target/release/neo --live`. Neo initializes [Codex app-server](https://developers.openai.com/codex/app-server/) over stdio and calls `account/rateLimits/read` about every five minutes, with retries on failure. The CLI may contact its service. Neo requests no generation.

**Claude Code.** Sign in to the Claude CLI. Neo starts `claude --safe-mode` in a temporary pseudo-terminal and checks for the built-in [`/usage` command](https://code.claude.com/docs/en/commands) before submitting it once. It does this at startup, every 15 minutes, on wake if stale and shortly after resets. Neither Claude Code nor iTerm needs to stay open. The probe requests no model generation and leaves Claude settings alone.

Run `cargo run --locked -- --claude-usage` to check the live percentages and reset times without USB or cached results. The probe uses your working directory and never accepts a [workspace trust prompt](https://code.claude.com/docs/en/security). To use a project already trusted by Claude, set this variable for both commands.

```sh
export NEO_CLAUDE_CWD="/absolute/path/to/trusted/project"
./target/release/neo --claude-usage
./target/release/neo --live
```

Set `NEO_CLAUDE_PATH` to the absolute CLI path if needed. For missing readings, run `claude --safe-mode` in the same directory and check `/usage` manually. Review any trust request yourself. Wait before retrying rate limits. Versions can change the English panel layout. The probe requests UTC and interprets resets to the displayed minute. Temporary failures preserve the previous readings until expiry.

Both Claude sources store only percentages, resets and observation times in `~/Library/Caches/neo/claude.json` (directory 0700, file 0600). Set `NEO_CACHE_DIR` to the same absolute private directory in both environments to relocate it. An explicit 0% session without a timer shows 0% and `--` until a reset is reported. This reading expires after 30 minutes.

### Optional Claude status line

For extra updates after eligible Claude Code responses, install a stable helper copy. Repeat after rebuilding.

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

Restart Claude Code. Neo picks up [status line](https://code.claude.com/docs/en/statusline) updates automatically.

**Rollback.** Restore the saved `statusLine` entry or remove the newly added field, then restart Claude Code. Optionally delete the installed helper and wrapper under `~/.local/lib/neo/`. Independent CLI polling continues to use the cache.

## Codex reset forecast

The top of key 3 shows **your weekly usage** and scheduled reset countdown. **Reset in 24h** below it is [LunarWerx’s](https://codex.lunarwerx.com/) independent estimate of the chance of an unscheduled global Codex reset in the next 24 hours. An 84% forecast says nothing about your remaining quota. Each section works independently, and pressing the key always opens or focuses Codex.

The first observed global reset establishes a baseline. Each newer reset prompts one extra account check, subject to Codex rate limits. Only confirmed account data changes personal usage. Neo never redeems credits.

**Privacy.** By default, live mode sends an anonymous HTTPS GET to [the LunarWerx forecast endpoint](https://codex.lunarwerx.com/api/v1/forecast) with certificate verification enabled. The service can see your public IP and request timing. Neo sends no usage data, credentials, cookies, account identifiers, conversations or device details. This feature adds no telemetry or macOS permissions.

Set environment variables before launching. For the weekly-only layout with no LunarWerx requests, run `NEO_FORECAST_ENABLED=false ./target/release/neo --live`.

| Variable | Default | Effect |
|---|---|---|
| `NEO_FORECAST_ENABLED` | `true` | Accepts `true`, `false`, `1` or `0` |
| `NEO_FORECAST_REFRESH_INTERVAL_SECONDS` | `300` | Poll interval from 1 to 86,400, raised to 300 if lower |
| `NEO_FORECAST_STALE_AFTER_SECONDS` | `600` | Maximum age since UTC `generatedAt`, from 1 to 600 |
| `NEO_FORECAST_REQUEST_TIMEOUT_SECONDS` | `10` | Timeout per request from 1 to 120 |

Use whole seconds. Neo rejects invalid settings. On startup and wake, Neo reuses fresh data or refreshes as soon as allowed. It respects longer [API intervals](https://codex.lunarwerx.com/api) and `Retry-After`, with bounded exponential backoff on failures. Atomic writes preserve the last valid forecast and reset timestamp in `forecast.json` and polling limits in `forecast-schedule.json` across restarts. Both live in `~/Library/Caches/neo/` or `NEO_CACHE_DIR`.

If **Reset in 24h** shows `—`, the forecast is missing or stale. Check connectivity, the Mac’s clock and the cache directory’s write permissions. Neo retries automatically after outages or rate limits. A missing weekly reading instead calls for checking Codex CLI sign-in.

Run `cargo run --locked -- --preview` for nine offline cases in `target/preview/codex/`, including [native size](target/preview/codex/sheet.png), [4× inspection](target/preview/codex/sheet-4x.png) and [JPEG round-trip](target/preview/codex/sheet-jpeg.png) sheets.

## Microphone and Teams

Key 4 changes Core Audio input mute for **all connected, controllable inputs**, even with Teams closed. It reads back each change. Unmute enables all supported inputs, including ones muted before you started Neo. Quitting Neo clears the mic key and leaves the audio settings as they are. A newly connected input is checked on the next poll. No device is changed automatically.

| Display | Meaning and next press |
|---|---|
| Green Live | Press to mute |
| Red Muted | All detected inputs report muted. Press to unmute |
| Amber Mixed | Inputs or Teams disagree. Press to mute |
| Amber Partial | An input lacks a working mute control. Press to unmute the supported inputs |
| Teams | Only the meeting control is available. Red means muted, green means live |
| N/A | No control is available |

Run `./target/release/neo --doctor` to check each input. **Partial does not guarantee silence.** On this Mac the USB microphone accepted mute, but the Microsoft Teams Audio virtual driver reported success and stayed live. Check applications that use a virtual input separately. Neo never records audio or adjusts volume.

The [Teams indicator](target/preview/teams.png) is absent when closed, gray **T** when idle, a lock when permission or state is unknown, red **T** when muted and green **T** when live. The lock applies only to Teams integration. Input mute still works. Changes made in Teams or on a headset update the display when visible to macOS. Only a physical press triggers changes across devices.

To sync a Teams meeting, run `NEO_TEAMS_AX=1 ./target/release/neo --live`. In [System Settings → Privacy & Security → Accessibility](https://support.apple.com/guide/mac-help/allow-accessibility-apps-to-access-your-mac-mh43185/mac), allow the trusted launcher macOS identifies, such as iTerm2. This permission grants broad UI access. Neo uses NSWorkspace and NSRunningApplication to detect Teams (`com.microsoft.teams2`), then AXUIElement to verify one English microphone control and a leave button in the same meeting window. It presses only when the current state differs from the target and checks the result. Unrecognized or ambiguous windows disable meeting control. Neo never launches Teams or sends shortcuts. To disable sync, omit the flag and revoke the permission if no longer needed.

## Verify and troubleshoot

- Run `cargo test --locked` for offline tests or `cargo test --locked --test claude` for the helper with a temporary cache.
- If the Neo is unavailable, quit other deck controllers and reconnect the USB cable. Live mode retries automatically. Decline unexpected privilege requests and use preview while investigating.
- Check upright labels, updating graphs, inactive keys 5–7 and touch points, a minute change and two orange LEDs. Hold each top key to check one activation per press. Confirm a full redraw after reconnect and wake.
- Outside a call or recording, check both directions with Teams closed and compare `--doctor` before and after each press. With Teams open and Accessibility disabled, confirm the lock and that only inputs change.
- Enable Teams sync, check idle, join a test meeting and switch to another app. Toggle both ways and check that Teams stays in the background. Compare its indicator after using the Teams button and a headset control. A hardware-only mute may leave Teams live. Leave and quit Teams to verify the indicator changes to gray and disappears.
