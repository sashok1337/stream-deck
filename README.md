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

Doctor checks the device, apps, CLI and cache without changing them. For a manual session, run `cargo build --release --locked` and then `NEO_BRIGHTNESS=45 ./target/release/neo --live` (0–100, default 45). Keep the terminal open. Ctrl-C or SIGTERM sent to the dashboard stops it and clears the microphone, meeting key and active reminder. If the login agent is running, stop it before starting a second live session.

| Key | Display | Press |
|---|---|---|
| 0 | All-core CPU usage | Focus or open Activity Monitor |
| 1 | RAM in use | Focus or open Activity Monitor |
| 2 | Claude five-hour and seven-day usage | Focus or open iTerm2 |
| 3 | Codex seven-day usage and 24-hour reset forecast | Focus or open Codex desktop (`com.openai.codex`, named ChatGPT on this Mac) |
| 4 | Microphone input status | Mute or unmute monitored inputs and sync Teams if available |
| 5 | Next Meeting | Tap to open the displayed meeting, hold to open Calendar |
| 6 | Black | Inactive |
| 7 | Sleep (bottom right) | Run `pmset displaysleepnow` |

CPU and RAM graphs advance every second. Neo reuses the eight most recent CPU label backgrounds and the last RAM background, then draws each graph from the current samples. Only changed images are encoded and sent to the deck.

Sleep blanks all eight keys, the InfoBar and both touch lights when Neo starts `pmset`. Neo also follows automatic display sleep. It ignores deck presses while dark and restores a fresh dashboard at the configured brightness on wake.

While dark, Neo pauses rendering, system metrics, microphone and Teams scans, calendar refreshes, usage and forecast polling, and release checks. Requests already in flight can finish. On wake, Neo refreshes the microphone and calendar, keeps usage polling deadlines and discards buffered button presses. The first frame can show the meeting or microphone as unavailable until their new readings arrive.

Neo listens for macOS screen notifications and checks display status once a second while awake. It takes a snapshot of keyboard and mouse event counts just before running `pmset`. While dark, Neo checks for wake at most ten times per second while connected. It compares event counts only until macOS confirms the display is off. No key codes or pointer positions are read. The wake state survives USB reconnection.

Live mode waits for a USB connection and an awake display before starting calendar access and usage probes. During a disconnect, Neo pauses rendering, microphone checks and new feed requests. Work already in progress can finish. Neo retries USB discovery and watches for release updates while awake. On reconnect it refreshes the display and calendar, keeps usage polling deadlines and waits for previously held keys to be released.

If the microphone action or meeting changes during a screen update, Neo ignores new presses on the affected key until the input queue is quiet. Release and press again if a tap coincided with the update. A meeting hold already in progress keeps its original target.

Graphs show the last 60 one-second samples on a fixed 0–100% scale. CPU needs a second reading. On macOS, `sysinfo` 0.37.2 counts active, wired, compressed-storage and speculative pages. RAM shows those bytes in decimal GB (10⁹ bytes) and as a percentage of physical memory. Activity Monitor can account for memory differently.

## Login and release updates on this Mac

The per-user LaunchAgent at `~/Library/LaunchAgents/local.neo.dashboard.plist` starts Neo at login and restarts it after an exit. No terminal is needed. After updating the source, run this from the project directory.

```sh
cargo build --release --locked
```

The login agent runs [Neo’s native launcher](macos/NeoHost.swift) in `~/Applications/Neo.app`. The launcher forwards SIGTERM to the dashboard and waits for a child-exit notification without polling. When the dashboard exits, the launcher returns its exit status to launchd.

macOS associates Calendar and removable-volume access with this installed app. Keep the launcher in place across normal Rust updates. Launcher changes require a separate build and installation, and replacing or re-signing the app can trigger new prompts. See [Apple’s explanation of code identity](https://developer.apple.com/documentation/technotes/tn3127-inside-code-signing-requirements/) and [removable-volume access](https://developer.apple.com/documentation/bundleresources/information-property-list/nsremovablevolumesusagedescription).

The launcher checks the configured checkout, volume UUID, ownership and permissions. It starts the release and sets `NEO_WATCH_RELEASE` to `~/Library/Application Support/Neo/neo`, a symlink to this checkout’s `target/release/neo`. The watcher uses the file identity of the mapped executable when macOS makes it available, so it can also detect a replacement that arrives during startup. After two stable checks of a replacement binary, the dashboard exits and launchd restarts the app with the update. If the build is missing at login, Neo uses the local `neo-fallback` installation snapshot until the linked release returns. Keep this checkout and its builds trusted, as new releases run with Neo’s permissions. Moving the checkout or changing drives requires updating the symlink, `NEO_CLAUDE_CWD` and the installed launcher's project settings.

**One-time migration on this Mac is complete.** For an existing installation using [the original shell launcher](macos/start-neo), `./macos/build-host` builds the small launcher with the macOS Swift compiler. `./macos/install-host` installs it once and backs up the old LaunchAgent in `~/Library/Application Support/Neo/local.neo.dashboard.before-host.plist`. Both scripts are separate from routine Cargo builds. To roll back, unload the agent, restore the backup to the original plist path with mode 600, and bootstrap it again.

Check status and recent messages with

```sh
launchctl print "gui/$(id -u)/local.neo.dashboard"
tail -20 "$HOME/Library/Logs/Neo/dashboard.log"
```

To stop until the next login, run `launchctl bootout "gui/$(id -u)/local.neo.dashboard"`. To start again immediately, run `launchctl bootstrap "gui/$(id -u)" "$HOME/Library/LaunchAgents/local.neo.dashboard.plist"`. The agent reads settings from its plist at load time. Shell exports affect manual sessions only.

## Optional usage feeds

While awake, Neo checks the local Claude cache every two seconds. Codex and forecast workers wait until their next deadline and recheck when the clock changes, a reset arrives or the session resumes. A forecast request cancelled before dispatch keeps the previous retry deadline.

Live mode works with missing feeds. Personal usage bars show percent **used** and time until reset. `~` marks a reading at least 15 minutes old. `--` means missing or expired. After a reset, the display waits for a new observation. Claude and Codex keep separate polling schedules. When both checks are due, Neo runs one CLI at a time to limit peak memory. A slow check can delay the other tile by the duration of a probe (normally a few seconds, with a 20-second exchange timeout).

**Codex.** Sign in to the Codex CLI with a supported account. Neo looks for `codex` on PATH, then the CLI bundled with ChatGPT.app. To override discovery, run `NEO_CODEX_PATH="/absolute/path with spaces/codex" ./target/release/neo --live`. Neo initializes [Codex app-server](https://developers.openai.com/codex/app-server/) over stdio and calls `account/rateLimits/read` about every five minutes, with retries on failure. The CLI may contact its service. Neo requests no generation.

**Claude Code.** Sign in to the Claude CLI. Neo starts `claude --safe-mode` in a temporary pseudo-terminal and checks for the built-in [`/usage` command](https://code.claude.com/docs/en/commands) before submitting it once. It does this on first connection, every 15 minutes while connected, on wake if stale and shortly after resets. Neither Claude Code nor iTerm needs to stay open. The probe requests no model generation and leaves Claude settings alone.

Run `cargo run --locked -- --claude-usage` to check the live percentages and reset times without USB or cached results. The probe uses your working directory and never accepts a [workspace trust prompt](https://code.claude.com/docs/en/security). To use a project already trusted by Claude, set this variable for both commands.

```sh
export NEO_CLAUDE_CWD="/absolute/path/to/trusted/project"
./target/release/neo --claude-usage
./target/release/neo --live
```

Set `NEO_CLAUDE_PATH` to the absolute CLI path if needed. For missing readings, run `claude --safe-mode` in the same directory and check `/usage` manually. Review any trust request yourself. Wait before retrying rate limits. Versions can change the English panel layout. The probe requests UTC and interprets resets to the displayed minute. It waits for the panel to settle so a split time or AM/PM suffix can arrive. If a reset could be in the current minute, Neo checks again in the next minute. Each probe accepts up to 1 MiB of terminal output. A conflicting command selection stops submission. Neo ignores reset times more than a minute beyond the expected five-hour or seven-day window. Temporary failures preserve the previous readings until expiry. After an account switch, a newer CLI reading can replace a cached window even if the new account resets earlier. Neo stores no account identifier.

Both Claude sources store only percentages, resets and observation times in `~/Library/Caches/neo/claude.json` (directory 0700, file 0600). Set `NEO_CACHE_DIR` to the same absolute private directory in both environments to relocate it. An explicit 0% session without a timer shows 0% and `--` until a reset is reported. This reading expires after 30 minutes.

### Optional Claude status line

For extra updates after eligible Claude Code responses, install a stable helper copy. The helper rejects status payloads larger than 1 MiB. Repeat after rebuilding.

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

If **Reset in 24h** shows `—`, the forecast is missing or stale. Check connectivity, the Mac’s clock and the cache directory’s write permissions. Neo retries automatically after outages or rate limits. An unreadable or malformed `forecast-schedule.json` pauses requests until the schedule is readable and valid again. If a write fails after a request, Neo still honors the new deadline in memory while running. A missing weekly reading instead calls for checking Codex CLI sign-in.

Run `cargo run --locked -- --preview` for nine offline cases in `target/preview/codex/`, including [native size](target/preview/codex/sheet.png), [4× inspection](target/preview/codex/sheet-4x.png) and [JPEG round-trip](target/preview/codex/sheet-jpeg.png) sheets.

## Next Meeting

Key 5 combines Teams, Google Meet and Zoom invitations across the calendars synced to this Mac. The link determines the provider, so Teams links on Google calendars and Meet links on Exchange calendars both work.

- **Tap** to open the invitation shown at key-down. Neo tries native Teams and Zoom Workplace first. Numeric Zoom links open directly in the registered Zoom app with the meeting ID and any embedded invitation token. Personal Zoom aliases, unsupported token formats and failed native handoffs use the original HTTPS link. Google Meet and Zoom web links use your configured browser. Neo only opens a meeting on a tap. It rechecks the invitation before each handoff, including browser fallback. All attempts share a three-second deadline. Zoom controls audio, video and whether you see a [preview before joining](https://support.zoom.com/hc/en/article?id=zm_kb&sysparm_article=KB0061118). Depending on your settings, a tap may take you straight into the meeting. A tap without a meeting or usable link opens Calendar.
- **Hold for 700 ms** to open Calendar. Neo asks Calendar to show the selected occurrence when it has a suitable identifier. Support for navigating to a specific event varies by macOS version. Releasing after a hold never opens a link.
- The key shows the local start time, a two-line title and time to start. Tomorrow and later dates use a day label for distant events. The countdown turns blue in the last hour, yellow at 15 minutes and orange under five minutes. Green **JOIN** and time left refer to the scheduled interval. A small green handset on a Teams meeting means the optional Teams adapter detects a call. It cannot verify that the call matches this invitation.
- A meeting stays available for late joining until its scheduled end. A new meeting within five minutes takes precedence. Ties use calendar priority, then stable IDs. For overlapping active meetings with equal priority the most recently started wins.
- The right LED changes from dashboard orange to yellow at 15 minutes, breathes orange under five minutes and green under one minute, then holds green for two minutes while the meeting is selected. The left LED and touch navigation are unchanged. At five minutes and one minute the InfoBar temporarily shows the next meeting for five seconds and then restores the clock. Old alerts are skipped after sleep. On wake, Neo discards queued key presses and waits for held keys to be released. The meeting key shows **Updating** until the calendar refreshes. An old invitation cannot be opened during that wait.

### Calendar accounts and access

1. Open **System Settings → Internet Accounts → Add Account** or **Calendar → Add Account**. Choose **Microsoft Exchange** for a supported Microsoft 365 or Exchange account, or **Google** for Google Calendar. Sign in, complete the organization’s prompts and enable **Calendars** for that account. Repeat for other accounts. iCloud calendars already enabled on this Mac work too. See [Apple’s calendar account guide](https://support.apple.com/guide/calendar/add-or-delete-calendar-accounts-icl4308d6701/mac).
2. In Calendar, confirm the expected calendars and occurrences are visible and current. Outlook-only calendars, calendars blocked by an administrator, and fields kept only in the provider’s client are unavailable through EventKit. Google and iCloud can both appear as CalDAV. EventKit exposes the source type, which may differ from the service name.
3. On first live launch, allow Calendar access for the requesting app. macOS 14 and later require **Full Access** to read events. Older systems use the prior Calendars prompt. To review a denial, open **System Settings → Privacy & Security → Calendars**. Without access the key shows **No access** and the rest of Neo continues working. The key requires no Accessibility, Full Disk Access, Screen Recording or Input Monitoring permission.

Neo uses [EventKit’s read authorization](https://developer.apple.com/documentation/EventKit/accessing-calendar-using-eventkit-and-eventkitui) and implements no event writes. Calendar processing is local. Neo reads dates, title, invitation status, URL, location, structured location and notes. It checks the current user's RSVP and discards the raw event after filtering. Only a physical press passes a validated link to the destination app. Calendar data never goes to the usage or forecast providers. Diagnostics omit meeting titles, descriptions, attendees and links. The only persisted reminder data is an eight-byte trigger timestamp in the private `~/Library/Caches/neo/calendar-reminder` file (or `NEO_CACHE_DIR`). If that location is unavailable, duplicate suppression lasts for the current process.

Cargo binaries embed both calendar purpose strings. For the login dashboard, grant access to **Neo** in System Settings. Terminal diagnostics and separately packaged builds can have independent permission entries. Check the login dashboard’s own `Calendar access` line in `~/Library/Logs/Neo/dashboard.log` before troubleshooting a terminal permission. To build a standalone app for manual use, use the commands below.

```sh
cargo build --release --locked
./macos/package release
```

Open `target/release/Neo.app` in Finder after stopping any existing live dashboard. The bundle starts in live mode and runs without a Dock icon. For a development bundle, use `cargo build --locked` and `./macos/package debug`. Packaging signs a separate copy and leaves the symlink and login agent intact. The default local ad-hoc signature can require another grant after a rebuild. Set `NEO_SIGN_IDENTITY` to an available signing identity for more stable attribution. Repackage after each update if using the bundle.

### Calendar configuration

Neo reads environment variables at startup. Prefix each setting below with `NEO_CALENDAR_`. The same names go in the LaunchAgent’s `EnvironmentVariables` dictionary. Reload the agent after changing the plist. These manual examples assume the agent is stopped.

```sh
# Hide titles on both displays, keep the right LED and disable clock interruptions.
NEO_CALENDAR_SHOW_MEETING_TITLE=false NEO_CALENDAR_INFOBAR_ENABLED=0 ./target/release/neo --live

# Replace these placeholders with calendar identifiers from "calendar list".
NEO_CALENDAR_IDS="work-id,personal-id" NEO_CALENDAR_PRIORITY="work-id,personal-id" \
  NEO_CALENDAR_PREFERRED_BROWSER=com.apple.Safari ./target/release/neo --live
```

| Setting suffix | Default | Meaning |
|---|---|---|
| `ENABLED` | `true` | Set false to leave key 5 black and skip EventKit entirely in live mode |
| `LOOKAHEAD_DAYS` | `7` | Rolling window in 24-hour days, 1–365 |
| `REFRESH_INTERVAL_SECONDS` | `60` | Fallback polling, 10–86400 seconds |
| `IDS` | empty | Comma-separated calendar IDs, empty includes all eligible calendars |
| `PRIORITY` | empty | Comma-separated IDs, highest priority first |
| `INCLUDE_ALL_DAY`, `INCLUDE_DECLINED`, `INCLUDE_FREE_EVENTS` | `false` each | Independently opt in to these events |
| `REQUIRE_MEETING_LINK` | `true` | False also allows ordinary events, which open in Calendar |
| `SHOW_MEETING_TITLE` | `true` | False replaces titles with provider names on both displays |
| `PREFERRED_BROWSER` | `default` | Registered browser bundle ID for Google Meet and Zoom, with system fallback |
| `PREFER_NATIVE_TEAMS` | `true` | False uses HTTPS directly for Teams |
| `PREFER_NATIVE_ZOOM` | `true` | False uses HTTPS directly for Zoom |
| `REMINDERS_ENABLED` | `true` | Master switch for the right LED and InfoBar |
| `LED_ENABLED`, `INFOBAR_ENABLED` | `true` each | Independent reminder controls |
| `INFOBAR_DURATION_SECONDS` | `5` | 1–60 seconds |
| `REMINDER_MINUTES` | `5,1` | Comma-separated lead times in minutes, 1–1440 |
| `UPCOMING_THRESHOLD_MINUTES`, `IMMINENT_THRESHOLD_MINUTES` | `15`, `5` | Countdown and LED thresholds, 1–60. Imminent must be no greater than upcoming and also controls the meeting handoff |

### Calendar verification and troubleshooting

```sh
./target/release/neo calendar doctor
./target/release/neo calendar authorize
./target/release/neo calendar list
./target/release/neo calendar next
```

- **doctor** reports authorization, available and selected calendar counts, eligible events, provider totals and missing links. **authorize** requests permission for the current launch context. **list** prints calendar names, account types and IDs. Keep this output private. **next** reports local time, provider, countdown and link availability. Only **authorize** and live mode request access.
- If a meeting is missing, check Calendar on the Mac and use **View → Refresh Calendars**. Recheck IDs after account changes. EventKit expands recurring events and exceptions. Neo excludes cancelled, finished, birthday and recognized holiday events, applies the settings above, and collapses copies with a shared event ID or conference address and occurrence start time. Holiday calendars have no dedicated EventKit type, so common localized names are matched. Explicit IDs override the name filter. EventKit birthday calendars and birthday sources are always excluded.
- To keep large calendars manageable, Neo reads the nearest dates first in batches of up to eight days. Live mode stops once later dates cannot affect the display before the next refresh. Calendar diagnostics still scan the full configured range. Each link field is searched through the first 65,536 UTF-16 units. Neo discards incomplete links at the cutoff. Titles are limited to 2,048 input units and 256 normalized characters.
- A calendar query that stalls for more than ten seconds leaves the key in **Updating**. Neo keeps only one query in flight, rejects late results and can exit while waiting. The first retry follows five seconds after a late query returns. Each consecutive overrun doubles the delay up to five minutes. A timely result restores the normal polling interval.
- EventKit may omit online meeting fields or an RSVP, and sync timing depends on the account. Neo accepts supported HTTPS Teams, Google Meet and Zoom join paths, including validated Microsoft Safe Links and Google URL wrappers. Zoom supports numeric [meeting links](https://support.zoom.com/hc/en/article?id=zm_kb&sysparm_article=KB0062607) under `/j/` and [personal links](https://support.zoom.com/hc/en/article?id=zm_kb&sysparm_article=KB0068443) under `/my/` on `zoom.us` or one regional or organization subdomain. Host-start, registration and custom protocol links are excluded. It skips unrelated links and never contacts a redirect service to resolve a link. A missing-link count includes ordinary appointments too. A calendar change immediately invalidates old actions and pending results. The calendar worker wakes on edits and query completion. It groups changes for 650 ms, up to two seconds per burst, and refreshes on wake and on the fallback timer. Countdowns use absolute timestamps and are drawn in local time.
- Run `cargo run --locked -- --preview` for [20 key states](target/preview/calendar/sheet.png), [4× inspection](target/preview/calendar/sheet-4x.png), [JPEG proof](target/preview/calendar/sheet-jpeg.png) and the [reminder dashboard](target/preview/calendar/dashboard.png). These use mock meetings. On hardware, check short and long presses, the pre-join screen without joining, title privacy, right LED transitions, clock restoration, schedule edits and sleep/wake.

## Microphone, Zoom and Teams

Key 4 controls connected Core Audio inputs, excluding the **Microsoft Teams Audio** virtual device. Neo skips it for both mute commands and status checks. It must match the exact device name and report virtual transport. Other inputs remain monitored. Neo verifies the inputs before writing and reads back each change. Unmute enables all supported, monitored inputs, including ones muted before you started Neo. Quitting Neo clears the mic key and leaves the audio settings as they are. No device is changed automatically.

While awake, Neo checks mute values every 400 ms. It watches for device, stream, channel and control changes, including devices acquiring their first input. It rediscovers inputs on the next check after a change, roughly every 800 ms while muted and every four seconds otherwise. Core Audio restarts and device-list changes invalidate old registrations. If registration fails, Neo scans on every check and retries failed listeners after 30 seconds. Button presses wake the worker immediately. Neo drops the listeners during display sleep or USB disconnect and rediscovers the inputs on resume.

**Zoom uses system input mute only.** No Accessibility permission is needed. Zoom’s own mute icon can remain live when the input is muted, and a mute applied inside Zoom stays in effect when Neo unmutes the input. On this Mac, select **Studio Display Microphone** in Zoom’s audio settings. Outside a meeting, watch the [Zoom input meter](https://support.zoom.com/hc/en/article?id=zm_kb&sysparm_article=KB0062765) while speaking and pressing key 4 to verify that the selected input goes silent and comes back.

| Display | Meaning and next press |
|---|---|
| Green Live | Press to mute |
| Red Muted | All monitored inputs report muted. Press to unmute |
| Amber Mixed | Some monitored inputs are muted and others are live. Press to mute |
| Amber Partial | Some inputs could not be muted or verified. Press to unmute the supported inputs |
| N/A | No controllable input or no fresh reading. Presses have no effect, including in Teams |

Run `./target/release/neo --doctor` to check monitored inputs and see whether the Teams virtual device was excluded. **Partial** means Neo could not confirm mute on every monitored input. A failed mute that leaves the same inputs **Mixed** keeps the next press set to mute. **Muted** does not cover audio routed through the excluded device. Neo never records audio or adjusts volume.

The [microphone key](target/preview/microphone.png) shows only the state reported by Core Audio. Teams and Zoom can have their own mute states. The displayed input state determines the action. Readings older than two seconds expire. When the same inputs are still live, a pending Teams confirmation or a change in Teams cannot block a local mute. A press during a Teams-only redraw can mute local inputs but cannot unmute or toggle Teams. Repeated failed background Teams scans back off for up to 16 seconds while local checks continue. With Teams sync enabled, Neo cancels an unmute if the meeting or inputs changed and only unmutes Teams after verifying the inputs. If a slow Teams scan leaves too little time for readback and a second check, Neo cancels the synchronized unmute before changing local inputs. An unexpected delay or failure after a local change can still leave Teams muted. Opening an app or changing its permissions adds no badge to this key.

To sync a Teams meeting, run `NEO_TEAMS_AX=1 ./target/release/neo --live`. In [System Settings → Privacy & Security → Accessibility](https://support.apple.com/guide/mac-help/allow-accessibility-apps-to-access-your-mac-mh43185/mac), allow the trusted launcher macOS identifies, such as iTerm2. This permission grants broad UI access. Neo uses NSRunningApplication to detect Teams (`com.microsoft.teams2` or `com.microsoft.teams`), then AXUIElement to verify one English microphone control and a leave button in the same meeting window. It presses only when the current state differs from the target and checks the result. Unrecognized or ambiguous windows disable meeting control. Neo never launches Teams or sends shortcuts. To disable sync, omit the flag and revoke the permission if no longer needed.

## Verify and troubleshoot

- Run `cargo test --locked` for offline tests or `cargo test --locked --test claude` for the helper with a temporary cache.
- Run `cargo test --release --locked --bin neo audio::tests::virtual_name_stress -- --ignored --exact --nocapture` separately to check peak memory during 200,000 virtual input name comparisons.
- If the Neo is unavailable, quit other deck controllers and reconnect the USB cable. Live mode retries automatically. Decline unexpected privilege requests and use preview while investigating.
- Check upright labels, updating graphs, inactive key 6 and touch points, a minute change and two orange LEDs outside meeting reminders. Hold each top key to check one activation per press. Confirm a full redraw after reconnect and wake.
- Press **Sleep** and check that the monitor, keys, InfoBar and both touch lights go dark. Wake the monitor with the keyboard, then repeat with the mouse. Confirm the dashboard returns at its previous brightness each time.
- Outside a call or recording, check both directions with Teams closed and compare `--doctor` before and after each press. With Teams open and Accessibility disabled, confirm the same microphone image appears for the same input state.
- Enable Teams sync, check idle, join a test meeting and switch to another app. Toggle both ways and check that Teams stays in the background. Check Teams’ own mute control separately. A hardware-only mute may leave Teams live. Leaving a call should keep the key showing the current microphone input state.
